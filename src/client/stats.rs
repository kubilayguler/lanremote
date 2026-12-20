//! Live connection statistics shared between network threads and the UI.
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};

#[derive(Default)]
pub struct AF32(AtomicU32);

impl AF32 {
    pub fn nan() -> Self {
        Self(AtomicU32::new(f32::NAN.to_bits()))
    }
    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    pub fn set(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
    pub fn opt(&self) -> Option<f32> {
        Some(self.get()).filter(|v| !v.is_nan())
    }
}

pub struct Stats {
    // client side
    pub fps: AF32,
    pub rtt_ms: AF32,
    /// Capture on host -> decoded on client.
    pub latency_ms: AF32,
    /// Network loss before retransmission (%).
    pub loss_pct: AF32,
    pub recv_mbps: AF32,
    pub decode_ms: AF32,
    /// Frames given up on in the last second (visible glitch).
    pub dropped: AtomicU32,
    pub nacked: AtomicU32,
    // host side (H2C::Stats)
    pub encode_ms: AF32,
    pub bitrate_kbps: AtomicU32,
    pub send_mbps: AF32,
    pub retransmits: AtomicU32,
    // host clock - client clock (us), from ping/pong
    pub clock_offset_us: AtomicI64,
    pub clock_valid: AtomicBool,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            fps: AF32::nan(),
            rtt_ms: AF32::nan(),
            latency_ms: AF32::nan(),
            loss_pct: AF32::nan(),
            recv_mbps: AF32::nan(),
            decode_ms: AF32::nan(),
            dropped: AtomicU32::new(0),
            nacked: AtomicU32::new(0),
            encode_ms: AF32::nan(),
            bitrate_kbps: AtomicU32::new(0),
            send_mbps: AF32::nan(),
            retransmits: AtomicU32::new(0),
            clock_offset_us: AtomicI64::new(0),
            clock_valid: AtomicBool::new(false),
        }
    }
}

/// Clock offset estimator: offset from the lowest-RTT ping (least queueing, most symmetric).
/// The estimate only changes when a clearly better sample arrives or the best one is older
/// than ~60 s, so delay measurements built on it stay comparable over time.
#[derive(Default)]
pub struct ClockSync {
    samples: std::collections::VecDeque<(u64, i64)>, // (rtt_us, offset_us), last 240 pings
    current: Option<(u64, i64, usize)>,              // (rtt, offset, age in pings)
    rtt_smooth: Option<f32>,
}

impl ClockSync {
    pub fn on_pong(&mut self, stats: &Stats, client_sent: u64, host_us: u64, client_now: u64) {
        let rtt = client_now.saturating_sub(client_sent);
        let offset = host_us as i64 - (client_sent + rtt / 2) as i64;
        self.samples.push_back((rtt, offset));
        if self.samples.len() > 240 {
            self.samples.pop_front();
        }
        let replace = match &mut self.current {
            None => true,
            Some((best_rtt, _, age)) => {
                *age += 1;
                rtt * 10 < *best_rtt * 7 || *age >= 240
            }
        };
        if replace {
            if let Some(&(r, o)) = self.samples.iter().min_by_key(|(r, _)| *r) {
                self.current = Some((r, o, 0));
                stats.clock_offset_us.store(o, Ordering::Relaxed);
                stats.clock_valid.store(true, Ordering::Relaxed);
            }
        }
        let ms = rtt as f32 / 1000.0;
        let s = self.rtt_smooth.map_or(ms, |s| s * 0.7 + ms * 0.3);
        self.rtt_smooth = Some(s);
        stats.rtt_ms.set(s);
    }
}
