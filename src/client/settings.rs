//! Settings popup of the viewer (gear button in the navbar).
use super::navbar::{self, NavResult, Stats};
use eframe::egui::{self, Color32, RichText};

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(title).size(14.0).strong());
    ui.add_space(2.0);
}

fn row(ui: &mut egui::Ui, name: &str, value: String, color: Color32) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(name).weak());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(value).monospace().color(color));
        });
    });
}

/// Popup content; changes are reported through `out`.
pub fn show(ui: &mut egui::Ui, stats: &Stats, out: &mut NavResult) {
    ui.set_width(340.0);
    ui.spacing_mut().slider_width = 190.0;
    let plain = Color32::LIGHT_GRAY;

    if stats.show_bitrate {
        section(ui, "Görüntü");
        let mut auto = stats.bitrate_sel == 0;
        if ui.checkbox(&mut auto, "Kaliteyi otomatik ayarla").changed() {
            let current = stats.bitrate_mbps.unwrap_or(20.0).round() as u32;
            out.set_bitrate = Some(if auto { 0 } else { (current.div_ceil(5) * 5).clamp(5, 100) });
        }
        if stats.bitrate_sel != 0 {
            let mut v = stats.bitrate_sel;
            ui.horizontal(|ui| {
                ui.label("Bitrate");
                if ui.add(egui::Slider::new(&mut v, 5..=100).step_by(5.0).suffix(" Mbit/s")).changed() {
                    out.set_bitrate = Some(v);
                }
            });
        }
        if let Some([w, h]) = stats.resolution {
            row(ui, "Çözünürlük", format!("{w}x{h}"), plain);
        }
        if let Some(b) = stats.bitrate_mbps {
            row(ui, "Şu anki bitrate", format!("{b:.0} Mbit/s"), plain);
        }
        if let Some(l) = stats.loss_pct {
            row(ui, "Ağ kaybı", format!("%{l:.1}"), navbar::loss_level(l).color());
        }
        if !stats.details.is_empty() {
            egui::CollapsingHeader::new("Ayrıntılı istatistikler").show(ui, |ui| {
                for line in &stats.details {
                    ui.label(RichText::new(line).size(12.0).weak());
                }
            });
        }
        ui.separator();
    }

    if let Some(a) = &stats.audio {
        section(ui, "Ses");
        ui.horizontal(|ui| {
            ui.label("Ses seviyesi");
            let mut v = a.volume;
            if ui.add(egui::Slider::new(&mut v, 0..=100).suffix("%")).changed() {
                out.set_volume = Some(v);
            }
        });
        let mut muted = a.muted;
        out.toggle_mute |= ui.checkbox(&mut muted, "Sesi kapat").changed();
        let mut mic = a.mic_on;
        out.toggle_mic |= ui.checkbox(&mut mic, "Mikrofonumu host'a gönder").changed();
        if !a.mic_msg.is_empty() {
            ui.label(RichText::new(&a.mic_msg).small().color(navbar::YELLOW));
        }
        ui.separator();
    }

    section(ui, "Kontrol");
    let mut chars = stats.char_mode;
    out.toggle_char |= ui
        .checkbox(&mut chars, "Karakter modu")
        .on_hover_text("Yazdığın karakter host'ta aynen çıkar (klavye düzeninden bağımsız)")
        .changed();
    let mut pinned = stats.pinned;
    out.toggle_pin |= ui.checkbox(&mut pinned, "Navbar'ı sabitle").changed();
    out.reset_pos |= ui.button("Navbar konumunu sıfırla").clicked();
    ui.add_space(4.0);
    for (keys, what) in [
        ("Ctrl+Alt+Shift", "Kontrolü al / bırak"),
        ("Ctrl+Alt+F9", "Karakter modu"),
        ("Shift+sürükle", "Navbar'ı taşı"),
        ("Alt+sürükle", "Pencereyi taşı"),
    ] {
        row(ui, what, keys.into(), plain);
    }
}
