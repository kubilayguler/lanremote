//! Host service: runs inside the launcher, accepts one controller at a time,
//! asks the local user to approve unknown devices, injects input and streams the screen.
mod capture;
mod hwenc;
mod inject;
mod stream;
pub use stream::bench;

use crate::config::{AppConfig, id_key, random_token};
use crate::net;
use crate::proto::{C2H, H2C, InputEvent, Mode, now_us};
use anyhow::{Result, bail};
use crossbeam_channel::Sender;
use eframe::egui;
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, GetClipCursor, GetCursorInfo, GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN,
};

const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);

/// A device waiting for the local user's decision.
pub struct Approval {
    pub name: String,
    pub ip: IpAddr,
    reply: Sender<bool>,
}

/// The device currently controlling this PC.
pub struct ActiveSession {
    pub name: String,
    pub ip: IpAddr,
    pub mode: Mode,
    stream: TcpStream,
    /// Shared with the session thread: all messages to the client go through it.
    writer: Arc<Mutex<TcpStream>>,
}

pub struct HostState {
    pub pending: Mutex<Option<Approval>>,
    pub active: Mutex<Option<ActiveSession>>,
    pub error: Mutex<Option<String>>,
    config: Arc<Mutex<AppConfig>>,
    ctx: egui::Context,
}

impl HostState {
    pub fn answer(&self, allow: bool) {
        if let Some(p) = self.pending.lock().unwrap().take() {
            let _ = p.reply.send(allow);
        }
    }

    /// Opens the shared board here and, during a session, on the controlling PC too.
    pub fn open_pano(&self) -> Result<bool> {
        let pano = crate::pano::ensure(&self.config)?;
        pano.open_local();
        let active = self.active.lock().unwrap();
        let Some(s) = active.as_ref() else { return Ok(false) };
        let msg = H2C::Pano { port: pano.port, token: pano.token.clone() };
        net::send_msg(&mut *s.writer.lock().unwrap(), &msg)?;
        Ok(true)
    }

    pub fn disconnect(&self) {
        if let Some(s) = self.active.lock().unwrap().as_ref() {
            let _ = s.stream.shutdown(Shutdown::Both);
        }
    }
}

pub fn start(port: u16, config: Arc<Mutex<AppConfig>>, ctx: egui::Context) -> Arc<HostState> {
    let state = Arc::new(HostState {
        pending: Mutex::new(None),
        active: Mutex::new(None),
        error: Mutex::new(None),
        config,
        ctx,
    });
    let st = state.clone();
    std::thread::spawn(move || {
        if let Err(e) = listen(port, &st) {
            *st.error.lock().unwrap() = Some(format!("Port {port} açılamadı: {e:#}"));
            st.ctx.request_repaint();
        }
    });
    state
}

fn listen(port: u16, state: &Arc<HostState>) -> Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", port))?;
    let udp = net::udp_socket(SocketAddr::from(([0, 0, 0, 0], port)))?;
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let (state, udp) = (state.clone(), udp.try_clone()?);
        std::thread::spawn(move || {
            if let Err(e) = session(stream, &state, &udp) {
                eprintln!("session: {e:#}");
            }
            state.ctx.request_repaint();
        });
    }
    Ok(())
}

fn session(mut stream: TcpStream, state: &HostState, udp: &UdpSocket) -> Result<()> {
    net::tune_tcp(&stream)?;
    let peer = stream.peer_addr()?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let hello: C2H = net::recv_msg(&mut stream)?;
    stream.set_read_timeout(None)?;
    let C2H::Hello { device_id, name, token, mode, udp_port, fps } = hello else {
        bail!("expected Hello");
    };

    if state.active.lock().unwrap().is_some() || state.pending.lock().unwrap().is_some() {
        net::send_msg(&mut stream, &H2C::Reject("Bu PC şu anda başka bir cihazla meşgul.".into()))?;
        return Ok(());
    }

    // Known device with a valid token connects directly; otherwise ask the local user.
    let key = id_key(device_id);
    let trusted_token = state.config.lock().unwrap().trusted.get(&key).cloned();
    let token = match (trusted_token, token) {
        (Some(t), Some(given)) if t == given => t,
        _ => {
            net::send_msg(&mut stream, &H2C::Pending)?;
            let (tx, rx) = crossbeam_channel::bounded(1);
            *state.pending.lock().unwrap() = Some(Approval { name: name.clone(), ip: peer.ip(), reply: tx });
            state.ctx.request_repaint();
            let allowed = rx.recv_timeout(APPROVAL_TIMEOUT).unwrap_or(false);
            state.pending.lock().unwrap().take();
            state.ctx.request_repaint();
            if !allowed {
                net::send_msg(&mut stream, &H2C::Reject("Bağlantı isteği reddedildi.".into()))?;
                return Ok(());
            }
            let t = random_token();
            let mut cfg = state.config.lock().unwrap();
            cfg.trusted.insert(key, t.clone());
            cfg.save();
            t
        }
    };

    let host_id = state.config.lock().unwrap().device_id;
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    net::send_msg(&mut stream, &H2C::Welcome { width: w as u32, height: h as u32, host_id, token })?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    *state.active.lock().unwrap() = Some(ActiveSession {
        name: name.clone(),
        ip: peer.ip(),
        mode,
        stream: stream.try_clone()?,
        writer: writer.clone(),
    });
    state.ctx.request_repaint();

    let result = run_session(state, stream, writer, peer, mode, udp, udp_port, fps);
    state.active.lock().unwrap().take();
    state.ctx.request_repaint();
    result
}

#[allow(clippy::too_many_arguments)]
fn run_session(
    state: &HostState,
    mut stream: TcpStream,
    writer: Arc<Mutex<TcpStream>>,
    peer: SocketAddr,
    mode: Mode,
    udp: &UdpSocket,
    udp_port: u16,
    fps: u32,
) -> Result<()> {
    let video = if mode == Mode::Video {
        stream::USE_HW.store(state.config.lock().unwrap().hw_encode, std::sync::atomic::Ordering::Relaxed);
        let ctl = stream::VideoCtl::new(udp.try_clone()?, SocketAddr::new(peer.ip(), udp_port));
        let handle = stream::start(ctl.clone(), fps.clamp(1, 240), writer.clone());
        Some((ctl, handle))
    } else {
        None
    };

    // Video mode: tell the client when a game hides + locks the cursor (relative mouse needed).
    let watch_stop = Arc::new(AtomicBool::new(false));
    if mode == Mode::Video {
        let (writer, stop) = (writer.clone(), watch_stop.clone());
        std::thread::spawn(move || watch_cursor_lock(writer, stop));
    }

    let mut injector = inject::Injector::default();
    while let Ok(msg) = net::recv_msg::<C2H, _>(&mut stream) {
        match msg {
            C2H::Input(ev) => injector.apply(ev),
            C2H::SetBitrate { mbps } => {
                if let Some((ctl, _)) = &video {
                    ctl.set_bitrate(mbps);
                }
            }
            C2H::Ping(t) => {
                let pong = H2C::Pong { client_us: t, host_us: now_us() };
                if net::send_msg(&mut *writer.lock().unwrap(), &pong).is_err() {
                    break;
                }
            }
            C2H::RequestKeyframe => {
                if let Some((ctl, _)) = &video {
                    ctl.keyreq.store(true, Ordering::Relaxed);
                }
            }
            C2H::Nack(seqs) => {
                if let Some((ctl, _)) = &video {
                    ctl.nack(&seqs);
                }
            }
            C2H::Report { loss_pct, packets, dropped_frames, queue_ms } => {
                if let Some((ctl, _)) = &video {
                    ctl.report(loss_pct, packets, dropped_frames, queue_ms);
                }
            }
            C2H::OpenPano => match crate::pano::ensure(&state.config) {
                Ok(pano) => {
                    pano.open_local();
                    let msg = H2C::Pano { port: pano.port, token: pano.token.clone() };
                    if net::send_msg(&mut *writer.lock().unwrap(), &msg).is_err() {
                        break;
                    }
                }
                Err(e) => eprintln!("pano: {e:#}"),
            },
            C2H::Hello { .. } => {}
        }
    }
    watch_stop.store(true, Ordering::Relaxed);
    injector.apply(InputEvent::ReleaseAll);
    if let Some((ctl, handle)) = video {
        ctl.stop.store(true, Ordering::Relaxed);
        let _ = handle.join();
    }
    Ok(())
}

/// True when the foreground app hid the cursor and clipped it to part of the screen
/// (Unity `CursorLockMode.Locked`, FPS games). Hidden alone is not enough: some apps
/// hide the pointer while typing.
fn cursor_locked() -> bool {
    unsafe {
        let mut info = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        if GetCursorInfo(&mut info).is_err() || info.flags.0 & CURSOR_SHOWING.0 != 0 {
            return false;
        }
        let mut r = RECT::default();
        if GetClipCursor(&mut r).is_err() {
            return false;
        }
        let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        r.right - r.left < w || r.bottom - r.top < h
    }
}

/// Polls the cursor lock state and notifies the client on change (needs 2 equal polls).
fn watch_cursor_lock(writer: Arc<Mutex<TcpStream>>, stop: Arc<AtomicBool>) {
    let (mut sent, mut last) = (false, false);
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(40));
        let now = cursor_locked();
        if now == last && now != sent {
            if net::send_msg(&mut *writer.lock().unwrap(), &H2C::RelativeMouse(now)).is_err() {
                break;
            }
            sent = now;
        }
        last = now;
    }
}
