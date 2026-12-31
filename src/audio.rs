//! Audio: host loopback (what the host plays, even when its speakers are muted) -> client
//! speakers, and client microphone -> a virtual cable device on the host.
//! Raw 48 kHz stereo 16-bit PCM in 5 ms UDP datagrams: `"LRAU" | seq u32 | samples (i16 LE)`.
//! Microphone datagrams are mono. WASAPI shared mode converts formats (AUTOCONVERTPCM).
use crate::netopt::precise_timers;
use anyhow::{Context, Result, bail};
use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::core::{HRESULT, IUnknown, Interface, Ref, implement};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, STGM_READ,
};
use windows::Win32::System::Variant::VT_BLOB;

pub const RATE: u32 = 48_000;
/// Samples per channel in one datagram (5 ms).
const FRAME: usize = 240;
const MAGIC: &[u8; 4] = b"LRAU";
/// Frames the render side keeps queued in the device, and the amount it waits for before starting.
const PAD_FRAMES: u32 = RATE / 1000 * 20;
const PRIME_FRAMES: usize = (RATE / 1000 * 20) as usize;
/// Above this much queued audio the oldest is dropped (clock drift, network bursts).
const MAX_FRAMES: usize = (RATE / 1000 * 100) as usize;
const KEEP_FRAMES: usize = (RATE / 1000 * 40) as usize;

/// Client-side audio state, shared with the UI.
pub struct Ctl {
    /// 0..=100 (percent).
    pub volume: AtomicU32,
    pub muted: AtomicBool,
    pub mic_on: AtomicBool,
    /// Last message about the microphone path (e.g. the host has no virtual cable).
    pub mic_msg: Mutex<String>,
}

impl Default for Ctl {
    fn default() -> Self {
        Self {
            volume: AtomicU32::new(100),
            muted: AtomicBool::new(false),
            mic_on: AtomicBool::new(false),
            mic_msg: Mutex::new(String::new()),
        }
    }
}

impl Ctl {
    fn gain(&self) -> f32 {
        if self.muted.load(Ordering::Relaxed) {
            return 0.0;
        }
        let v = self.volume.load(Ordering::Relaxed).min(100) as f32 / 100.0;
        v * v
    }
}

struct Com(bool);

impl Com {
    fn init() -> Self {
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() })
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

/// Interleaved stereo samples waiting to be played.
#[derive(Default)]
struct Ring(Mutex<VecDeque<i16>>);

impl Ring {
    fn push(&self, s: &[i16]) {
        self.0.lock().unwrap().extend(s.iter().copied());
    }
    fn push_mono(&self, s: &[i16]) {
        let mut q = self.0.lock().unwrap();
        for &v in s {
            q.push_back(v);
            q.push_back(v);
        }
    }
    fn frames(&self) -> usize {
        self.0.lock().unwrap().len() / 2
    }
    fn clear(&self) {
        self.0.lock().unwrap().clear();
    }
    /// Drops the oldest audio when too much has piled up.
    fn trim(&self) {
        let mut q = self.0.lock().unwrap();
        if q.len() / 2 > MAX_FRAMES {
            let excess = q.len() - KEEP_FRAMES * 2;
            q.drain(..excess);
        }
    }
    fn pop(&self, out: &mut [i16], gain: f32) {
        let mut q = self.0.lock().unwrap();
        for o in out.iter_mut() {
            let v = q.pop_front().unwrap_or(0);
            *o = if gain == 1.0 { v } else { (v as f32 * gain) as i16 };
        }
    }
}

fn packet(seq: u32, pcm: &[i16]) -> Vec<u8> {
    let mut p = Vec::with_capacity(8 + pcm.len() * 2);
    p.extend_from_slice(MAGIC);
    p.extend_from_slice(&seq.to_le_bytes());
    for s in pcm {
        p.extend_from_slice(&s.to_le_bytes());
    }
    p
}

fn parse(buf: &[u8]) -> Option<(u32, Vec<i16>)> {
    if buf.len() < 8 || &buf[..4] != MAGIC {
        return None;
    }
    let seq = u32::from_le_bytes(buf[4..8].try_into().ok()?);
    Some((seq, buf[8..].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect()))
}

// ---------------------------------------------------------------- WASAPI helpers

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { Ok(CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?) }
}

fn default_device(flow: EDataFlow) -> Result<IMMDevice> {
    unsafe { Ok(enumerator()?.GetDefaultAudioEndpoint(flow, eConsole)?) }
}

fn friendly_name(dev: &IMMDevice) -> String {
    unsafe {
        let Ok(store) = dev.OpenPropertyStore(STGM_READ) else { return String::new() };
        let Ok(mut pv) = store.GetValue(&PKEY_Device_FriendlyName) else { return String::new() };
        let name = PropVariantToStringAlloc(&pv)
            .map(|p| {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const _));
                s
            })
            .unwrap_or_default();
        let _ = PropVariantClear(&mut pv);
        name
    }
}

/// First active render device whose name contains one of `filters` (case-insensitive).
/// Marker in the error text when no virtual cable exists (the host may offer to install one).
pub const NO_CABLE: &str = "Host'ta sanal mikrofon cihazı yok";

/// Names of the active output devices (choices for the microphone cable).
pub fn render_names() -> Vec<String> {
    let _com = Com::init();
    let list = || -> Result<Vec<String>> {
        unsafe {
            let list = enumerator()?.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            (0..list.GetCount()?).map(|i| Ok(friendly_name(&list.Item(i)?))).collect()
        }
    };
    list().unwrap_or_default()
}

fn find_render(filters: &[String]) -> Result<(IMMDevice, String)> {
    unsafe {
        let list = enumerator()?.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for i in 0..list.GetCount()? {
            let dev = list.Item(i)?;
            let name = friendly_name(&dev);
            let lower = name.to_lowercase();
            if filters.iter().any(|f| lower.contains(&f.to_lowercase())) {
                return Ok((dev, name));
            }
        }
    }
    bail!("{NO_CABLE} (VB-Cable kurulu mu?)")
}

fn open_client(dev: &IMMDevice, loopback: bool, buffer_ms: i64) -> Result<IAudioClient> {
    unsafe {
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
        init_client(&client, loopback, buffer_ms)?;
        Ok(client)
    }
}

fn init_client(client: &IAudioClient, loopback: bool, buffer_ms: i64) -> Result<()> {
    unsafe {
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let mut flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer_ms * 10_000, 0, &fmt, None)?;
        Ok(())
    }
}

/// Signals that `ActivateAudioInterfaceAsync` has finished.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(std::sync::mpsc::Sender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _op: Ref<IActivateAudioInterfaceAsyncOperation>) -> windows::core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

/// Loopback of everything the PC plays except this process (and its children), so the client's
/// microphone, which we play into the virtual cable, is never sent back to the client.
/// Not tied to an output device. Needs Windows 10 2004 or later.
fn open_loopback_excluding_self() -> Result<IAudioClient> {
    // Boxed: Windows may still read it if the activation outlives our wait.
    let mut params = Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: std::process::id(),
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
            },
        },
    });
    // ManuallyDrop: dropping a PROPVARIANT would free the blob, which `params` owns.
    let mut prop = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    unsafe {
        let inner = &mut *prop.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: &mut *params as *mut _ as *mut u8,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop as *const PROPVARIANT),
            &handler,
        )?;
        if rx.recv_timeout(Duration::from_secs(5)).is_err() {
            std::mem::forget(params);
            bail!("process loopback activation timed out");
        }
        let (mut hr, mut unk) = (HRESULT(0), None::<IUnknown>);
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok()?;
        let client: IAudioClient = unk.context("process loopback: no interface")?.cast()?;
        init_client(&client, true, 40)?;
        Ok(client)
    }
}

/// Reads `dev` (or the loopback of a render device) while `run()`; `emit` gets 5 ms stereo frames.
fn capture(dev: &IMMDevice, loopback: bool, run: &dyn Fn() -> bool, emit: impl FnMut(&[i16])) -> Result<()> {
    capture_client(&open_client(dev, loopback, 40)?, run, emit)
}

fn capture_client(client: &IAudioClient, run: &dyn Fn() -> bool, mut emit: impl FnMut(&[i16])) -> Result<()> {
    unsafe {
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let mut acc: Vec<i16> = Vec::with_capacity(FRAME * 8);
        let result = (|| -> Result<()> {
            while run() {
                while cap.GetNextPacketSize()? > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                    cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    let len = frames as usize * 2;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        acc.resize(acc.len() + len, 0);
                    } else {
                        acc.extend_from_slice(std::slice::from_raw_parts(data as *const i16, len));
                    }
                    cap.ReleaseBuffer(frames)?;
                }
                while acc.len() >= FRAME * 2 {
                    emit(&acc[..FRAME * 2]);
                    acc.drain(..FRAME * 2);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        })();
        let _ = client.Stop();
        result
    }
}

/// Plays what `ring` receives on `dev` while `run()`, keeping about 20 ms queued in the device.
fn render(dev: &IMMDevice, ring: &Ring, gain: &dyn Fn() -> f32, run: &dyn Fn() -> bool) -> Result<()> {
    unsafe {
        let client = open_client(dev, false, 100)?;
        let out: IAudioRenderClient = client.GetService()?;
        let size = client.GetBufferSize()?;
        client.Start()?;
        let mut primed = false;
        let result = (|| -> Result<()> {
            while run() {
                let pad = client.GetCurrentPadding()?;
                let queued = ring.frames();
                if !primed && queued >= PRIME_FRAMES {
                    primed = true;
                }
                if primed && queued == 0 && pad == 0 {
                    primed = false; // underrun: wait for audio to build up again
                }
                if primed {
                    let n = (PAD_FRAMES.saturating_sub(pad)).min(size - pad).min(queued as u32);
                    if n > 0 {
                        let buf = out.GetBuffer(n)?;
                        ring.pop(std::slice::from_raw_parts_mut(buf as *mut i16, n as usize * 2), gain());
                        out.ReleaseBuffer(n, 0)?;
                    }
                }
                ring.trim();
                std::thread::sleep(Duration::from_millis(3));
            }
            Ok(())
        })();
        let _ = client.Stop();
        result
    }
}

/// Retries `f` (default device changed, device unplugged...) until `run()` is false.
fn keep_running(run: &dyn Fn() -> bool, mut f: impl FnMut() -> Result<()>) {
    while run() {
        if let Err(e) = f() {
            eprintln!("audio: {e:#}");
        }
        for _ in 0..10 {
            if !run() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

// ---------------------------------------------------------------- host

/// Host: streams what the PC plays to the client until `stop`, leaving out our own output (the
/// client's microphone). Older Windows: loopback of the default output device, own output included.
pub fn host_send(udp: UdpSocket, dest: SocketAddr, stop: Arc<AtomicBool>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let _com = Com::init();
        precise_timers();
        let run = || !stop.load(Ordering::Relaxed);
        // Kept across retries: the client drops packets whose number goes backwards.
        let mut seq = 0u32;
        keep_running(&run, || {
            let send = |pcm: &[i16]| {
                let _ = udp.send_to(&packet(seq, pcm), dest);
                seq = seq.wrapping_add(1);
            };
            match open_loopback_excluding_self() {
                Ok(client) => capture_client(&client, &run, send),
                Err(e) => {
                    eprintln!("audio: {e:#}; using the default device's loopback");
                    capture(&default_device(eRender)?, true, &run, send)
                }
            }
        });
    })
}

/// Host: plays the client's microphone into a virtual cable device.
pub struct MicSink {
    ring: Arc<Ring>,
    enabled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    filters: Vec<String>,
}

impl MicSink {
    /// `device` is a name fragment; empty = known virtual cables (VB-Cable).
    pub fn start(udp: UdpSocket, peer: IpAddr, device: &str) -> Self {
        let sink = Self {
            ring: Arc::new(Ring::default()),
            enabled: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            filters: if device.trim().is_empty() {
                vec!["CABLE Input".into(), "VB-Audio Virtual Cable".into()]
            } else {
                vec![device.trim().to_string()]
            },
        };
        let (ring, enabled, stop) = (sink.ring.clone(), sink.enabled.clone(), sink.stop.clone());
        std::thread::spawn(move || {
            let _ = udp.set_read_timeout(Some(Duration::from_millis(200)));
            let mut buf = [0u8; 2048];
            let mut last: Option<u32> = None;
            while !stop.load(Ordering::Relaxed) {
                let Ok((n, from)) = udp.recv_from(&mut buf) else { continue };
                if from.ip() != peer || !enabled.load(Ordering::Relaxed) {
                    continue;
                }
                let Some((seq, pcm)) = parse(&buf[..n]) else { continue };
                if last.is_some_and(|l| (seq.wrapping_sub(l) as i32) <= 0) {
                    continue; // late or duplicate
                }
                last = Some(seq);
                ring.push_mono(&pcm);
            }
        });
        sink
    }

    /// Opens or closes the virtual cable; returns the device name or why it is unavailable.
    pub fn enable(&self, on: bool) -> Result<String> {
        if !on {
            self.enabled.store(false, Ordering::Relaxed);
            return Ok(String::new());
        }
        let name = {
            let _com = Com::init();
            find_render(&self.filters)?.1
        };
        if self.enabled.swap(true, Ordering::Relaxed) {
            return Ok(name);
        }
        self.ring.clear();
        let (ring, enabled, stop, filters) =
            (self.ring.clone(), self.enabled.clone(), self.stop.clone(), self.filters.clone());
        std::thread::spawn(move || {
            let _com = Com::init();
            precise_timers();
            let run = || enabled.load(Ordering::Relaxed) && !stop.load(Ordering::Relaxed);
            keep_running(&run, || {
                let (dev, _) = find_render(&filters)?;
                render(&dev, &ring, &|| 1.0, &run)
            });
        });
        Ok(name)
    }
}

impl Drop for MicSink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------- client

/// Client: plays the host audio from `sock`, and sends the microphone to `host` while `ctl.mic_on`.
pub fn client_start(ctl: Arc<Ctl>, sock: UdpSocket, host: SocketAddr, alive: Arc<dyn Fn() -> bool + Send + Sync>) {
    let ring = Arc::new(Ring::default());
    {
        let (ring, alive, sock) = (ring.clone(), alive.clone(), sock.try_clone().expect("audio socket"));
        std::thread::spawn(move || {
            let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
            let mut buf = [0u8; 2048];
            let mut last: Option<u32> = None;
            while alive() {
                let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
                if from.ip() != host.ip() {
                    continue;
                }
                let Some((seq, pcm)) = parse(&buf[..n]) else { continue };
                if last.is_some_and(|l| (seq.wrapping_sub(l) as i32) <= 0) {
                    continue;
                }
                last = Some(seq);
                ring.push(&pcm);
            }
        });
    }
    {
        let (ctl, alive) = (ctl.clone(), alive.clone());
        std::thread::spawn(move || {
            let _com = Com::init();
            precise_timers();
            let run = || alive();
            keep_running(&run, || {
                let dev = default_device(eRender)?;
                render(&dev, &ring, &|| ctl.gain(), &run)
            });
        });
    }
    std::thread::spawn(move || {
        let _com = Com::init();
        precise_timers();
        let mut seq = 0u32;
        while alive() {
            if !ctl.mic_on.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            let run = || alive() && ctl.mic_on.load(Ordering::Relaxed);
            let result = default_device(eCapture).and_then(|dev| {
                capture(&dev, false, &run, |pcm| {
                    let mono: Vec<i16> = pcm.chunks_exact(2).map(|c| ((c[0] as i32 + c[1] as i32) / 2) as i16).collect();
                    let _ = sock.send_to(&packet(seq, &mono), host);
                    seq = seq.wrapping_add(1);
                })
            });
            if let Err(e) = result {
                *ctl.mic_msg.lock().unwrap() = format!("Mikrofon açılamadı: {e:#}");
                ctl.mic_on.store(false, Ordering::Relaxed);
            }
        }
    });
}

// ---------------------------------------------------------------- self test

/// Diagnostics: mutes the default output, plays a tone and checks that the loopback still hears it
/// and that the loopback excluding this process does not.
pub fn selftest(report: &str) -> Result<()> {
    let _com = Com::init();
    precise_timers();
    let dev = default_device(eRender)?;
    let name = friendly_name(&dev);
    let vol: IAudioEndpointVolume = unsafe { dev.Activate(CLSCTX_ALL, None)? };
    let was_muted = unsafe { vol.GetMute()?.as_bool() };
    unsafe { vol.SetMute(true, std::ptr::null())? };

    let result = (|| -> Result<(f64, usize, Result<(f64, usize)>)> {
        let ring = Arc::new(Ring::default());
        let stop = Arc::new(AtomicBool::new(false));
        let player = {
            let (ring, stop) = (ring.clone(), stop.clone());
            std::thread::spawn(move || {
                let _com = Com::init();
                let Ok(dev) = default_device(eRender) else { return };
                let feeder_stop = stop.clone();
                let feeder = std::thread::spawn({
                    let ring = ring.clone();
                    move || {
                        let mut n = 0u64;
                        while !feeder_stop.load(Ordering::Relaxed) {
                            let buf: Vec<i16> = (0..FRAME)
                                .flat_map(|_| {
                                    let v = ((n as f64 * 440.0 * std::f64::consts::TAU / RATE as f64).sin() * 8000.0) as i16;
                                    n += 1;
                                    [v, v]
                                })
                                .collect();
                            ring.push(&buf);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                });
                let _ = render(&dev, &ring, &|| 1.0, &|| !stop.load(Ordering::Relaxed));
                let _ = feeder.join();
            })
        };
        std::thread::sleep(Duration::from_millis(500));
        let measure = |client: &IAudioClient| -> Result<(f64, usize)> {
            let started = std::time::Instant::now();
            let (mut sum, mut count, mut frames) = (0f64, 0usize, 0usize);
            capture_client(client, &|| started.elapsed() < Duration::from_millis(1500), |pcm| {
                frames += 1;
                for &s in pcm {
                    sum += (s as f64) * (s as f64);
                }
                count += pcm.len();
            })?;
            Ok(((sum / count.max(1) as f64).sqrt(), frames))
        };
        let plain = open_client(&dev, true, 40).and_then(|c| measure(&c));
        let excluded = open_loopback_excluding_self().and_then(|c| measure(&c));
        stop.store(true, Ordering::Relaxed);
        let _ = player.join();
        let (rms, frames) = plain?;
        Ok((rms, frames, excluded))
    })();

    unsafe { vol.SetMute(was_muted, std::ptr::null())? };
    let line = match result {
        Ok((rms, frames, excluded)) => format!(
            "device: {name}\nmuted during test: yes (restored to {was_muted})\nloopback frames: {frames}\nloopback RMS: {rms:.1} (tone amplitude 8000 -> expect ~5656)\nexcluding self: {}\n",
            match excluded {
                Ok((rms, frames)) => format!("frames {frames}, RMS {rms:.1} (expect 0 if nothing else plays)"),
                Err(e) => format!("ERROR: {e:#}"),
            }
        ),
        Err(e) => format!("device: {name}\nERROR: {e:#}\n"),
    };
    std::fs::write(report, line).context("write report")?;
    Ok(())
}
