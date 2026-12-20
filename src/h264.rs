//! OpenH264 (Cisco DLL loaded at runtime) encoder/decoder wrappers + BGRA->I420.
use anyhow::{Context, Result, anyhow};
use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, RateControlMode, UsageType,
};
use openh264::formats::{YUVSlices, YUVSource};
use rayon::prelude::*;
use std::path::PathBuf;

pub const DLL_NAME: &str = "openh264-2.6.0-win64.dll";

const DLL_HOST: &str = "ciscobinary.openh264.org";

fn cache_path() -> PathBuf {
    crate::config::app_dir("LOCALAPPDATA").join(DLL_NAME)
}

fn find_dll() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(DLL_NAME));
        }
    }
    candidates.push(cache_path());
    candidates.into_iter().find(|p| p.exists())
}

/// Downloads Cisco's OpenH264 binary (plain HTTP, as Cisco serves it) into %LOCALAPPDATA%\LanRemote.
/// Its SHA-256 is checked against the well-known list when loaded.
fn download_dll() -> Result<PathBuf> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect((DLL_HOST, 80)).context("connect to Cisco download server")?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(30)))?;
    write!(s, "GET /{DLL_NAME}.bz2 HTTP/1.0\r\nHost: {DLL_HOST}\r\nUser-Agent: lanremote\r\n\r\n")?;
    let mut resp = Vec::new();
    s.read_to_end(&mut resp)?;
    let split = resp.windows(4).position(|w| w == b"\r\n\r\n").context("bad HTTP response")?;
    let head = String::from_utf8_lossy(&resp[..split]);
    if !head.lines().next().is_some_and(|l| l.contains(" 200")) {
        return Err(anyhow!("download failed: {}", head.lines().next().unwrap_or("")));
    }
    let mut dll = Vec::new();
    bzip2::read::BzDecoder::new(&resp[split + 4..]).read_to_end(&mut dll)?;

    let path = cache_path();
    std::fs::create_dir_all(path.parent().unwrap())?;
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, dll)?;
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp); // another process won the race
    }
    Ok(path)
}

/// Makes sure the codec DLL is available (downloads it on first run).
pub fn ensure_dll() -> Result<PathBuf> {
    match find_dll() {
        Some(p) => Ok(p),
        None => download_dll(),
    }
}

pub fn load_api() -> Result<OpenH264API> {
    let path = ensure_dll()?;
    OpenH264API::from_blob_path(&path).with_context(|| format!("load {}", path.display()))
}

pub struct H264Encoder {
    enc: Encoder,
    out: Vec<u8>,
}

impl H264Encoder {
    pub fn new(bitrate_mbps: u32, fps: u32) -> Result<Self> {
        let threads = std::thread::available_parallelism().map(|n| n.get().min(8)).unwrap_or(4) as u16;
        let cfg = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate_mbps.saturating_mul(1_000_000)))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            // Measured on 1080p motion: camera mode + size-limited slices (multi-threaded)
            // encodes in ~3 ms vs ~20 ms for screen-content mode with a single slice.
            .usage_type(UsageType::CameraVideoRealTime)
            .max_slice_len(16_000)
            .rate_control_mode(RateControlMode::Bitrate)
            .complexity(Complexity::Low)
            .skip_frames(false)
            .scene_change_detect(true)
            .background_detection(false)
            // Lost packets are retransmitted, so no periodic IDR bursts: keyframes only on
            // request (start, unrecoverable loss) plus a 30 s safety net.
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps * 30))
            .num_threads(threads);
        let enc = Encoder::with_api_config(load_api()?, cfg)?;
        Ok(Self { enc, out: Vec::with_capacity(1 << 20) })
    }

    /// Changes the target bitrate on the fly (no keyframe needed).
    pub fn set_bitrate(&mut self, kbps: u32) {
        use openh264_sys2::{ENCODER_OPTION_BITRATE, SBitrateInfo, SPATIAL_LAYER_ALL};
        let mut info = SBitrateInfo { iLayer: SPATIAL_LAYER_ALL, iBitrate: (kbps.saturating_mul(1000)) as i32 };
        unsafe {
            self.enc.raw_api().set_option(ENCODER_OPTION_BITRATE, (&raw mut info).cast());
        }
    }

    pub fn force_keyframe(&mut self) {
        self.enc.force_intra_frame();
    }

    /// Encodes one I420 frame. Returns (annex-b bytes, is_keyframe).
    pub fn encode(&mut self, yuv: &I420) -> Result<(&[u8], bool)> {
        let src = YUVSlices::new(
            (&yuv.y, &yuv.u, &yuv.v),
            (yuv.width, yuv.height),
            (yuv.width, yuv.width / 2, yuv.width / 2),
        );
        let bs = self.enc.encode(&src)?;
        let key = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
        self.out.clear();
        bs.write_vec(&mut self.out);
        Ok((&self.out, key))
    }
}

pub struct H264Decoder {
    dec: Decoder,
}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        Ok(Self { dec: Decoder::with_api_config(load_api()?, DecoderConfig::new())? })
    }

    /// Decodes one access unit. Converts to an egui image only when `want_image`
    /// (frames that will be overtaken by a newer one are decoded but not converted).
    /// Returns (picture decoded, image).
    pub fn decode(&mut self, data: &[u8], want_image: bool) -> Result<(bool, Option<eframe::egui::ColorImage>)> {
        let Some(pic) = self.dec.decode(data)? else { return Ok((false, None)) };
        if !want_image {
            return Ok((true, None));
        }
        let (w, h) = pic.dimensions();
        let mut img = eframe::egui::ColorImage::filled([w, h], eframe::egui::Color32::BLACK);
        pic.write_rgba8(img.as_raw_mut());
        Ok((true, Some(img)))
    }
}

/// Planar YUV 4:2:0 frame (even dimensions).
pub struct I420 {
    pub width: usize,
    pub height: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl I420 {
    pub fn new(width: usize, height: usize) -> Self {
        let (width, height) = (width & !1, height & !1);
        Self {
            width,
            height,
            y: vec![0; width * height],
            u: vec![128; width * height / 4],
            v: vec![128; width * height / 4],
        }
    }

    /// BT.601 limited range conversion from a BGRA buffer with the given row pitch (bytes).
    pub fn fill_from_bgra(&mut self, bgra: &[u8], pitch: usize) {
        let w = self.width;
        let cw = w / 2;
        self.y
            .par_chunks_mut(w * 2)
            .zip(self.u.par_chunks_mut(cw))
            .zip(self.v.par_chunks_mut(cw))
            .enumerate()
            .for_each(|(row2, ((y_rows, u_row), v_row))| {
                let r0 = &bgra[row2 * 2 * pitch..];
                let r1 = &bgra[(row2 * 2 + 1) * pitch..];
                let (y0, y1) = y_rows.split_at_mut(w);
                for cx in 0..cw {
                    let mut rs = 0i32;
                    let mut gs = 0i32;
                    let mut bs = 0i32;
                    for dx in 0..2 {
                        let x = cx * 2 + dx;
                        for (src, dst) in [(r0, &mut *y0), (r1, &mut *y1)] {
                            let p = x * 4;
                            let (b, g, r) = (src[p] as i32, src[p + 1] as i32, src[p + 2] as i32);
                            dst[x] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
                            rs += r;
                            gs += g;
                            bs += b;
                        }
                    }
                    let (r, g, b) = (rs >> 2, gs >> 2, bs >> 2);
                    u_row[cx] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                    v_row[cx] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
                }
            });
    }
}
