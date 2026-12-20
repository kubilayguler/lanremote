//! UDP receive with loss recovery: gap detection -> NACK -> retransmission,
//! in-order decoding with a short deadline, keyframe request only as a last resort.
use super::Shared;
use crate::h264::H264Decoder;
use crate::netopt::{WifiLowLatency, precise_timers};
use crate::proto::{C2H, VIDEO_HEADER, VideoHeader, now_us};
use crossbeam_channel::Sender;
use eframe::egui;
use std::collections::{BTreeMap, HashMap};
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Wait this long after a gap before the first NACK (Wi-Fi reorders a little).
const REORDER_WAIT: Duration = Duration::from_millis(2);
const MAX_NACKS: u8 = 4;

struct Pending {
    got: u16,
    key: bool,
    capture_us: u32,
    parts: Vec<Option<Vec<u8>>>,
}

impl Pending {
    fn complete(&self) -> bool {
        self.got as usize == self.parts.len()
    }
}

struct Miss {
    since: Instant,
    sent: u8,
    last: Instant,
}

/// Frame ids wrap; compare with wrapping arithmetic.
fn newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

struct Receiver {
    tx: Sender<C2H>,
    shared: Arc<Shared>,
    ctx: egui::Context,
    decoder: H264Decoder,
    frames: BTreeMap<u32, Pending>,
    next: Option<u32>,
    need_key: bool,
    blocked_since: Option<Instant>,
    last_key_req: Instant,
    highest_seq: Option<u32>,
    missing: HashMap<u32, Miss>,
    au: Vec<u8>,
    // per-second counters
    received: u64,
    gaps: u64,
    bytes: u64,
    decoded: u32,
    dropped: u32,
    nacked: u32,
    decode_time: Duration,
    retransmitted: bool,
    owd_sum: f32,
    owd_n: u32,
    /// Per-second minimum one-way delay of the last 10 s: the uncongested baseline.
    owd_mins: std::collections::VecDeque<f32>,
    owd_min_now: f32,
    owd_offset: i64,
}

impl Receiver {
    fn rtt(&self) -> Duration {
        let ms = self.shared.stats.rtt_ms.opt().unwrap_or(5.0);
        Duration::from_secs_f32(ms / 1000.0)
    }

    fn on_packet(&mut self, data: &[u8]) {
        let Some(h) = VideoHeader::read(data) else { return };
        self.received += 1;
        self.bytes += data.len() as u64;

        // Sequence gap detection -> missing list.
        match self.highest_seq {
            None => self.highest_seq = Some(h.seq),
            Some(hi) => {
                let d = h.seq.wrapping_sub(hi) as i32;
                if d > 0 {
                    let now = Instant::now();
                    for k in 1..(d as u32).min(4096) {
                        self.missing.insert(hi.wrapping_add(k), Miss { since: now, sent: 0, last: now });
                        self.gaps += 1;
                    }
                    self.highest_seq = Some(h.seq);
                } else if self.missing.remove(&h.seq).is_some() {
                    self.retransmitted = true;
                }
            }
        }
        // One-way network delay (host send -> arrival); retransmissions excluded.
        let st = &self.shared.stats;
        if !std::mem::take(&mut self.retransmitted) && st.clock_valid.load(Ordering::Relaxed) {
            let host_now = now_us() as i64 + st.clock_offset_us.load(Ordering::Relaxed);
            let owd_us = (host_now as u32).wrapping_sub(h.send_us) as i32;
            if (-50_000..5_000_000).contains(&owd_us) {
                let ms = owd_us as f32 / 1000.0;
                self.owd_sum += ms;
                self.owd_n += 1;
                self.owd_min_now = self.owd_min_now.min(ms);
            }
        }

        if h.frag_cnt == 0 || h.frag_idx >= h.frag_cnt {
            return;
        }
        if self.next.is_some_and(|n| newer(n, h.frame_id)) {
            return; // already decoded or skipped
        }
        let p = self.frames.entry(h.frame_id).or_insert_with(|| Pending {
            got: 0,
            key: h.keyframe,
            capture_us: h.capture_us,
            parts: vec![None; h.frag_cnt as usize],
        });
        if p.parts.len() == h.frag_cnt as usize {
            let slot = &mut p.parts[h.frag_idx as usize];
            if slot.is_none() {
                *slot = Some(data[VIDEO_HEADER..].to_vec());
                p.got += 1;
            }
        }
        // Bound memory if we are stuck waiting for a keyframe.
        while self.frames.len() > 240 {
            self.frames.pop_first();
        }
    }

    fn send_nacks(&mut self) {
        let now = Instant::now();
        let retry = (self.rtt() * 3 / 2).max(Duration::from_millis(6));
        let mut seqs = Vec::new();
        self.missing.retain(|seq, m| {
            let due = if m.sent == 0 { now - m.since >= REORDER_WAIT } else { now - m.last >= retry };
            if due {
                if m.sent >= MAX_NACKS {
                    return false; // give up on this packet
                }
                m.sent += 1;
                m.last = now;
                seqs.push(*seq);
            }
            now - m.since < Duration::from_millis(500)
        });
        if !seqs.is_empty() {
            self.nacked += seqs.len() as u32;
            for chunk in seqs.chunks(256) {
                let _ = self.tx.send(C2H::Nack(chunk.to_vec()));
            }
        }
    }

    fn request_keyframe(&mut self) {
        if self.last_key_req.elapsed() >= Duration::from_millis(300) {
            let _ = self.tx.send(C2H::RequestKeyframe);
            self.last_key_req = Instant::now();
        }
    }

    /// Decodes every frame that is ready, in order. Waits for a missing frame up to a
    /// deadline (retransmissions), then falls back to a keyframe.
    fn drain(&mut self) {
        loop {
            if self.need_key {
                let key = self.frames.iter().find(|(_, p)| p.key && p.complete()).map(|(k, _)| *k);
                match key {
                    Some(k) => {
                        self.frames.retain(|id, _| !newer(k, *id));
                        self.next = Some(k);
                        self.need_key = false;
                        self.blocked_since = None;
                    }
                    None => {
                        self.request_keyframe();
                        return;
                    }
                }
            }
            let Some(n) = self.next else {
                self.need_key = true;
                continue;
            };
            if self.frames.get(&n).is_some_and(Pending::complete) {
                let p = self.frames.remove(&n).unwrap();
                // Only convert to RGBA if no newer complete frame is already waiting.
                let want_image = !self.frames.get(&n.wrapping_add(1)).is_some_and(Pending::complete);
                self.decode(p, want_image);
                self.next = Some(n.wrapping_add(1));
                self.blocked_since = None;
                continue;
            }
            // Frame n is incomplete. If later frames exist, it is late: wait for retransmits.
            if self.frames.keys().any(|k| newer(*k, n)) {
                let deadline = (self.rtt() * 4 + Duration::from_millis(30)).clamp(Duration::from_millis(40), Duration::from_millis(150));
                let since = *self.blocked_since.get_or_insert_with(Instant::now);
                if since.elapsed() > deadline {
                    self.dropped += 1;
                    self.need_key = true;
                    self.blocked_since = None;
                    continue;
                }
            }
            return;
        }
    }

    fn decode(&mut self, p: Pending, want_image: bool) {
        self.au.clear();
        for part in p.parts.into_iter().flatten() {
            self.au.extend_from_slice(&part);
        }
        let t0 = Instant::now();
        match self.decoder.decode(&self.au, want_image) {
            Ok((true, img)) => {
                self.decode_time += t0.elapsed();
                self.decoded += 1;
                if let Some(img) = img {
                    let st = &self.shared.stats;
                    if st.clock_valid.load(Ordering::Relaxed) {
                        let host_now = now_us() as i64 + st.clock_offset_us.load(Ordering::Relaxed);
                        let lat_us = (host_now as u32).wrapping_sub(p.capture_us) as i32;
                        if (0..5_000_000).contains(&lat_us) {
                            let ms = lat_us as f32 / 1000.0;
                            let prev = st.latency_ms.opt().unwrap_or(ms);
                            st.latency_ms.set(prev * 0.85 + ms * 0.15);
                        }
                    }
                    *self.shared.frame.lock().unwrap() = Some(img);
                    self.ctx.request_repaint();
                }
            }
            Ok((false, _)) => {}
            Err(_) => self.need_key = true,
        }
    }

    fn per_second(&mut self, secs: f32, log: bool) {
        let st = &self.shared.stats;
        st.fps.set(self.decoded as f32 / secs);
        let expected = self.received + self.gaps;
        let loss = if expected > 0 { self.gaps as f32 * 100.0 / expected as f32 } else { 0.0 };
        st.loss_pct.set(loss);
        st.recv_mbps.set(self.bytes as f32 * 8.0 / secs / 1e6);
        if self.decoded > 0 {
            st.decode_ms.set(self.decode_time.as_secs_f32() * 1000.0 / self.decoded as f32);
        }
        st.dropped.store(self.dropped, Ordering::Relaxed);
        st.nacked.store(self.nacked, Ordering::Relaxed);
        // Network queueing delay = this second's mean one-way delay above the 10 s baseline
        // (send timestamps exclude encode time, so a slow encoder is not mistaken for congestion).
        let mut queue_ms = 0.0;
        // The clock offset estimate improves over the first seconds; a changed offset shifts
        // every delay sample, so the baseline restarts.
        let offset = st.clock_offset_us.load(Ordering::Relaxed);
        if (offset - self.owd_offset).abs() > 300 {
            self.owd_offset = offset;
            self.owd_mins.clear();
        } else if self.owd_n > 0 {
            self.owd_mins.push_back(self.owd_min_now);
            if self.owd_mins.len() > 10 {
                self.owd_mins.pop_front();
            }
            let base = self.owd_mins.iter().copied().fold(f32::INFINITY, f32::min);
            queue_ms = (self.owd_sum / self.owd_n as f32 - base).max(0.0);
        }
        let packets = expected.min(u32::MAX as u64) as u32;
        let _ = self.tx.send(C2H::Report { loss_pct: loss, packets, dropped_frames: self.dropped, queue_ms });
        if log {
            // Read by the launcher (ignored) and useful when run from a console.
            let f = |v: Option<f32>| v.map_or("-".to_string(), |v| format!("{v:.1}"));
            println!(
                "STATS fps={} latency_ms={} queue_ms={queue_ms:.2} pkts={packets} rtt_ms={} loss%={} nacked={} retrans={} dropped={} target_mbps={:.1} recv_mbps={} enc_ms={} dec_ms={}",
                f(st.fps.opt()), f(st.latency_ms.opt()), f(st.rtt_ms.opt()), f(st.loss_pct.opt()),
                self.nacked, st.retransmits.load(Ordering::Relaxed), self.dropped,
                st.bitrate_kbps.load(Ordering::Relaxed) as f32 / 1000.0, f(st.recv_mbps.opt()),
                f(st.encode_ms.opt()), f(st.decode_ms.opt()),
            );
        }
        (self.received, self.gaps, self.bytes, self.decoded, self.dropped, self.nacked) = (0, 0, 0, 0, 0, 0);
        self.decode_time = Duration::ZERO;
        (self.owd_sum, self.owd_n, self.owd_min_now) = (0.0, 0, f32::INFINITY);
        self.ctx.request_repaint();
    }
}

pub fn receive_loop(sock: UdpSocket, host: SocketAddr, tx: Sender<C2H>, shared: Arc<Shared>, ctx: egui::Context) {
    precise_timers();
    let _wifi = WifiLowLatency::enable();
    let decoder = match H264Decoder::new() {
        Ok(d) => d,
        Err(e) => {
            *shared.status.lock().unwrap() = format!("decoder: {e:#}");
            return;
        }
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(2)));
    let mut r = Receiver {
        tx,
        shared: shared.clone(),
        ctx,
        decoder,
        frames: BTreeMap::new(),
        next: None,
        need_key: true,
        blocked_since: None,
        last_key_req: Instant::now() - Duration::from_secs(1),
        highest_seq: None,
        missing: HashMap::new(),
        au: Vec::with_capacity(1 << 20),
        received: 0,
        gaps: 0,
        bytes: 0,
        decoded: 0,
        dropped: 0,
        nacked: 0,
        decode_time: Duration::ZERO,
        retransmitted: false,
        owd_sum: 0.0,
        owd_n: 0,
        owd_mins: std::collections::VecDeque::new(),
        owd_min_now: f32::INFINITY,
        owd_offset: i64::MIN / 2,
    };
    let mut buf = vec![0u8; 2048];
    let mut last_punch = Instant::now() - Duration::from_secs(1);
    let mut window = Instant::now();
    let mut ticks = 0u32;

    while shared.alive.load(Ordering::Relaxed) {
        // Keep the client-side firewall/NAT path open for host -> client UDP.
        if last_punch.elapsed() >= Duration::from_secs(1) {
            let _ = sock.send_to(b"punch", host);
            last_punch = Instant::now();
        }
        // Drain everything queued in the socket, then act once.
        let mut got_any = false;
        while let Ok((n, _)) = sock.recv_from(&mut buf) {
            r.on_packet(&buf[..n]);
            got_any = true;
            if r.received % 64 == 0 {
                break; // keep NACK/decoding responsive under heavy load
            }
        }
        r.send_nacks();
        if got_any || r.blocked_since.is_some() || r.need_key {
            r.drain();
        }
        if window.elapsed() >= Duration::from_secs(1) {
            let secs = window.elapsed().as_secs_f32();
            ticks += 1;
            r.per_second(secs, ticks % 3 == 0);
            window = Instant::now();
        }
    }
}
