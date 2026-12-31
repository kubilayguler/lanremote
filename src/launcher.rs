//! Main menu window: lists LanRemote PCs on the LAN, connects with one click,
//! and hosts this PC (approval prompts, active session).
use crate::config::{AppConfig, device_name, id_key};
use crate::desktop;
use crate::discovery::{self, Discovery};
use crate::host::secure::{self, Installed};
use crate::host::{self, HostState};
use crate::proto::DEFAULT_PORT;
use anyhow::Result;
use eframe::egui::{self, Color32, RichText, Stroke};
use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const GREEN: Color32 = Color32::from_rgb(80, 200, 120);
const YELLOW: Color32 = Color32::from_rgb(240, 200, 60);
const RED: Color32 = Color32::from_rgb(235, 80, 70);

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Info,
    Ok,
    Err,
}

#[derive(Clone)]
enum Codec {
    Checking,
    Ready,
    Failed(String),
}

struct Viewer {
    child: Child,
    /// Commands to the viewer process (`PANO`).
    stdin: Option<ChildStdin>,
    target: String,
}

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Computers,
    Settings,
}

struct Launcher {
    page: Page,
    /// Commands from the tray icon and from later starts of the app.
    commands: crossbeam_channel::Receiver<desktop::Cmd>,
    /// Closed to the tray (or started hidden by Windows).
    in_tray: bool,
    quitting: bool,
    frames: u32,
    autostart: bool,
    /// Output device names for the microphone choice, read when the settings page opens.
    devices: Vec<String>,
    secure: (Instant, Installed),
    secure_busy: Arc<AtomicBool>,
    cfg: Arc<Mutex<AppConfig>>,
    name: String,
    ip: String,
    host: Arc<HostState>,
    disc: Result<Arc<Discovery>, String>,
    codec: Arc<Mutex<Codec>>,
    viewer: Option<Viewer>,
    status: Arc<Mutex<Option<(String, Kind)>>>,
    manual_ip: String,
    /// The user was already alerted about the open question.
    attention: bool,
    /// Menu window hidden while a viewer window is open (the host service keeps running).
    hide: Arc<AtomicBool>,
    is_hidden: bool,
}

pub fn run(instance: desktop::Instance, startup: bool) -> Result<()> {
    // Keep the "start with Windows" entry valid when the exe was moved.
    let autostart = desktop::autostart();
    if autostart {
        let _ = desktop::set_autostart(true);
    }
    let cfg = Arc::new(Mutex::new(AppConfig::load()));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LanRemote")
            .with_icon(egui::IconData {
                rgba: desktop::icon_rgba(),
                width: desktop::ICON_SIZE as u32,
                height: desktop::ICON_SIZE as u32,
            })
            .with_inner_size([1280.0, 720.0])
            .with_min_inner_size([960.0, 600.0])
            .with_clamp_size_to_monitor_size(true),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "LanRemote",
        options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            ctx.set_visuals(egui::Visuals::dark());
            let (my_id, name) = (cfg.lock().unwrap().device_id, device_name());

            // LANREMOTE_PORT: host on another port (e.g. a second instance for testing).
            let port = std::env::var("LANREMOTE_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
            let host = host::start(port, cfg.clone(), ctx.clone());
            let disc = Discovery::start(my_id, name.clone(), port, ctx.clone())
                .map_err(|e| format!("Keşif portu açılamadı: {e}"));

            // Fetch the video codec in the background on first run.
            let codec = Arc::new(Mutex::new(Codec::Checking));
            {
                let (codec, ctx) = (codec.clone(), ctx.clone());
                std::thread::spawn(move || {
                    let r = crate::h264::ensure_dll().and_then(|_| crate::h264::load_api().map(|_| ()));
                    *codec.lock().unwrap() = match r {
                        Ok(()) => Codec::Ready,
                        Err(e) => Codec::Failed(format!("{e:#}")),
                    };
                    ctx.request_repaint();
                });
            }

            let (tx, commands) = crossbeam_channel::unbounded();
            let send = desktop::forward(tx, ctx.clone());
            instance.watch(send.clone());
            desktop::start_tray(send);
            let in_tray = startup && cfg.lock().unwrap().start_hidden;

            Ok(Box::new(Launcher {
                page: Page::Computers,
                commands,
                in_tray,
                quitting: false,
                frames: 0,
                autostart,
                devices: Vec::new(),
                secure: (Instant::now(), secure::installed()),
                secure_busy: Arc::new(AtomicBool::new(false)),
                cfg,
                ip: discovery::local_ip().map(|i| i.to_string()).unwrap_or_else(|| "?".into()),
                name,
                host,
                disc,
                codec,
                viewer: None,
                status: Arc::new(Mutex::new(None)),
                manual_ip: String::new(),
                attention: false,
                hide: Arc::new(AtomicBool::new(false)),
                is_hidden: false,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

impl Launcher {
    fn set_status(&self, text: impl Into<String>, kind: Kind) {
        *self.status.lock().unwrap() = Some((text.into(), kind));
    }

    /// Starts the viewer as a separate process of this same exe.
    fn connect(&mut self, ctx: &egui::Context, target: String, ip: String, port: u16, host_id: Option<u64>) {
        if self.viewer.is_some() {
            return;
        }
        let cfg = self.cfg.lock().unwrap().clone();
        let exe = match std::env::current_exe() {
            Ok(e) => e,
            Err(e) => return self.set_status(format!("{e}"), Kind::Err),
        };
        let mut cmd = Command::new(exe);
        cmd.args(["client", &ip, "--port", &port.to_string(), "--host-name", &target])
            .args(["--device-id", &cfg.device_id.to_string(), "--device-name", &self.name])
            .args(["--mode", if cfg.video { "video" } else { "input" }])
            .args(["--fps", &cfg.fps.to_string()])
            .args(["--bitrate", &cfg.view_bitrate.to_string(), "--volume", &cfg.view_volume.to_string()]);
        if cfg.view_pinned {
            cmd.arg("--pinned");
        }
        if let Some(token) = host_id.and_then(|id| cfg.known_hosts.get(&id_key(id))) {
            cmd.args(["--token", token]);
        }
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return self.set_status(format!("Başlatılamadı: {e}"), Kind::Err),
        };
        self.set_status(format!("{target} bağlanılıyor..."), Kind::Info);

        let stdout = child.stdout.take().unwrap();
        let (status, cfg, ctx, name, hide) =
            (self.status.clone(), self.cfg.clone(), ctx.clone(), target.clone(), self.hide.clone());
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                let (kind, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
                let update = match kind {
                    "STATUS" => Some((rest.to_string(), Kind::Info)),
                    "ERROR" => Some((rest.to_string(), Kind::Err)),
                    "CONNECTED" => {
                        hide.store(true, Ordering::Relaxed);
                        Some((format!("{name} bağlı"), Kind::Ok))
                    }
                    "TOKEN" => {
                        if let Some((id, token)) = rest.split_once(' ') {
                            let mut c = cfg.lock().unwrap();
                            c.known_hosts.insert(id.to_string(), token.to_string());
                            c.save();
                        }
                        None
                    }
                    "PREF" => {
                        if let Some((key, Ok(v))) = rest.split_once(' ').map(|(k, v)| (k, v.parse::<u32>())) {
                            let mut c = cfg.lock().unwrap();
                            match key {
                                "bitrate" => c.view_bitrate = v,
                                "volume" => c.view_volume = v,
                                "pinned" => c.view_pinned = v != 0,
                                _ => {}
                            }
                            c.save();
                        }
                        None
                    }
                    _ => None,
                };
                if let Some(u) = update {
                    *status.lock().unwrap() = Some(u);
                    ctx.request_repaint();
                }
            }
            hide.store(false, Ordering::Relaxed);
            ctx.request_repaint();
        });
        let stdin = child.stdin.take();
        self.viewer = Some(Viewer { child, stdin, target });
    }

    /// Opens the shared board (LAN Pano). During a remote session it opens on both PCs:
    /// the controlled PC serves it, the controlling PC opens the same board over the LAN.
    fn open_pano(&mut self) {
        if let Some(v) = &mut self.viewer {
            let target = v.target.clone();
            let sent = v.stdin.as_mut().is_some_and(|s| s.write_all(b"PANO\n").and_then(|_| s.flush()).is_ok());
            if sent {
                return self.set_status(format!("Pano {target} ile açılıyor..."), Kind::Info);
            }
        }
        let peer = self.host.active.lock().unwrap().as_ref().map(|a| a.name.clone());
        match self.host.open_pano() {
            Ok(true) => self.set_status(format!("Pano {} ile açıldı", peer.unwrap_or_default()), Kind::Ok),
            Ok(false) => self.set_status(
                "Pano açıldı. Bağlı bilgisayar yok: önce bağlanın ya da telefonla QR kodu okutun.",
                Kind::Info,
            ),
            Err(e) => self.set_status(format!("Pano açılamadı: {e:#}"), Kind::Err),
        }
    }

    fn pano_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        let connected = self.viewer.is_some() || self.host.active.lock().unwrap().is_some();
        let btn = egui::Button::new(RichText::new("Panoyu aç").size(16.0).strong())
            .min_size(egui::vec2(ui.available_width(), 36.0));
        let hint = if connected {
            "Metin, resim ve dosyaları iki bilgisayar arasında paylaş"
        } else {
            "Bağlıyken iki bilgisayarda birden açılır"
        };
        if ui.add(btn).on_hover_text(hint).clicked() {
            self.open_pano();
        }
        ui.add_space(6.0);
    }

    /// Hides the menu window while the viewer is open or the app is in the tray; shows it again
    /// when this PC needs a decision from the user.
    fn sync_visibility(&mut self, ctx: &egui::Context) {
        let asking = self.host.pending.lock().unwrap().is_some()
            || matches!(*self.host.cable.lock().unwrap(), crate::host::Cable::Asking(_));
        let viewing = self.hide.load(Ordering::Relaxed) && self.viewer.is_some();
        let want_hidden = (self.in_tray || viewing) && !asking;
        if want_hidden != self.is_hidden {
            self.is_hidden = want_hidden;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(!want_hidden));
            if !want_hidden {
                focus_window(ctx);
            }
        }
        if !asking {
            self.attention = false;
        } else if !self.attention {
            self.attention = true;
            focus_window(ctx);
            ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(egui::UserAttentionType::Critical));
        }
    }

    fn handle_commands(&mut self, ctx: &egui::Context) {
        while let Ok(cmd) = self.commands.try_recv() {
            match cmd {
                desktop::Cmd::Show => {
                    self.in_tray = false;
                    self.hide.store(false, Ordering::Relaxed);
                    focus_window(ctx);
                }
                desktop::Cmd::Quit => {
                    self.quitting = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    ctx.request_repaint();
                }
            }
        }
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting && self.cfg.lock().unwrap().close_to_tray {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.in_tray = true;
        }
    }

    fn poll_viewer(&mut self) {
        let exited = self.viewer.as_mut().is_some_and(|v| matches!(v.child.try_wait(), Ok(Some(_))));
        if exited {
            let target = self.viewer.take().map(|v| v.target).unwrap_or_default();
            let was_error = matches!(*self.status.lock().unwrap(), Some((_, Kind::Err)));
            if !was_error {
                self.set_status(format!("{target} bağlantısı kapandı"), Kind::Info);
            }
        }
    }

    fn host_section(&mut self, ui: &mut egui::Ui) {
        if let Some(err) = self.host.error.lock().unwrap().clone() {
            ui.colored_label(RED, err);
        }

        let pending = self.host.pending.lock().unwrap().as_ref().map(|p| (p.name.clone(), p.ip));
        if let Some((name, ip)) = pending {
                card(ui, YELLOW, |ui| {
                    ui.label(RichText::new(format!("{name} ({ip})")).strong());
                    ui.label("bu bilgisayarı kontrol etmek istiyor.");
                    ui.horizontal(|ui| {
                        if ui.button(RichText::new("İzin ver").color(GREEN)).clicked() {
                            self.host.answer(true);
                        }
                        if ui.button("Reddet").clicked() {
                            self.host.answer(false);
                        }
                    });
                    ui.label(RichText::new("İzin verilen cihaz hatırlanır, sonraki bağlantılar onaysız açılır.").small().weak());
                });
        }

        enum CableUi {
            Ask,
            Busy,
            None,
        }
        let cable = match &*self.host.cable.lock().unwrap() {
            crate::host::Cable::Asking(_) => CableUi::Ask,
            crate::host::Cable::Installing => CableUi::Busy,
            crate::host::Cable::Idle => CableUi::None,
        };
        match cable {
            CableUi::Ask => {
                card(ui, YELLOW, |ui| {
                    ui.label(RichText::new("Sanal mikrofon kurulsun mu?").strong());
                    ui.label("Bağlı cihazın mikrofonu için VB-Cable (vb-audio.com) indirilip kurulacak. Windows yönetici izni isteyecek.");
                    ui.horizontal(|ui| {
                        if ui.button(RichText::new("İndir ve kur").color(GREEN)).clicked() {
                            self.host.answer_cable(true);
                        }
                        if ui.button("Vazgeç").clicked() {
                            self.host.answer_cable(false);
                        }
                    });
                });
            }
            CableUi::Busy => {
                card(ui, YELLOW, |ui| {
                    ui.label("Sanal mikrofon (VB-Cable) kuruluyor... Yönetici izni penceresini onaylayın.");
                });
            }
            CableUi::None => {}
        }

        let active = self.host.active.lock().unwrap().as_ref().map(|a| (a.name.clone(), a.ip, a.mode));
        if let Some((name, ip, mode)) = active {
            card(ui, GREEN, |ui| {
                let what = match mode {
                    crate::proto::Mode::Video => "ekran + kontrol",
                    crate::proto::Mode::Input => "fare/klavye",
                };
                ui.label(RichText::new(format!("{name} ({ip}) bu PC'yi kontrol ediyor")).strong());
                ui.horizontal(|ui| {
                    ui.label(RichText::new(what).weak());
                    if ui.button("Bağlantıyı kes").clicked() {
                        self.host.disconnect();
                    }
                });
            });
        }
    }

    fn peers_section(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Ağdaki bilgisayarlar").size(22.0).strong());
        ui.add_space(4.0);
        let peers = match &self.disc {
            Ok(d) => d.list(),
            Err(e) => {
                ui.colored_label(RED, e);
                Vec::new()
            }
        };
        if peers.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Aranıyor... Diğer bilgisayarda da LanRemote açık olmalı.").weak());
            });
        }
        let busy = self.viewer.is_some();
        let known = self.cfg.lock().unwrap().known_hosts.clone();
        let ctx = ui.ctx().clone();
        for p in peers {
            let mut clicked = false;
            card(ui, Color32::from_gray(70), |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&p.name).size(15.0).strong());
                        let paired = if known.contains_key(&id_key(p.id)) { "  ·  eşleşmiş" } else { "" };
                        ui.label(RichText::new(format!("{}{paired}", p.addr)).weak());
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = egui::Button::new(RichText::new("Bağlan").size(15.0)).min_size(egui::vec2(90.0, 30.0));
                        clicked = ui.add_enabled(!busy, btn).clicked();
                    });
                });
            });
            if clicked {
                self.connect(&ctx, p.name.clone(), p.addr.to_string(), p.port, Some(p.id));
            }
        }
    }

    fn settings_page(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Ayarlar").size(22.0).strong());
        ui.add_space(8.0);

        let mut cfg = self.cfg.lock().unwrap().clone();
        let mut changed = false;
        group(ui, "Genel", |ui| {
            changed |= ui
                .checkbox(&mut cfg.close_to_tray, "Kapatınca simge durumuna küçült")
                .on_hover_text("Pencere kapanır, uygulama saatin yanındaki simgede çalışmaya devam eder")
                .changed();
            if ui.checkbox(&mut self.autostart, "Windows açılınca başlat").changed() {
                if let Err(e) = desktop::set_autostart(self.autostart) {
                    self.set_status(format!("Otomatik başlatma: {e:#}"), Kind::Err);
                }
                self.autostart = desktop::autostart();
            }
            ui.add_enabled_ui(self.autostart, |ui| {
                ui.indent("start_hidden", |ui| {
                    changed |= ui.checkbox(&mut cfg.start_hidden, "Başlangıçta gizli aç (sadece simge)").changed();
                });
            });
        });

        group(ui, "Bağlantı", |ui| {
            ui.horizontal(|ui| {
                ui.label("Mod:");
                changed |= ui.radio_value(&mut cfg.video, true, "Ekran + kontrol").changed();
                changed |= ui.radio_value(&mut cfg.video, false, "Sadece fare/klavye").changed();
            });
            ui.horizontal(|ui| {
                ui.label("FPS:");
                changed |= ui.radio_value(&mut cfg.fps, 60, "60").changed();
                changed |= ui.radio_value(&mut cfg.fps, 120, "120").changed();
            });
            ui.label(RichText::new("Sonraki bağlantıda geçerli olur.").small().weak());
        });

        group(ui, "Bu bilgisayar kontrol edilirken", |ui| {
            changed |= ui.checkbox(&mut cfg.hw_encode, "GPU ile kodla (deneysel)").changed();
            ui.horizontal(|ui| {
                ui.label("Gelen mikrofon sesi:");
                let auto = "Otomatik (VB-Cable)";
                let shown = if cfg.mic_device.is_empty() { auto.to_string() } else { cfg.mic_device.clone() };
                egui::ComboBox::from_id_salt("mic_device").width(320.0).selected_text(shown).show_ui(ui, |ui| {
                    changed |= ui.selectable_value(&mut cfg.mic_device, String::new(), auto).changed();
                    for d in &self.devices {
                        changed |= ui.selectable_value(&mut cfg.mic_device, d.clone(), d).changed();
                    }
                });
            });
            ui.add_space(6.0);
            self.secure_setting(ui);
        });
        if changed {
            let mut c = self.cfg.lock().unwrap();
            c.close_to_tray = cfg.close_to_tray;
            c.start_hidden = cfg.start_hidden;
            c.video = cfg.video;
            c.fps = cfg.fps;
            c.hw_encode = cfg.hw_encode;
            c.mic_device = cfg.mic_device;
            c.save();
        }

        group(ui, "Güvenlik", |ui| {
            ui.horizontal(|ui| self.security_buttons(ui));
        });
    }

    /// Optional SYSTEM helper that shows the UAC prompt to the controlling PC.
    fn secure_setting(&mut self, ui: &mut egui::Ui) {
        if self.secure.0.elapsed() > Duration::from_secs(1) {
            self.secure = (Instant::now(), secure::installed());
        }
        let busy = self.secure_busy.load(Ordering::Relaxed);
        let (text, color, install) = match self.secure.1 {
            Installed::No => ("kapalı", Color32::GRAY, Some("Kur")),
            Installed::Running => ("açık", GREEN, None),
            Installed::Stopped => ("kurulu ama çalışmıyor", YELLOW, Some("Onar")),
            Installed::Outdated => ("güncelleme gerekli", YELLOW, Some("Güncelle")),
        };
        let mut request = None;
        ui.horizontal(|ui| {
            ui.label("Yönetici izni ekranını uzaktan onaylama:");
            ui.colored_label(color, text);
            ui.add_enabled_ui(!busy, |ui| {
                if let Some(label) = install {
                    if ui.button(label).clicked() {
                        request = Some(true);
                    }
                }
                if self.secure.1 != Installed::No && ui.button("Kaldır").clicked() {
                    request = Some(false);
                }
            });
            if busy {
                ui.spinner();
            }
        });
        ui.label(
            RichText::new(
                "Kurulunca eşleşmiş cihazlar bu PC'de yönetici izni verebilir ve yönetici pencerelerini kontrol edebilir. \
                 Bu PC'de çalışan başka programlar da bu yardımcıyı kötüye kullanabilir. Bağlantı şifresizdir: \
                 uzaktan yazılan parolalar ağda okunabilir. Sadece güvendiğin ağda kullan.",
            )
            .size(12.0)
            .weak(),
        );
        if let Some(on) = request {
            self.secure_busy.store(true, Ordering::Relaxed);
            let (status, busy, ctx) = (self.status.clone(), self.secure_busy.clone(), ui.ctx().clone());
            std::thread::spawn(move || {
                let done = if on { "Uzaktan yönetici izni desteği kuruldu" } else { "Uzaktan yönetici izni desteği kaldırıldı" };
                *status.lock().unwrap() = Some(match secure::request(on) {
                    Ok(()) => (done.into(), Kind::Ok),
                    Err(e) => (format!("Uzaktan yönetici izni desteği: {e:#}"), Kind::Err),
                });
                busy.store(false, Ordering::Relaxed);
                ctx.request_repaint();
            });
        }
    }

    fn manual_section(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let mut go = false;
        ui.horizontal(|ui| {
            ui.label("IP ile:");
            let r = ui.add(egui::TextEdit::singleline(&mut self.manual_ip).hint_text("192.168.1.x").desired_width(140.0));
            go = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            go |= ui.add_enabled(self.viewer.is_none(), egui::Button::new("Bağlan")).clicked();
        });
        let ip = self.manual_ip.trim().to_string();
        if go && !ip.is_empty() && self.viewer.is_none() {
            self.connect(&ctx, ip.clone(), ip, DEFAULT_PORT, None);
        }
    }

    fn status_section(&mut self, ui: &mut egui::Ui) {
        if let Some((text, kind)) = self.status.lock().unwrap().clone() {
            let color = match kind {
                Kind::Info => Color32::LIGHT_GRAY,
                Kind::Ok => GREEN,
                Kind::Err => RED,
            };
            ui.colored_label(color, text);
        }
        let target = self.viewer.as_ref().map(|v| v.target.clone());
        if let Some(target) = target {
            ui.horizontal(|ui| {
                ui.label(format!("{target} penceresi açık"));
                if ui.button("Kapat").clicked() {
                    if let Some(v) = &mut self.viewer {
                        let _ = v.child.kill();
                    }
                }
            });
        }
        match self.codec.lock().unwrap().clone() {
            Codec::Checking => {
                ui.label(RichText::new("Video bileşeni hazırlanıyor...").small().weak());
            }
            Codec::Failed(e) => {
                ui.colored_label(YELLOW, format!("Video bileşeni yüklenemedi (sadece fare/klavye çalışır): {e}"));
            }
            Codec::Ready => {}
        }
    }

    fn security_buttons(&mut self, ui: &mut egui::Ui) {
        if ui.button("Güvenlik duvarı izni ekle (yönetici)").clicked() {
            match add_firewall_rule() {
                Ok(()) => self.set_status("Güvenlik duvarı için yönetici onayı istendi", Kind::Info),
                Err(e) => self.set_status(format!("Güvenlik duvarı: {e}"), Kind::Err),
            }
        }
        if ui.button("Eşleşmeleri sıfırla").clicked() {
            let mut c = self.cfg.lock().unwrap();
            c.trusted.clear();
            c.known_hosts.clear();
            c.save();
            drop(c);
            self.set_status("Tüm eşleşmeler silindi", Kind::Info);
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(12.0);
        ui.label(RichText::new("LanRemote").size(24.0).strong());
        ui.label(RichText::new(format!("{}\n{}", self.name, self.ip)).weak());
        ui.add_space(16.0);
        for (page, label) in [(Page::Computers, "Bilgisayarlar"), (Page::Settings, "Ayarlar")] {
            let b = egui::Button::selectable(self.page == page, RichText::new(label).size(16.0))
                .min_size(egui::vec2(ui.available_width(), 36.0));
            if ui.add(b).clicked() && self.page != page {
                self.page = page;
                if page == Page::Settings {
                    self.devices = crate::audio::render_names();
                    self.autostart = desktop::autostart();
                }
            }
        }
    }
}

fn focus_window(ctx: &egui::Context) {
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
}

fn group(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    card(ui, Color32::from_gray(60), |ui| {
        ui.label(RichText::new(title).size(15.0).strong());
        ui.add_space(4.0);
        add(ui);
    });
    ui.add_space(4.0);
}

fn card(ui: &mut egui::Ui, accent: Color32, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(Color32::from_gray(32))
        .stroke(Stroke::new(1.0, accent))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
    ui.add_space(6.0);
}

/// Allows inbound traffic for this exe (all ports) via an elevated netsh.
fn add_firewall_rule() -> Result<()> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy().replace('\'', "''");
    let args = format!(
        "/c netsh advfirewall firewall delete rule name=LanRemote & netsh advfirewall firewall add rule name=LanRemote dir=in action=allow program=\"{exe}\" enable=yes profile=any"
    );
    let ps = format!("Start-Process cmd -Verb RunAs -WindowStyle Hidden -ArgumentList '{args}'");
    Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()?;
    Ok(())
}

impl eframe::App for Launcher {
    /// Also runs while the window is hidden.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_viewer();
        self.handle_commands(ctx);
        // eframe shows the window after its first frame, so hiding only works after that.
        if self.frames > 0 {
            self.sync_visibility(ctx);
        }
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.frames == 0 {
            ui.ctx().request_repaint();
        }
        self.frames = self.frames.saturating_add(1);
        egui::Panel::left("menu").exact_size(220.0).resizable(false).show(ui, |ui| self.sidebar(ui));
        egui::Panel::bottom("pano").show(ui, |ui| {
            ui.add_space(4.0);
            self.status_section(ui);
            self.pano_bar(ui);
        });
        egui::Frame::central_panel(ui.style()).inner_margin(20).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                self.host_section(ui);
                match self.page {
                    Page::Computers => {
                        self.peers_section(ui);
                        ui.add_space(10.0);
                        self.manual_section(ui);
                    }
                    Page::Settings => self.settings_page(ui),
                }
            });
        });
    }

    fn on_exit(&mut self) {
        desktop::remove_tray();
        if let Some(v) = &mut self.viewer {
            let _ = v.child.kill();
        }
    }
}
