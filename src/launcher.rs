//! Main menu window: lists LanRemote PCs on the LAN, connects with one click,
//! and hosts this PC (approval prompts, active session).
use crate::config::{AppConfig, device_name, id_key};
use crate::discovery::{self, Discovery};
use crate::host::{self, HostState};
use crate::proto::DEFAULT_PORT;
use anyhow::Result;
use eframe::egui::{self, Color32, RichText, Stroke};
use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

struct Launcher {
    cfg: Arc<Mutex<AppConfig>>,
    name: String,
    ip: String,
    host: Arc<HostState>,
    disc: Result<Arc<Discovery>, String>,
    codec: Arc<Mutex<Codec>>,
    viewer: Option<Viewer>,
    status: Arc<Mutex<Option<(String, Kind)>>>,
    manual_ip: String,
    attention_for_pending: bool,
    attention_for_cable: bool,
    /// Menu window hidden while a viewer window is open (the host service keeps running).
    hide: Arc<AtomicBool>,
    is_hidden: bool,
}

pub fn run() -> Result<()> {
    let cfg = Arc::new(Mutex::new(AppConfig::load()));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LanRemote")
            .with_inner_size([440.0, 560.0])
            .with_min_inner_size([360.0, 420.0]),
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

            Ok(Box::new(Launcher {
                cfg,
                ip: discovery::local_ip().map(|i| i.to_string()).unwrap_or_else(|| "?".into()),
                name,
                host,
                disc,
                codec,
                viewer: None,
                status: Arc::new(Mutex::new(None)),
                manual_ip: String::new(),
                attention_for_pending: false,
                attention_for_cable: false,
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
            .args(["--fps", &cfg.fps.to_string()]);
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
                    _ => None,
                };
                if let Some(u) = update {
                    *status.lock().unwrap() = Some(u);
                    ctx.request_repaint();
                }
            }
            hide.store(false, Ordering::Relaxed);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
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
        let btn = egui::Button::new(RichText::new("📋  Panoyu aç").size(16.0).strong())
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

    /// Hides the menu window while the viewer is open; shows it again afterwards or when
    /// this PC needs an approval decision.
    fn sync_visibility(&mut self, ctx: &egui::Context) {
        let pending = self.host.pending.lock().unwrap().is_some();
        let want_hidden = self.hide.load(Ordering::Relaxed) && self.viewer.is_some() && !pending;
        if want_hidden != self.is_hidden {
            self.is_hidden = want_hidden;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(!want_hidden));
            if !want_hidden {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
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
        let ctx = ui.ctx().clone();
        if let Some(err) = self.host.error.lock().unwrap().clone() {
            ui.colored_label(RED, err);
        }

        let pending = self.host.pending.lock().unwrap().as_ref().map(|p| (p.name.clone(), p.ip));
        match pending {
            Some((name, ip)) => {
                if !self.attention_for_pending {
                    self.attention_for_pending = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                        egui::UserAttentionType::Critical,
                    ));
                }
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
            None => self.attention_for_pending = false,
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
                if !self.attention_for_cable {
                    self.attention_for_cable = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                        egui::UserAttentionType::Critical,
                    ));
                }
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
                self.attention_for_cable = false;
                card(ui, YELLOW, |ui| {
                    ui.label("Sanal mikrofon (VB-Cable) kuruluyor... Yönetici izni penceresini onaylayın.");
                });
            }
            CableUi::None => self.attention_for_cable = false,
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
        ui.label(RichText::new("Ağdaki bilgisayarlar").size(15.0).strong());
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

    fn settings_section(&mut self, ui: &mut egui::Ui) {
        let mut cfg = self.cfg.lock().unwrap();
        let before = (cfg.video, cfg.fps, cfg.hw_encode);
        ui.horizontal(|ui| {
            ui.label("Mod:");
            ui.radio_value(&mut cfg.video, true, "Ekran + kontrol");
            ui.radio_value(&mut cfg.video, false, "Sadece fare/klavye");
        });
        ui.horizontal(|ui| {
            ui.label("FPS:");
            ui.radio_value(&mut cfg.fps, 60, "60");
            ui.radio_value(&mut cfg.fps, 120, "120");
        });
        ui.checkbox(&mut cfg.hw_encode, "GPU kodlama (deneysel, host)");
        if before != (cfg.video, cfg.fps, cfg.hw_encode) {
            cfg.save();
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

    fn advanced_section(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("Gelişmiş").show(ui, |ui| {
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
        });
    }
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
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_viewer();
        self.sync_visibility(ui.ctx());
        egui::Panel::bottom("pano").show(ui, |ui| self.pano_bar(ui));
        egui::Frame::central_panel(ui.style()).show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("LanRemote").size(22.0).strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(format!("Bu PC: {}  ·  {}", self.name, self.ip)).weak());
                    });
                });
                ui.add_space(8.0);
                self.host_section(ui);
                self.peers_section(ui);
                ui.add_space(6.0);
                ui.separator();
                self.settings_section(ui);
                self.manual_section(ui);
                ui.separator();
                self.status_section(ui);
                ui.add_space(6.0);
                self.advanced_section(ui);
            });
        });
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }

    fn on_exit(&mut self) {
        if let Some(v) = &mut self.viewer {
            let _ = v.child.kill();
        }
    }
}
