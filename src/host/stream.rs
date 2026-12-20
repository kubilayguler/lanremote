//! Host video pipeline: capture -> encode -> packetize -> paced UDP sender,
//! with a retransmission cache (NACK) and loss-driven adaptive bitrate.
use super::capture::Capturer;
use crate::h264::{H264Encoder, I420};
use crate::net;
use crate::netopt::{QosFlow, WifiLowLatency, precise_timers};
use crate::proto::{FRAG_PAYLOAD, H2C, VIDEO_HEADER, VideoHeader, now_us};
use anyhow::Result;
use crossbeam_channel::Receiver;
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CACHE_SLOTS: usize = 8192;
const MIN_KBPS: u32 = 3_000;
const MAX_KBPS: u32 = 100_000;
const AUTO_START_KBPS: u32 = 20_000;
/// Minimum gap between keyframes, so a burst of requests causes one IDR.
const KEYFRAME_MIN_GAP: Duration = Duration::from_millis(250);

pub struct VideoCtl {
    pub stop: AtomicBool,
    pub keyreq: AtomicBool,
    target_kbps: AtomicU32,
    /// Fixed bitrate chosen by the user in kbit/s; 0 = automatic (ABR).
    manual_kbps: AtomicU32,
    retransmits: AtomicU32,
    bytes_sent: AtomicU64,
    cache: Mutex<Vec<Option<(u32, Vec<u8>)>>>,
    abr_good: AtomicU32,
    udp: UdpSocket,
    dest: SocketAddr,
}

impl VideoCtl {
    pub fn new(udp: UdpSocket, dest: SocketAddr) -> Arc<Self> {
        Arc::new(Self {
            stop: AtomicBool::new(false),
            keyreq: AtomicBool::new(false),
            target_kbps: AtomicU32::new(AUTO_START_KBPS),
            manual_kbps: AtomicU32::new(0),
            retransmits: AtomicU32::new(0),
            bytes_sent: AtomicU64::new(0),
            cache: Mutex::new(vec![None; CACHE_SLOTS]),
            abr_good: AtomicU32::new(0),
            udp,
            dest,
        })
    }

    /// `mbps` 0 = automatic; otherwise a fixed 1..=100 Mbit/s without adaptation.
    pub fn set_bitrate(&self, mbps: u32) {
        self.abr_good.store(0, Ordering::Relaxed);
        if mbps == 0 {
            self.manual_kbps.store(0, Ordering::Relaxed);
            self.target_kbps.store(AUTO_START_KBPS, Ordering::Relaxed);
        } else {
            let kbps = (mbps * 1000).clamp(1000, MAX_KBPS);
            self.manual_kbps.store(kbps, Ordering::Relaxed);
            self.target_kbps.store(kbps, Ordering::Relaxed);
        }
    }

    /// Resends cached packets (retransmissions skip the pacer: they are few and urgent).
    pub fn nack(&self, seqs: &[u32]) {
        let cache = self.cache.lock().unwrap();
        for &seq in seqs {
            if let Some((s, pkt)) = &cache[seq as usize % CACHE_SLOTS] {
                if *s == seq {
                    let _ = self.udp.send_to(pkt, self.dest);
                    self.retransmits.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Adaptive bitrate from the client's once-per-second report. Random Wi-Fi loss is
    /// repaired by retransmission, so only congestion signals lower the bitrate: growing
    /// queueing delay, unrecoverable frames, or heavy loss over a meaningful sample.
    pub fn report(&self, loss_pct: f32, packets: u32, dropped_frames: u32, queue_ms: f32) {
        if self.manual_kbps.load(Ordering::Relaxed) != 0 {
            return;
        }
        let cur = self.target_kbps.load(Ordering::Relaxed);
        let heavy_loss = packets >= 300 && loss_pct > 10.0;
        let next = if dropped_frames > 0 || queue_ms > 40.0 || heavy_loss {
            self.abr_good.store(0, Ordering::Relaxed);
            cur * 7 / 10
        } else if queue_ms > 15.0 || (packets >= 300 && loss_pct > 4.0) {
            self.abr_good.store(0, Ordering::Relaxed);
            cur * 9 / 10
        } else {
            // Probe upwards after 3 clean seconds, then 10 % per clean second.
            if self.abr_good.fetch_add(1, Ordering::Relaxed) + 1 >= 3 { cur * 11 / 10 } else { cur }
        };
        self.target_kbps.store(next.clamp(MIN_KBPS, MAX_KBPS), Ordering::Relaxed);
    }
}

/// Starts encoder + sender threads; returns the encoder thread handle.
pub fn start(ctl: Arc<VideoCtl>, fps: u32, writer: Arc<Mutex<TcpStream>>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        if let Err(e) = encode_loop(&ctl, fps, &writer) {
            eprintln!("video: {e:#}");
        }
        ctl.stop.store(true, Ordering::Relaxed);
    })
}

/// Busy-waits the last ~1.5 ms for sub-millisecond pacing precision.
fn wait_until(t: Instant) {
    loop {
        let now = Instant::now();
        if now >= t {
            return;
        }
        if t - now > Duration::from_micros(1500) {
            std::thread::sleep(Duration::from_millis(1));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Spreads each frame's packets over time instead of one burst: bursts overflow
/// Wi-Fi queues, which shows up as loss and latency spikes.
fn sender_loop(ctl: &VideoCtl, frames: Receiver<Vec<Vec<u8>>>) {
    // Diagnostics: LANREMOTE_DROP_PCT=2 drops 2 % of first transmissions (simulated bad Wi-Fi).
    let drop_pct: f64 = std::env::var("LANREMOTE_DROP_PCT").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0);
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15 ^ now_us();
    let mut next = Instant::now();
    for frame in frames {
        // Pace at 5x the target bitrate (a frame leaves in ~1/5 of a frame time), 80..400 Mbit/s.
        let rate_bps = (ctl.target_kbps.load(Ordering::Relaxed) as f64 * 1000.0 * 5.0).clamp(80e6, 400e6);
        for mut pkt in frame {
            let now = Instant::now();
            if now > next + Duration::from_millis(2) {
                next = now; // idle: no credit for bursting
            }
            wait_until(next);
            pkt[17..21].copy_from_slice(&(now_us() as u32).to_le_bytes());
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let dropped = drop_pct > 0.0 && (rng % 10_000) as f64 / 100.0 < drop_pct;
            if !dropped {
                let _ = ctl.udp.send_to(&pkt, ctl.dest);
            }
            ctl.bytes_sent.fetch_add(pkt.len() as u64, Ordering::Relaxed);
            next += Duration::from_secs_f64(pkt.len() as f64 * 8.0 / rate_bps);
            let seq = u32::from_le_bytes(pkt[0..4].try_into().unwrap());
            ctl.cache.lock().unwrap()[seq as usize % CACHE_SLOTS] = Some((seq, pkt));
        }
    }
}

fn encode_loop(ctl: &Arc<VideoCtl>, fps: u32, writer: &Mutex<TcpStream>) -> Result<()> {
    precise_timers();
    let _wifi = WifiLowLatency::enable();
    let _qos = QosFlow::video(&ctl.udp, ctl.dest);

    let mut cap = Capturer::new()?;
    let mut yuv = I420::new(cap.width, cap.height);
    let mut applied_kbps = ctl.target_kbps.load(Ordering::Relaxed);
    let mut enc = H264Encoder::new(MAX_KBPS / 1000, fps)?;
    enc.set_bitrate(applied_kbps);

    let (ptx, prx) = crossbeam_channel::bounded::<Vec<Vec<u8>>>(3);
    {
        let ctl = ctl.clone();
        std::thread::spawn(move || sender_loop(&ctl, prx));
    }

    let frame_dur = Duration::from_secs_f64(1.0 / fps as f64);
    // Frame slots at exactly `fps`. A new desktop image is encoded as soon as it arrives,
    // up to 1/4 frame before its slot (no waiting for the tick); an unchanged desktop is
    // re-sent at the slot. Slots advance by frame_dur, so the average never exceeds fps.
    let early = frame_dur / 4;
    let mut slot = Instant::now();
    let mut have_image = false;
    let mut fresh_capture_us: Option<u64> = None;
    let mut last_key = Instant::now() - KEYFRAME_MIN_GAP;
    let (mut frame_id, mut seq) = (0u32, 0u32);
    let (mut enc_time, mut enc_n, mut report) = (Duration::ZERO, 0u32, Instant::now());

    while !ctl.stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let encode_now = have_image && (now >= slot || (fresh_capture_us.is_some() && now + early >= slot));
        if encode_now {
            slot += frame_dur;
            if slot + frame_dur < now {
                slot = now; // fell behind (e.g. capture stalled): do not burst to catch up
            }
            let target = ctl.target_kbps.load(Ordering::Relaxed);
            if target != applied_kbps {
                enc.set_bitrate(target);
                applied_kbps = target;
            }
            if ctl.keyreq.load(Ordering::Relaxed) && last_key.elapsed() >= KEYFRAME_MIN_GAP {
                ctl.keyreq.store(false, Ordering::Relaxed);
                enc.force_keyframe();
            }
            // Latency is measured from capture; repeated (unchanged) frames count from now.
            let capture_us = fresh_capture_us.take().unwrap_or_else(now_us) as u32;

            let t0 = Instant::now();
            let (data, key) = enc.encode(&yuv)?;
            enc_time += t0.elapsed();
            enc_n += 1;
            if key {
                last_key = Instant::now();
            }
            if !data.is_empty() {
                let cnt = data.len().div_ceil(FRAG_PAYLOAD);
                let mut packets = Vec::with_capacity(cnt);
                for (i, chunk) in data.chunks(FRAG_PAYLOAD).enumerate() {
                    let mut pkt = vec![0u8; VIDEO_HEADER + chunk.len()];
                    VideoHeader {
                        seq,
                        frame_id,
                        frag_idx: i as u16,
                        frag_cnt: cnt as u16,
                        keyframe: key,
                        capture_us,
                        send_us: 0,
                    }
                        .write(&mut pkt);
                    pkt[VIDEO_HEADER..].copy_from_slice(chunk);
                    packets.push(pkt);
                    seq = seq.wrapping_add(1);
                }
                frame_id = frame_id.wrapping_add(1);
                if ptx.send(packets).is_err() {
                    break;
                }
            }

            if report.elapsed() >= Duration::from_secs(1) {
                let secs = report.elapsed().as_secs_f32();
                let stats = H2C::Stats {
                    encode_ms: enc_time.as_secs_f32() * 1000.0 / enc_n.max(1) as f32,
                    bitrate_kbps: applied_kbps,
                    send_mbps: ctl.bytes_sent.swap(0, Ordering::Relaxed) as f32 * 8.0 / secs / 1e6,
                    retransmits: ctl.retransmits.swap(0, Ordering::Relaxed),
                };
                if net::send_msg(&mut *writer.lock().unwrap(), &stats).is_err() {
                    break;
                }
                (enc_time, enc_n, report) = (Duration::ZERO, 0, Instant::now());
            }
            continue;
        }

        let wake = if fresh_capture_us.is_some() { slot.checked_sub(early).unwrap_or(slot) } else { slot };
        let wait_ms = wake.saturating_duration_since(now).as_millis() as u32;
        match cap.capture(wait_ms, &mut yuv) {
            Ok(true) => {
                have_image = true;
                fresh_capture_us = Some(now_us());
            }
            Ok(false) => {}
            Err(e) => {
                eprintln!("capture: {e:#}; reinitializing");
                std::thread::sleep(Duration::from_millis(200));
                if let Ok(c) = Capturer::new() {
                    if c.width != cap.width || c.height != cap.height {
                        yuv = I420::new(c.width, c.height);
                        have_image = false;
                    }
                    cap = c;
                    enc.force_keyframe();
                }
            }
        }
    }
    Ok(())
}
