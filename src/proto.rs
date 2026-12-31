//! Wire protocol: bincode messages over TCP (control/input), raw fragments over UDP (video),
//! bincode beacons over UDP broadcast (discovery).
use serde::{Deserialize, Serialize};

pub const DEFAULT_PORT: u16 = 7070;
pub const DISCOVERY_PORT: u16 = 7071;
pub const BEACON_MAGIC: &[u8; 5] = b"LRMT1";
/// Max UDP payload per video fragment (fits a 1500-byte Ethernet MTU).
pub const FRAG_PAYLOAD: usize = 1400;
pub const VIDEO_HEADER: usize = 21;
/// dwExtraInfo of input injected by the host, so a viewer on the same PC ignores it.
pub const INJECT_TAG: usize = 0x4C52_4D54; // "LRMT"

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    Input,
    Video,
}

/// Broadcast every second by each running app.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Beacon {
    pub id: u64,
    pub name: String,
    pub port: u16,
    /// Unicast answer to another beacon (never answered, avoids ping-pong).
    pub reply: bool,
}

/// Client to host.
#[derive(Serialize, Deserialize, Debug)]
pub enum C2H {
    Hello {
        device_id: u64,
        name: String,
        /// Pairing token from an earlier approved connection.
        token: Option<String>,
        mode: Mode,
        udp_port: u16,
        fps: u32,
        /// Client UDP port for host audio (0 = no audio).
        audio_port: u16,
    },
    Input(InputEvent),
    /// Fixed video bitrate in Mbit/s; 0 = automatic.
    SetBitrate { mbps: u32 },
    Ping(u64),
    RequestKeyframe,
    /// Video packet sequence numbers to retransmit.
    Nack(Vec<u32>),
    /// Once per second: network loss before recovery, sample size, frames that could not be
    /// recovered, and queueing delay (latency above its recent minimum).
    Report { loss_pct: f32, packets: u32, dropped_frames: u32, queue_ms: f32 },
    /// "Panoyu aç" pressed on the controlling PC: open the shared board on both PCs.
    OpenPano,
    /// Microphone on/off: the host opens or closes its virtual cable device.
    MicEnable(bool),
}

/// Host to client.
#[derive(Serialize, Deserialize, Debug)]
pub enum H2C {
    /// Unknown device: waiting for the host user to approve.
    Pending,
    Welcome { width: u32, height: u32, host_id: u64, token: String },
    Reject(String),
    /// Echo of the client's timestamp + host clock (for clock offset / latency).
    Pong { client_us: u64, host_us: u64 },
    /// Once per second from the host video pipeline.
    Stats { encode_ms: f32, bitrate_kbps: u32, send_mbps: f32, retransmits: u32 },
    /// The host's shared board (LAN Pano) is open: the client opens it too.
    Pano { port: u16, token: String },
    /// The host app hides and locks the cursor (e.g. Unity `Cursor.lockState = Locked`):
    /// the client must send relative mouse motion instead of absolute positions.
    RelativeMouse(bool),
    /// Answer to `MicEnable`: `text` is the device name, or the reason it failed.
    MicStatus { ok: bool, text: String },
    /// Progress text about the microphone path (e.g. waiting for the host user to approve the
    /// virtual cable install); does not change the on/off state.
    MicInfo(String),
    /// Which screen the host shows (sent on change, video mode).
    Screen(HostScreen),
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostScreen {
    Normal,
    /// UAC prompt; `remote`: the host's helper lets the client see and answer it.
    Uac { remote: bool },
    /// Lock screen, Ctrl+Alt+Del screen, ...
    Locked,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy)]
pub enum InputEvent {
    /// Normalized 0..1 position on the host's primary screen.
    MouseAbs { x: f32, y: f32 },
    MouseRel { dx: i32, dy: i32 },
    /// 0 left, 1 right, 2 middle, 3 x1, 4 x2
    MouseButton { button: u8, down: bool },
    /// In WHEEL_DELTA units (120 = one notch).
    Wheel { dx: i32, dy: i32 },
    Key { scan: u16, vk: u16, extended: bool, down: bool },
    /// A typed character (Unicode code point), independent of the host keyboard layout.
    Char { code: u32, down: bool },
    ReleaseAll,
}

/// UDP video fragment header (little endian):
/// seq u32 | frame_id u32 | frag_idx u16 | frag_cnt u16 | flags u8 (bit0 = keyframe)
/// | capture_us u32 | send_us u32 (host clock, wrapping; send_us set by the pacer)
#[derive(Debug, Clone, Copy)]
pub struct VideoHeader {
    pub seq: u32,
    pub frame_id: u32,
    pub frag_idx: u16,
    pub frag_cnt: u16,
    pub keyframe: bool,
    pub capture_us: u32,
    pub send_us: u32,
}

impl VideoHeader {
    pub fn write(&self, buf: &mut [u8]) {
        buf[0..4].copy_from_slice(&self.seq.to_le_bytes());
        buf[4..8].copy_from_slice(&self.frame_id.to_le_bytes());
        buf[8..10].copy_from_slice(&self.frag_idx.to_le_bytes());
        buf[10..12].copy_from_slice(&self.frag_cnt.to_le_bytes());
        buf[12] = self.keyframe as u8;
        buf[13..17].copy_from_slice(&self.capture_us.to_le_bytes());
        buf[17..21].copy_from_slice(&self.send_us.to_le_bytes());
    }

    pub fn read(buf: &[u8]) -> Option<Self> {
        if buf.len() < VIDEO_HEADER {
            return None;
        }
        Some(Self {
            seq: u32::from_le_bytes(buf[0..4].try_into().ok()?),
            frame_id: u32::from_le_bytes(buf[4..8].try_into().ok()?),
            frag_idx: u16::from_le_bytes(buf[8..10].try_into().ok()?),
            frag_cnt: u16::from_le_bytes(buf[10..12].try_into().ok()?),
            keyframe: buf[12] & 1 == 1,
            capture_us: u32::from_le_bytes(buf[13..17].try_into().ok()?),
            send_us: u32::from_le_bytes(buf[17..21].try_into().ok()?),
        })
    }
}

/// Diagnostics: appends a line to the file named by LANREMOTE_DEBUG_INPUT (GUI exe has no console).
pub fn debug_log(line: &str) {
    use std::io::Write;
    static PATH: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();
    if let Some(path) = PATH.get_or_init(|| std::env::var_os("LANREMOTE_DEBUG_INPUT")) {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "[{}] {line}", std::process::id());
        }
    }
}

/// Microseconds since process start (monotonic).
pub fn now_us() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}
