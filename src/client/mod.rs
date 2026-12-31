//! Client: borderless egui window showing the host screen, forwarding input.
pub mod hook;
mod navbar;
mod settings;
mod stats;
mod video;

use crate::audio;
use crate::net;
use crate::proto::{C2H, H2C, HostScreen, InputEvent, Mode, now_us};
use anyhow::{Context, Result, bail};
use crossbeam_channel::Sender;
use eframe::egui::{self, Color32, CursorIcon, Pos2, Rect, ResizeDirection, Vec2, ViewportCommand, vec2};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Viewer process settings (passed by the launcher on the command line).
pub struct Config {
    pub host: String,
    pub port: u16,
    pub host_name: String,
    pub device_id: u64,
    pub device_name: String,
    pub token: Option<String>,
    pub mode: Mode,
    pub fps: u32,
    /// Remembered choices of the last session.
    pub prefs: Prefs,
}

#[derive(Clone, Copy)]
pub struct Prefs {
    /// Fixed bitrate in Mbit/s, 0 = automatic.
    pub bitrate: u32,
    pub volume: u32,
    pub pinned: bool,
}

/// Lines on stdout are read by the launcher: `STATUS <text>`, `TOKEN <host_id> <token>`,
/// `CONNECTED`, `ERROR <text>`, `PREF <bitrate|volume|pinned> <number>` (remembered choice).
fn report(kind: &str, text: &str) {
    println!("{kind} {text}");
}

/// State shared between network threads and the UI.
pub struct Shared {
    pub alive: AtomicBool,
    pub frame: Mutex<Option<egui::ColorImage>>,
    pub status: Mutex<String>,
    pub stats: stats::Stats,
    /// Host app locked the cursor: forward relative mouse motion (set by `H2C::RelativeMouse`).
    pub relative: AtomicBool,
    pub audio: Arc<audio::Ctl>,
    /// UAC prompt or lock screen on the host (`H2C::Screen`).
    pub screen: Mutex<HostScreen>,
}

pub fn run(cfg: Config) -> Result<()> {
    match connect(&cfg) {
        Ok((stream, udp, audio, addr)) => run_viewer(cfg, stream, udp, audio, addr),
        Err(e) => {
            report("ERROR", &format!("{e:#}"));
            std::process::exit(1);
        }
    }
}

/// TCP connect + Hello; waits while the host user approves an unknown device.
fn connect(cfg: &Config) -> Result<(TcpStream, std::net::UdpSocket, std::net::UdpSocket, SocketAddr)> {
    let addr: SocketAddr = (cfg.host.as_str(), cfg.port)
        .to_socket_addrs()?
        .next()
        .context("Adres çözümlenemedi")?;
    report("STATUS", &format!("{} bağlanılıyor...", cfg.host_name));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))
        .context("Bağlanılamadı (karşı PC'de LanRemote açık mı, güvenlik duvarı izin veriyor mu?)")?;
    net::tune_tcp(&stream)?;

    let udp = net::udp_socket(SocketAddr::from(([0, 0, 0, 0], 0)))?;
    let udp_port = udp.local_addr()?.port();
    let audio = net::udp_socket(SocketAddr::from(([0, 0, 0, 0], 0)))?;
    let audio_port = if cfg.mode == Mode::Video { audio.local_addr()?.port() } else { 0 };
    net::send_msg(
        &mut stream,
        &C2H::Hello {
            device_id: cfg.device_id,
            name: cfg.device_name.clone(),
            token: cfg.token.clone(),
            mode: cfg.mode,
            udp_port,
            fps: cfg.fps,
            audio_port,
        },
    )?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    loop {
        match net::recv_msg::<H2C, _>(&mut stream).context("Karşı PC yanıt vermedi")? {
            H2C::Pending => {
                report("STATUS", &format!("{} üzerinde onay bekleniyor: orada \"İzin ver\"e tıklayın", cfg.host_name));
                stream.set_read_timeout(Some(Duration::from_secs(75)))?;
            }
            H2C::Welcome { host_id, token, .. } => {
                report("TOKEN", &format!("{} {token}", crate::config::id_key(host_id)));
                report("CONNECTED", "");
                break;
            }
            H2C::Reject(why) => bail!("{why}"),
            H2C::Pong { .. } | H2C::Stats { .. } | H2C::Pano { .. } | H2C::RelativeMouse(_) | H2C::MicStatus { .. } | H2C::MicInfo(_) | H2C::Screen(_) => {}
        }
    }
    stream.set_read_timeout(None)?;
    Ok((stream, udp, audio, addr))
}

fn run_viewer(
    cfg: Config,
    stream: TcpStream,
    udp: std::net::UdpSocket,
    audio_sock: std::net::UdpSocket,
    addr: SocketAddr,
) -> Result<()> {
    let shared = Arc::new(Shared {
        alive: AtomicBool::new(true),
        frame: Mutex::new(None),
        status: Mutex::new(String::new()),
        stats: stats::Stats::default(),
        relative: AtomicBool::new(false),
        audio: Arc::new(audio::Ctl::default()),
        screen: Mutex::new(HostScreen::Normal),
    });
    let prefs = cfg.prefs;
    shared.audio.volume.store(prefs.volume.min(100), Ordering::Relaxed);
    if cfg.mode == Mode::Video {
        let s = shared.clone();
        audio::client_start(shared.audio.clone(), audio_sock, addr, Arc::new(move || s.alive.load(Ordering::Relaxed)));
    }
    hook::set_connected(true);
    hook::set_capture(cfg.mode == Mode::Video);

    let (tx, rx) = crossbeam_channel::unbounded::<C2H>();
    if cfg.mode == Mode::Video && prefs.bitrate != 0 {
        let _ = tx.send(C2H::SetBitrate { mbps: prefs.bitrate });
    }

    // Writer thread: everything to the host goes through one channel.
    {
        let mut w = stream.try_clone()?;
        let shared = shared.clone();
        std::thread::spawn(move || {
            for msg in rx {
                if net::send_msg(&mut w, &msg).is_err() {
                    break;
                }
            }
            shared.alive.store(false, Ordering::Relaxed);
        });
    }
    // Commands from the launcher on stdin: `PANO` = open the shared board on both PCs.
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if line.trim() == "PANO" && tx.send(C2H::OpenPano).is_err() {
                    break;
                }
            }
        });
    }
    // Pinger.
    {
        let tx = tx.clone();
        let shared = shared.clone();
        std::thread::spawn(move || {
            while shared.alive.load(Ordering::Relaxed) {
                if tx.send(C2H::Ping(now_us())).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        });
    }

    let mode = cfg.mode;
    let device_name = cfg.device_name.clone();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("LanRemote - {}", cfg.host_name))
            .with_decorations(false)
            .with_inner_size([1280.0, 720.0])
            .with_min_inner_size([480.0, 270.0]),
        ..Default::default()
    };
    let mut options = options;
    // Low latency: no vsync wait, at most one queued frame.
    options.wgpu_options.surface.present_mode = eframe::wgpu::PresentMode::AutoNoVsync;
    options.wgpu_options.surface.desired_maximum_frame_latency = Some(1);

    let result = eframe::run_native(
        "LanRemote",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            // Reader thread: pongs -> RTT.
            {
                let mut r = stream;
                let shared = shared.clone();
                let ctx = ctx.clone();
                std::thread::spawn(move || {
                    let mut clock = stats::ClockSync::default();
                    while let Ok(msg) = net::recv_msg::<H2C, _>(&mut r) {
                        let st = &shared.stats;
                        match msg {
                            H2C::Pong { client_us, host_us } => clock.on_pong(st, client_us, host_us, now_us()),
                            H2C::Pano { port, token } => {
                                let url = format!(
                                    "http://{}:{port}/?k={token}&n={}",
                                    addr.ip(),
                                    crate::pano::pct_encode(&device_name)
                                );
                                crate::pano::open_url(&url);
                                report("STATUS", "Pano iki bilgisayarda açıldı");
                            }
                            H2C::MicStatus { ok, text } => {
                                if !ok {
                                    shared.audio.mic_on.store(false, Ordering::Relaxed);
                                }
                                *shared.audio.mic_msg.lock().unwrap() = if ok { String::new() } else { text };
                                ctx.request_repaint();
                            }
                            H2C::MicInfo(text) => {
                                *shared.audio.mic_msg.lock().unwrap() = text;
                                ctx.request_repaint();
                            }
                            H2C::Screen(s) => {
                                *shared.screen.lock().unwrap() = s;
                                ctx.request_repaint();
                            }
                            H2C::RelativeMouse(on) => {
                                shared.relative.store(on, Ordering::Relaxed);
                                ctx.request_repaint();
                            }
                            H2C::Stats { encode_ms, bitrate_kbps, send_mbps, retransmits } => {
                                st.encode_ms.set(encode_ms);
                                st.bitrate_kbps.store(bitrate_kbps, Ordering::Relaxed);
                                st.send_mbps.set(send_mbps);
                                st.retransmits.store(retransmits, Ordering::Relaxed);
                            }
                            _ => {}
                        }
                    }
                    shared.alive.store(false, Ordering::Relaxed);
                    hook::set_connected(false);
                    ctx.request_repaint();
                });
            }
            if mode == Mode::Video {
                let (tx, shared, ctx) = (tx.clone(), shared.clone(), ctx.clone());
                std::thread::spawn(move || video::receive_loop(udp, addr, tx, shared, ctx));
            }
            if let Err(e) = hook::install(tx.clone(), ctx.clone()) {
                eprintln!("keyboard hook failed: {e:#}");
            }
            Ok(Box::new(App::new(mode, tx, shared, prefs)))
        }),
    );
    // Network threads are detached; exit the whole process when the window closes.
    if let Err(e) = result {
        eprintln!("window error: {e}");
    }
    std::process::exit(0);
}

struct App {
    mode: Mode,
    tx: Sender<C2H>,
    shared: Arc<Shared>,
    texture: Option<egui::TextureHandle>,
    video_rect: Rect,
    navbar_rect: Option<Rect>,
    /// User-chosen navbar position, relative to the default top-center spot.
    navbar_offset: Vec2,
    /// Last pointer position of an active Shift+drag of the navbar.
    nav_drag_from: Option<Pos2>,
    /// Last visible navbar rect; hover zone that reveals it again once hidden.
    navbar_last_rect: Option<Rect>,
    navbar_until: f64,
    pinned: bool,
    bitrate_sel: u32,
    /// Volume last reported to the launcher (sent once the slider is released).
    saved_volume: u32,
    popup_open: bool,
    grabbed: bool,
    focused: bool,
    pressed: [bool; 5],
    last_abs: Option<(f32, f32)>,
    rel_acc: Vec2,
}

impl App {
    fn new(mode: Mode, tx: Sender<C2H>, shared: Arc<Shared>, prefs: Prefs) -> Self {
        Self {
            mode,
            tx,
            shared,
            texture: None,
            video_rect: Rect::NOTHING,
            navbar_rect: None,
            navbar_offset: Vec2::ZERO,
            nav_drag_from: None,
            navbar_last_rect: None,
            navbar_until: 4.0,
            pinned: prefs.pinned,
            bitrate_sel: prefs.bitrate,
            saved_volume: prefs.volume,
            popup_open: false,
            grabbed: false,
            focused: true,
            pressed: [false; 5],
            last_abs: None,
            rel_acc: Vec2::ZERO,
        }
    }

    fn send(&self, ev: InputEvent) {
        let _ = self.tx.send(C2H::Input(ev));
    }

    fn over_navbar(&self, p: Pos2) -> bool {
        !self.grabbed && (self.popup_open || self.nav_drag_from.is_some() || self.navbar_rect.is_some_and(|r| r.expand(4.0).contains(p)))
    }

    /// Moves the navbar by `d`, keeping it on screen (default spot is top-center, 6 px down).
    fn move_navbar(&mut self, d: Vec2, screen: Rect) {
        let half = (screen.width() / 2.0 - 40.0).max(0.0);
        let o = self.navbar_offset + d;
        self.navbar_offset = vec2(o.x.clamp(-half, half), o.y.clamp(0.0, (screen.height() - 40.0).max(0.0)));
    }

    fn release_all(&mut self) {
        self.pressed = [false; 5];
        self.send(InputEvent::ReleaseAll);
    }

    /// Edge zone for resizing the borderless window.
    fn resize_dir(screen: Rect, p: Pos2) -> Option<ResizeDirection> {
        const M: f32 = 6.0;
        let (l, r) = (p.x - screen.left() < M, screen.right() - p.x < M);
        let (t, b) = (p.y - screen.top() < M, screen.bottom() - p.y < M);
        Some(match (l, r, t, b) {
            (true, _, true, _) => ResizeDirection::NorthWest,
            (_, true, true, _) => ResizeDirection::NorthEast,
            (true, _, _, true) => ResizeDirection::SouthWest,
            (_, true, _, true) => ResizeDirection::SouthEast,
            (true, ..) => ResizeDirection::West,
            (_, true, ..) => ResizeDirection::East,
            (_, _, true, _) => ResizeDirection::North,
            (_, _, _, true) => ResizeDirection::South,
            _ => return None,
        })
    }

    fn handle_input(&mut self, ctx: &egui::Context, screen: Rect, nav_over_button: bool) {
        let capture = hook::CAPTURE.load(Ordering::Relaxed) && hook::CONNECTED.load(Ordering::Relaxed);
        // Raw deltas: Input mode always, Video mode while the host app locks the cursor.
        let relative = self.mode == Mode::Input || self.shared.relative.load(Ordering::Relaxed);
        let (events, pointer, windowed) = ctx.input(|i| {
            let vp = i.viewport();
            let windowed = !vp.fullscreen.unwrap_or(false) && !vp.maximized.unwrap_or(false);
            (i.events.clone(), i.pointer.latest_pos(), windowed)
        });

        // Resize edges (borderless window).
        let resize = if windowed && !self.grabbed { pointer.and_then(|p| Self::resize_dir(screen, p)) } else { None };
        if let Some(dir) = resize {
            ctx.set_cursor_icon(match dir {
                ResizeDirection::East | ResizeDirection::West => CursorIcon::ResizeHorizontal,
                ResizeDirection::North | ResizeDirection::South => CursorIcon::ResizeVertical,
                ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::ResizeNwSe,
                _ => CursorIcon::ResizeNeSw,
            });
        }

        let mut wheel = Vec2::ZERO;
        for ev in events {
            match ev {
                egui::Event::WindowFocused(f) => {
                    self.focused = f;
                    if !f {
                        self.release_all();
                        if self.mode == Mode::Input {
                            hook::set_capture(false);
                        }
                    }
                }
                egui::Event::PointerMoved(p) if self.nav_drag_from.is_some() => {
                    let from = self.nav_drag_from.replace(p).unwrap();
                    self.move_navbar(p - from, screen);
                }
                egui::Event::PointerButton { button: egui::PointerButton::Primary, pressed: false, .. }
                    if self.nav_drag_from.is_some() =>
                {
                    self.nav_drag_from = None;
                }
                egui::Event::PointerMoved(p) if capture && self.mode == Mode::Video && !relative => {
                    if self.video_rect.contains(p) && !self.over_navbar(p) {
                        let r = self.video_rect;
                        self.last_abs = Some(((p.x - r.left()) / r.width(), (p.y - r.top()) / r.height()));
                    }
                }
                egui::Event::MouseMoved(d) if capture && relative && self.grabbed => {
                    self.rel_acc += d;
                }
                egui::Event::PointerButton { pos, button, pressed, .. } => {
                    let idx = button as usize;
                    if pressed {
                        if let (Some(dir), egui::PointerButton::Primary) = (resize, button) {
                            ctx.send_viewport_cmd(ViewportCommand::BeginResize(dir));
                            continue;
                        }
                        if self.over_navbar(pos) {
                            // Shift+drag moves the navbar; Alt+drag moves the window.
                            if button == egui::PointerButton::Primary && !nav_over_button && !self.grabbed {
                                let m = ctx.input(|i| i.modifiers);
                                if m.shift || hook::SHIFT_DOWN.load(Ordering::Relaxed) {
                                    self.nav_drag_from = Some(pos);
                                } else if m.alt || hook::ALT_DOWN.load(Ordering::Relaxed) {
                                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                                }
                            }
                            continue;
                        }
                        if self.mode == Mode::Input && !capture {
                            // First click in input mode grabs the mouse; it is not forwarded.
                            if button == egui::PointerButton::Primary {
                                hook::set_capture(true);
                            }
                            continue;
                        }
                        let inside = relative || self.video_rect.contains(pos);
                        if capture && inside {
                            if self.mode == Mode::Video && !relative {
                                let r = self.video_rect;
                                self.send(InputEvent::MouseAbs {
                                    x: (pos.x - r.left()) / r.width(),
                                    y: (pos.y - r.top()) / r.height(),
                                });
                            }
                            self.pressed[idx] = true;
                            self.send(InputEvent::MouseButton { button: idx as u8, down: true });
                        }
                    } else if self.pressed[idx] {
                        self.pressed[idx] = false;
                        self.send(InputEvent::MouseButton { button: idx as u8, down: false });
                    }
                }
                egui::Event::MouseWheel { unit, delta, .. } if capture => {
                    let inside = relative
                        || pointer.is_some_and(|p| self.video_rect.contains(p) && !self.over_navbar(p));
                    if inside {
                        let k = match unit {
                            egui::MouseWheelUnit::Line => 120.0,
                            egui::MouseWheelUnit::Page => 360.0,
                            egui::MouseWheelUnit::Point => 3.0,
                        };
                        wheel += delta * k;
                    }
                }
                _ => {}
            }
        }

        if let Some((x, y)) = self.last_abs.take() {
            self.send(InputEvent::MouseAbs { x, y });
        }
        let (dx, dy) = (self.rel_acc.x.trunc(), self.rel_acc.y.trunc());
        if dx != 0.0 || dy != 0.0 {
            self.rel_acc -= vec2(dx, dy);
            self.send(InputEvent::MouseRel { dx: dx as i32, dy: dy as i32 });
        }
        if wheel != Vec2::ZERO {
            self.send(InputEvent::Wheel { dx: -wheel.x.round() as i32, dy: wheel.y.round() as i32 });
        }

        // Input mode: confine + hide the cursor while controlling the host.
        let want_grab = relative && capture && self.focused;
        if want_grab != self.grabbed {
            self.grabbed = want_grab;
            self.rel_acc = Vec2::ZERO;
            ctx.send_viewport_cmd(ViewportCommand::CursorGrab(if want_grab {
                egui::CursorGrab::Confined
            } else {
                egui::CursorGrab::None
            }));
            ctx.send_viewport_cmd(ViewportCommand::CursorVisible(!want_grab));
        }
    }
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 1.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let screen = ui.max_rect();
        let time = ctx.input(|i| i.time);

        if let Some(img) = self.shared.frame.lock().unwrap().take() {
            match &mut self.texture {
                Some(t) if t.resolution() == img.resolution() => t.set(img, egui::TextureOptions::LINEAR),
                _ => self.texture = Some(ctx.load_texture("video", img, egui::TextureOptions::LINEAR)),
            }
        }

        let painter = ui.painter().clone();
        painter.rect_filled(screen, 0.0, Color32::BLACK);
        let connected = self.shared.alive.load(Ordering::Relaxed);
        let capture = hook::CAPTURE.load(Ordering::Relaxed);

        match (self.mode, &self.texture) {
            (Mode::Video, Some(tex)) => {
                let size = tex.resolution_vec2();
                let scale = (screen.width() / size.x).min(screen.height() / size.y);
                self.video_rect = Rect::from_center_size(screen.center(), size * scale);
                painter.image(
                    tex.id(),
                    self.video_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            (Mode::Video, None) => {
                self.video_rect = Rect::NOTHING;
                let status = self.shared.status.lock().unwrap().clone();
                let msg = if status.is_empty() { "Waiting for video...".to_string() } else { status };
                painter.text(screen.center(), egui::Align2::CENTER_CENTER, msg, egui::FontId::proportional(16.0), Color32::GRAY);
            }
            (Mode::Input, _) => {
                let msg = if capture {
                    "Controlling host  -  Ctrl+Alt+Shift to release"
                } else {
                    "Click to control host  -  Ctrl+Alt+Shift toggles"
                };
                painter.text(screen.center(), egui::Align2::CENTER_CENTER, msg, egui::FontId::proportional(18.0), Color32::LIGHT_GRAY);
            }
        }
        let host_screen = *self.shared.screen.lock().unwrap();
        let notice = match host_screen {
            HostScreen::Uac { remote: false } => {
                Some("Host'ta yönetici izni bekleniyor\nEvet / Hayır host'un başında seçilmeli. Görüntü sonra kendiliğinden döner.")
            }
            HostScreen::Locked => Some("Host'ta kilit ekranı açık\nGörüntü, kilit açılınca kendiliğinden döner."),
            _ => None,
        };
        if let (true, Some(text)) = (connected, notice) {
            painter.rect_filled(screen, 0.0, Color32::from_black_alpha(170));
            painter.text(screen.center(), egui::Align2::CENTER_CENTER, text, egui::FontId::proportional(18.0), navbar::YELLOW);
        }
        if !connected {
            painter.text(
                screen.center() + vec2(0.0, 32.0),
                egui::Align2::CENTER_CENTER,
                "Connection lost",
                egui::FontId::proportional(18.0),
                navbar::RED,
            );
        }

        // Navbar: always visible in input mode; in video mode revealed near the top edge.
        let pointer = ctx.input(|i| i.pointer.latest_pos());
        if pointer.is_some_and(|p| {
            p.y - screen.top() < 48.0 || self.over_navbar(p) || self.navbar_last_rect.is_some_and(|r| r.expand(12.0).contains(p))
        }) || !connected || self.popup_open {
            self.navbar_until = time + 1.5;
        }
        let visible = self.mode == Mode::Input || self.pinned || time < self.navbar_until;
        let alpha = ctx.animate_bool_with_time(egui::Id::unique("navbar_fade"), visible, 0.2);
        let st = &self.shared.stats;
        let video = self.mode == Mode::Video;
        let au = &self.shared.audio;
        let stats = navbar::Stats {
            audio: video.then(|| navbar::AudioView {
                volume: au.volume.load(Ordering::Relaxed),
                muted: au.muted.load(Ordering::Relaxed),
                mic_on: au.mic_on.load(Ordering::Relaxed),
                mic_msg: au.mic_msg.lock().unwrap().clone(),
            }),
            fps: video.then(|| st.fps.opt().unwrap_or(0.0)),
            rtt_ms: st.rtt_ms.opt(),
            latency_ms: if video { st.latency_ms.opt() } else { None },
            loss_pct: if video { st.loss_pct.opt() } else { None },
            details: if video { detail_lines(st) } else { Vec::new() },
            connected,
            resolution: self.texture.as_ref().map(|t| t.resolution()),
            bitrate_mbps: video.then(|| st.bitrate_kbps.load(Ordering::Relaxed) as f32 / 1000.0).filter(|b| *b > 0.0),
            bitrate_sel: self.bitrate_sel,
            show_bitrate: video,
            pinned: self.pinned,
            char_mode: hook::CHAR_MODE.load(Ordering::Relaxed),
        };
        let nav = navbar::show(&ctx, &stats, alpha, !self.grabbed, self.navbar_offset);
        if nav.reset_pos {
            self.navbar_offset = Vec2::ZERO;
        }
        self.navbar_rect = nav.rect;
        if nav.rect.is_some() {
            self.navbar_last_rect = nav.rect;
        }
        self.popup_open = nav.popup_open;
        if nav.toggle_pin {
            self.pinned = !self.pinned;
            report("PREF", &format!("pinned {}", self.pinned as u8));
        }
        if nav.toggle_mute {
            au.muted.fetch_xor(true, Ordering::Relaxed);
        }
        if let Some(v) = nav.set_volume {
            au.volume.store(v, Ordering::Relaxed);
            au.muted.store(v == 0, Ordering::Relaxed);
        }
        let volume = au.volume.load(Ordering::Relaxed);
        if volume != self.saved_volume && !ctx.input(|i| i.pointer.any_down()) {
            self.saved_volume = volume;
            report("PREF", &format!("volume {volume}"));
        }
        if nav.toggle_mic {
            let on = !au.mic_on.load(Ordering::Relaxed);
            au.mic_on.store(on, Ordering::Relaxed);
            au.mic_msg.lock().unwrap().clear();
            let _ = self.tx.send(C2H::MicEnable(on));
        }
        if nav.toggle_char {
            hook::set_char_mode(!hook::CHAR_MODE.load(Ordering::Relaxed));
        }
        if let Some(sel) = nav.set_bitrate {
            self.bitrate_sel = sel;
            report("PREF", &format!("bitrate {sel}"));
            let _ = self.tx.send(C2H::SetBitrate { mbps: sel });
        }

        self.handle_input(&ctx, screen, nav.over_button || nav.popup_open);

        // Keep stats and fade animation fresh even when no video frames arrive.
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

/// Tooltip lines for the navbar (hover over the numbers).
fn detail_lines(st: &stats::Stats) -> Vec<String> {
    let f = |v: Option<f32>, unit: &str| v.map_or("-".to_string(), |v| format!("{v:.1} {unit}"));
    vec![
        format!("Görüntü gecikmesi (yakalama > ekran): {}", f(st.latency_ms.opt(), "ms")),
        format!("Ağ gidiş-dönüş (RTT): {}", f(st.rtt_ms.opt(), "ms")),
        format!("Kodlama (host): {}   Çözme: {}", f(st.encode_ms.opt(), "ms"), f(st.decode_ms.opt(), "ms")),
        format!(
            "Bitrate hedefi: {:.1} Mbit/s   Gönderilen: {}   Alınan: {}",
            st.bitrate_kbps.load(Ordering::Relaxed) as f32 / 1000.0,
            f(st.send_mbps.opt(), "Mbit/s"),
            f(st.recv_mbps.opt(), "Mbit/s")
        ),
        format!(
            "Ağ kaybı: {}   İstenen/yeniden gönderilen paket: {}/{}   Atlanan kare: {}",
            f(st.loss_pct.opt(), "%"),
            st.nacked.load(Ordering::Relaxed),
            st.retransmits.load(Ordering::Relaxed),
            st.dropped.load(Ordering::Relaxed)
        ),
    ]
}
