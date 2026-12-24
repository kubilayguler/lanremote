//! Minimal top-center navbar: live stats + minimize / maximize / fullscreen / close.
use eframe::egui::{self, Align2, Color32, Id, Order, Pos2, Rect, Sense, Stroke, vec2};

pub const GREEN: Color32 = Color32::from_rgb(80, 200, 120);
pub const YELLOW: Color32 = Color32::from_rgb(240, 200, 60);
pub const RED: Color32 = Color32::from_rgb(235, 80, 70);
const GRAY: Color32 = Color32::from_rgb(160, 160, 160);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Good,
    Warn,
    Bad,
}

impl Level {
    pub fn color(self) -> Color32 {
        match self {
            Level::Good => GREEN,
            Level::Warn => YELLOW,
            Level::Bad => RED,
        }
    }
}

pub fn fps_level(fps: f32) -> Level {
    if fps >= 55.0 {
        Level::Good
    } else if fps >= 30.0 {
        Level::Warn
    } else {
        Level::Bad
    }
}

pub fn rtt_level(ms: f32) -> Level {
    if ms < 10.0 {
        Level::Good
    } else if ms <= 30.0 {
        Level::Warn
    } else {
        Level::Bad
    }
}

/// Capture-to-decode latency (includes ~10 ms encode).
pub fn latency_level(ms: f32) -> Level {
    if ms < 35.0 {
        Level::Good
    } else if ms <= 70.0 {
        Level::Warn
    } else {
        Level::Bad
    }
}

pub fn loss_level(pct: f32) -> Level {
    if pct < 0.5 {
        Level::Good
    } else if pct <= 2.0 {
        Level::Warn
    } else {
        Level::Bad
    }
}

/// Audio controls shown in video mode.
pub struct AudioView {
    pub volume: u32,
    pub muted: bool,
    pub mic_on: bool,
    pub mic_msg: String,
}

pub struct Stats {
    pub audio: Option<AudioView>,
    pub fps: Option<f32>,
    pub rtt_ms: Option<f32>,
    pub latency_ms: Option<f32>,
    pub loss_pct: Option<f32>,
    /// Shown as a tooltip over the numbers.
    pub details: Vec<String>,
    pub connected: bool,
    pub capture: bool,
    pub resolution: Option<[usize; 2]>,
    /// Bitrate the host currently encodes at (Mbit/s).
    pub bitrate_mbps: Option<f32>,
    /// 0 = automatic, else the fixed choice in Mbit/s. Menu only shown in video mode.
    pub bitrate_sel: u32,
    pub show_bitrate: bool,
    pub pinned: bool,
    pub char_mode: bool,
}

#[derive(Default)]
pub struct NavResult {
    pub rect: Option<Rect>,
    /// Pointer is over a button (so a press is not a window drag).
    pub over_button: bool,
    /// A dropdown is open (keep the navbar visible, do not forward clicks).
    pub popup_open: bool,
    pub toggle_pin: bool,
    pub toggle_char: bool,
    pub toggle_mute: bool,
    pub toggle_mic: bool,
    pub set_volume: Option<u32>,
    pub set_bitrate: Option<u32>,
    /// Double click on the background: back to the default position.
    pub reset_pos: bool,
}

#[derive(Clone, Copy)]
enum Icon {
    Minimize,
    Maximize { restore: bool },
    Fullscreen { exit: bool },
    Close,
    Pin { on: bool },
    Speaker { muted: bool },
    Mic { on: bool },
}

fn icon_button(ui: &mut egui::Ui, icon: Icon, enabled: bool, alpha: f32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(24.0, 20.0), if enabled { Sense::click() } else { Sense::hover() });
    let p = ui.painter();
    if resp.hovered() && enabled {
        let bg = if matches!(icon, Icon::Close) { RED } else { Color32::from_white_alpha(40) };
        p.rect_filled(rect, 4.0, bg.gamma_multiply(alpha));
    }
    let c = rect.center();
    let s = Stroke::new(1.3, Color32::WHITE.gamma_multiply(alpha));
    match icon {
        Icon::Minimize => {
            p.line_segment([c + vec2(-5.0, 3.0), c + vec2(5.0, 3.0)], s);
        }
        Icon::Maximize { restore: false } => {
            p.rect_stroke(Rect::from_center_size(c, vec2(10.0, 9.0)), 1.0, s, egui::StrokeKind::Inside);
        }
        Icon::Maximize { restore: true } => {
            p.rect_stroke(Rect::from_center_size(c + vec2(-1.5, 1.5), vec2(8.0, 7.0)), 1.0, s, egui::StrokeKind::Inside);
            p.line_segment([c + vec2(-2.5, -4.5), c + vec2(5.5, -4.5)], s);
            p.line_segment([c + vec2(5.5, -4.5), c + vec2(5.5, 2.5)], s);
        }
        Icon::Fullscreen { exit } => {
            // Four corner brackets: pointing outwards to enter, inwards to exit.
            let (dist, arm) = if exit { (1.5, 3.5) } else { (5.5, -3.5) };
            for (sx, sy) in [(-1.0f32, -1.0f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner: Pos2 = c + vec2(sx * dist, sy * dist);
                p.line_segment([corner, corner + vec2(sx * arm, 0.0)], s);
                p.line_segment([corner, corner + vec2(0.0, sy * arm)], s);
            }
        }
        Icon::Pin { on } => {
            let col = if on { GREEN.gamma_multiply(alpha) } else { s.color };
            let s = Stroke::new(1.3, col);
            p.circle(c + vec2(0.0, -2.5), 3.0, if on { col } else { Color32::TRANSPARENT }, s);
            p.line_segment([c + vec2(0.0, 0.5), c + vec2(0.0, 6.0)], s);
        }
        Icon::Speaker { muted } => {
            let pts = vec![c + vec2(-6.0, -2.0), c + vec2(-3.0, -2.0), c + vec2(0.5, -5.0), c + vec2(0.5, 5.0), c + vec2(-3.0, 2.0), c + vec2(-6.0, 2.0)];
            p.add(egui::Shape::convex_polygon(pts, Color32::TRANSPARENT, s));
            if muted {
                let r = Stroke::new(1.5, RED.gamma_multiply(alpha));
                p.line_segment([c + vec2(3.0, -3.0), c + vec2(8.0, 3.0)], r);
                p.line_segment([c + vec2(8.0, -3.0), c + vec2(3.0, 3.0)], r);
            } else {
                p.line_segment([c + vec2(3.0, -2.5), c + vec2(4.5, 0.0)], s);
                p.line_segment([c + vec2(4.5, 0.0), c + vec2(3.0, 2.5)], s);
                p.line_segment([c + vec2(5.5, -4.5), c + vec2(7.5, 0.0)], s);
                p.line_segment([c + vec2(7.5, 0.0), c + vec2(5.5, 4.5)], s);
            }
        }
        Icon::Mic { on } => {
            let col = if on { GREEN.gamma_multiply(alpha) } else { GRAY.gamma_multiply(alpha) };
            let m = Stroke::new(1.3, col);
            p.rect_stroke(Rect::from_center_size(c + vec2(0.0, -2.5), vec2(5.0, 8.0)), 2.5, m, egui::StrokeKind::Inside);
            for (a, b) in [((-4.0, -1.0), (-4.0, 1.0)), ((-4.0, 1.0), (0.0, 5.0)), ((0.0, 5.0), (4.0, 1.0)), ((4.0, 1.0), (4.0, -1.0)), ((0.0, 5.0), (0.0, 7.5))] {
                p.line_segment([c + vec2(a.0, a.1), c + vec2(b.0, b.1)], m);
            }
            if !on {
                p.line_segment([c + vec2(-6.0, 7.0), c + vec2(6.0, -8.0)], Stroke::new(1.5, RED.gamma_multiply(alpha)));
            }
        }
        Icon::Close => {
            p.line_segment([c + vec2(-4.5, -4.5), c + vec2(4.5, 4.5)], s);
            p.line_segment([c + vec2(4.5, -4.5), c + vec2(-4.5, 4.5)], s);
        }
    }
    resp
}

/// Fixed-width stat cell: width comes from `template` (the widest expected text), so the
/// navbar never changes size when the numbers change. Text is right-aligned in the cell.
fn stat(ui: &mut egui::Ui, text: String, color: Color32, alpha: f32, template: &str) {
    let font = egui::FontId::monospace(12.0);
    let width = ui.painter().layout_no_wrap(template.to_string(), font.clone(), Color32::WHITE).size().x;
    let (rect, _) = ui.allocate_exact_size(vec2(width.ceil(), 16.0), Sense::hover());
    ui.painter().text(rect.right_center(), Align2::RIGHT_CENTER, text, font, color.gamma_multiply(alpha));
}

/// Draws the navbar. `alpha` 0..1 fades it; `interactive` false disables buttons (while input is grabbed).
pub fn show(ctx: &egui::Context, stats: &Stats, alpha: f32, interactive: bool, offset: egui::Vec2) -> NavResult {
    let mut out = NavResult::default();
    if alpha <= 0.01 {
        return out;
    }
    let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));

    let area = egui::Area::new(Id::new("navbar"))
        .anchor(Align2::CENTER_TOP, vec2(0.0, 6.0) + offset)
        .order(Order::Foreground)
        .interactable(true)
        .sense(Sense::click())
        .show(ctx, |ui| {
            egui::Frame::new()
                .fill(Color32::from_rgba_unmultiplied(18, 18, 22, (215.0 * alpha) as u8))
                .stroke(Stroke::new(1.0, Color32::from_white_alpha((30.0 * alpha) as u8)))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(10, 3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;

                        // Overall status dot = worst metric.
                        let mut worst = Level::Good;
                        if !stats.connected {
                            worst = Level::Bad;
                        }
                        for l in [
                            stats.fps.map(fps_level),
                            stats.latency_ms.map(latency_level).or(stats.rtt_ms.map(rtt_level)),
                            stats.loss_pct.map(loss_level),
                        ]
                        .into_iter()
                        .flatten()
                        {
                            worst = worst.max(l);
                        }
                        let (dot, _) = ui.allocate_exact_size(vec2(8.0, 16.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 4.0, worst.color().gamma_multiply(alpha));

                        if !stats.connected {
                            stat(ui, "disconnected".into(), RED, alpha, "disconnected");
                        } else {
                            let group = ui.scope(|ui| {
                            match stats.fps {
                                Some(f) => stat(ui, format!("{f:.0} fps"), fps_level(f).color(), alpha, "000 fps"),
                                None => stat(ui, "input".into(), GRAY, alpha, "input"),
                            }
                            match (stats.latency_ms, stats.rtt_ms) {
                                (Some(l), _) => stat(ui, format!("{l:.0} ms"), latency_level(l).color(), alpha, "000.0 ms"),
                                (None, Some(r)) => stat(ui, format!("{r:.1} ms"), rtt_level(r).color(), alpha, "000.0 ms"),
                                _ => stat(ui, "-- ms".into(), GRAY, alpha, "000.0 ms"),
                            }
                            // Video-mode slots stay reserved (placeholder) until their value arrives.
                            if stats.fps.is_some() {
                                match stats.loss_pct {
                                    Some(l) => stat(ui, format!("{l:.1}% loss"), loss_level(l).color(), alpha, "00.0% loss"),
                                    None => stat(ui, "--% loss".into(), GRAY, alpha, "00.0% loss"),
                                }
                                match stats.resolution {
                                    Some([w, h]) => stat(ui, format!("{w}x{h}"), GRAY, alpha, "0000x0000"),
                                    None => stat(ui, "--".into(), GRAY, alpha, "0000x0000"),
                                }
                            }
                            });
                            if !stats.details.is_empty() {
                                group.response.on_hover_ui(|ui| {
                                    for line in &stats.details {
                                        ui.label(egui::RichText::new(line).monospace().size(12.0));
                                    }
                                });
                            }
                            if stats.show_bitrate {
                                let a = if stats.bitrate_sel == 0 { "A " } else { "" };
                                match stats.bitrate_mbps {
                                    Some(b) => stat(ui, format!("{a}{b:.0} Mb"), GRAY, alpha, "A 000 Mb"),
                                    None => stat(ui, "-- Mb".into(), GRAY, alpha, "A 000 Mb"),
                                }
                            }
                            stat(
                                ui,
                                if stats.capture { "● ctrl" } else { "○ local" }.into(),
                                if stats.capture { GREEN } else { GRAY },
                                alpha,
                                "○ local",
                            );
                        }

                        if stats.connected && stats.show_bitrate {
                            let text = if stats.bitrate_sel == 0 { "Auto".to_string() } else { format!("{} Mb", stats.bitrate_sel) };
                            ui.add_enabled_ui(interactive, |ui| {
                                let r = egui::ComboBox::from_id_salt("bitrate_sel")
                                    .selected_text(egui::RichText::new(text).monospace().size(12.0))
                                    .width(64.0)
                                    .show_ui(ui, |ui| {
                                        let mut sel = stats.bitrate_sel;
                                        ui.selectable_value(&mut sel, 0, "Auto");
                                        for m in (5..=100).step_by(5) {
                                            ui.selectable_value(&mut sel, m, format!("{m} Mbit/s"));
                                        }
                                        sel
                                    });
                                out.over_button |= r.response.hovered();
                                if let Some(sel) = r.inner {
                                    if sel != stats.bitrate_sel {
                                        out.set_bitrate = Some(sel);
                                    }
                                }
                            });
                        }
                        if let (true, Some(a)) = (stats.connected, &stats.audio) {
                            let r = icon_button(ui, Icon::Speaker { muted: a.muted }, interactive, alpha).on_hover_text(
                                format!("Ses: %{}{}  (tıkla: sustur, sağ tık: ses seviyesi, tekerlek: ayarla)", a.volume, if a.muted { " - kapalı" } else { "" }),
                            );
                            out.over_button |= r.hovered();
                            out.toggle_mute |= r.clicked();
                            if r.hovered() {
                                let dy: f32 = ctx.input(|i| {
                                    i.raw.events.iter().map(|e| if let egui::Event::MouseWheel { delta, .. } = e { delta.y } else { 0.0 }).sum()
                                });
                                if dy != 0.0 {
                                    out.set_volume = Some((a.volume as i32 + if dy > 0.0 { 5 } else { -5 }).clamp(0, 100) as u32);
                                }
                            }
                            egui::Popup::context_menu(&r).show(|ui| {
                                let mut v = a.volume;
                                if ui.add(egui::Slider::new(&mut v, 0..=100).suffix("%")).changed() {
                                    out.set_volume = Some(v);
                                }
                            });
                            let tip = if a.mic_msg.is_empty() {
                                format!("Mikrofon {} (host'taki sanal kabloya gider)", if a.mic_on { "açık" } else { "kapalı" })
                            } else {
                                a.mic_msg.clone()
                            };
                            let r = icon_button(ui, Icon::Mic { on: a.mic_on }, interactive, alpha).on_hover_text(tip);
                            out.over_button |= r.hovered();
                            out.toggle_mic |= r.clicked();
                        }
                        if stats.connected {
                            let label = egui::RichText::new("Aa").monospace().size(12.0).color(
                                if stats.char_mode { GREEN } else { GRAY }.gamma_multiply(alpha),
                            );
                            let r = ui
                                .add_enabled(interactive, egui::Button::new(label).frame(false))
                                .on_hover_text(
                                    "Karakter modu: yazdığın karakter host'ta aynen çıkar (klavye düzeninden bağımsız). Kısayol: Ctrl+Alt+F9",
                                );
                            out.over_button |= r.hovered();
                            out.toggle_char |= r.clicked();
                        }

                        ui.add_space(4.0);
                        let r = icon_button(ui, Icon::Pin { on: stats.pinned }, interactive, alpha)
                            .on_hover_text(if stats.pinned { "Navbar sabit (tıkla: otomatik gizle)" } else { "Navbar'ı sabitle" });
                        out.over_button |= r.hovered();
                        out.toggle_pin |= r.clicked();
                        let buttons = [
                            (Icon::Minimize, egui::ViewportCommand::Minimized(true)),
                            (Icon::Maximize { restore: maximized }, egui::ViewportCommand::Maximized(!maximized)),
                            (Icon::Fullscreen { exit: fullscreen }, egui::ViewportCommand::Fullscreen(!fullscreen)),
                            (Icon::Close, egui::ViewportCommand::Close),
                        ];
                        for (icon, cmd) in buttons {
                            let r = icon_button(ui, icon, interactive, alpha);
                            out.over_button |= r.hovered();
                            if r.clicked() {
                                ctx.send_viewport_cmd(cmd);
                            }
                        }
                    });
                });
        });
    if interactive {
        out.reset_pos = area.response.double_clicked();
    }
    out.popup_open = egui::Popup::is_any_open(ctx);
    out.rect = Some(area.response.rect);
    out
}
