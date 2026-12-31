//! Startup self-update: compares the commit baked into this build with the rolling `latest`
//! GitHub release and, if they differ, downloads the new exe (with a progress bar) and restarts.
//! HTTPS goes through the `curl.exe` that ships with Windows 10/11 (no TLS library needed).
use anyhow::{Context, Result, bail};
use eframe::egui;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const REPO: &str = "kubilayguler/lanremote";
const ASSET: &str = "lanremote.exe";
/// Set on the restarted process so a bad release can never cause an update loop.
pub const SKIP_ENV: &str = "LANREMOTE_SKIP_UPDATE";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Commit this exe was built from (CI only; local builds never self-update).
const CURRENT: Option<&str> = option_env!("LANREMOTE_COMMIT");

struct Release {
    url: String,
    size: u64,
}

/// Optional GitHub token (`LANREMOTE_UPDATE_TOKEN` or `%LOCALAPPDATA%\\LanRemote\\update_token.txt`),
/// only needed if the repo is private. Never baked into the exe.
fn token() -> Option<String> {
    let t = std::env::var("LANREMOTE_UPDATE_TOKEN").ok().or_else(|| {
        let dir = std::env::var_os("LOCALAPPDATA")?;
        std::fs::read_to_string(PathBuf::from(dir).join("LanRemote").join("update_token.txt")).ok()
    })?;
    let t = t.trim().to_string();
    (!t.is_empty()).then_some(t)
}

fn curl_auth(token: Option<&str>) -> Command {
    let mut c = curl();
    if let Some(t) = token {
        c.args(["-H", &format!("Authorization: Bearer {t}")]);
    }
    c
}

fn curl() -> Command {
    let mut c = Command::new("curl.exe");
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

/// Asks GitHub for the `latest` release; `Some` when it is a different build than this one.
fn check(current: &str, token: Option<&str>) -> Result<Option<Release>> {
    let out = curl_auth(token)
        .args(["-sSL", "--fail", "--connect-timeout", "3", "--max-time", "8"])
        .args(["-H", "User-Agent: lanremote", "-H", "Accept: application/vnd.github+json"])
        .arg(format!("https://api.github.com/repos/{REPO}/releases/tags/latest"))
        .output()
        .context("curl.exe")?;
    if !out.status.success() {
        bail!("release query failed");
    }
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    let body = json["body"].as_str().unwrap_or("");
    let commit = body
        .split_whitespace()
        .skip_while(|w| *w != "commit:")
        .nth(1)
        .context("release has no commit marker")?
        .to_string();
    if commit == current {
        return Ok(None);
    }
    let asset = json["assets"]
        .as_array()
        .and_then(|a| a.iter().find(|a| a["name"] == ASSET))
        .context("release has no exe")?;
    Ok(Some(Release {
        url: asset["url"].as_str().context("asset url")?.to_string(),
        size: asset["size"].as_u64().unwrap_or(0),
    }))
}

fn exe_paths() -> Result<(PathBuf, PathBuf, PathBuf)> {
    let exe = std::env::current_exe()?;
    let name = exe.file_name().context("exe name")?.to_string_lossy().into_owned();
    Ok((exe.with_file_name(format!("{name}.new")), exe.with_file_name(format!("{name}.old")), exe))
}

/// Downloads the release exe next to the running one, then swaps it in.
/// A running exe cannot be overwritten on Windows, but it can be renamed.
fn install(rel: &Release, token: Option<&str>, progress: &AtomicU64) -> Result<()> {
    let (new, old, exe) = exe_paths()?;
    let _ = std::fs::remove_file(&new);
    let mut child = curl_auth(token)
        .args(["-sSL", "--fail", "--connect-timeout", "5", "-H", "Accept: application/octet-stream", "-o"])
        .arg(&new)
        .arg(&rel.url)
        .spawn()
        .context("curl.exe")?;
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        let done = std::fs::metadata(&new).map(|m| m.len()).unwrap_or(0);
        progress.store(done, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(80));
    };
    let got = std::fs::metadata(&new).map(|m| m.len()).unwrap_or(0);
    progress.store(got, Ordering::Relaxed);
    if !status.success() || got == 0 || (rel.size != 0 && got != rel.size) {
        let _ = std::fs::remove_file(&new);
        bail!("indirme başarısız ({got}/{} bayt)", rel.size);
    }
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).context("eski exe taşınamadı")?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(e).context("yeni exe yerleştirilemedi");
    }
    Ok(())
}

/// Restarts this exe (marked so it does not check for updates again) and ends this process.
fn restart() -> ! {
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe).args(std::env::args_os().skip(1)).env(SKIP_ENV, "1").spawn();
    }
    std::process::exit(0);
}

struct UpdateWindow {
    total: u64,
    progress: Arc<AtomicU64>,
    error: Arc<Mutex<Option<String>>>,
    finished: Arc<AtomicBool>,
}

impl eframe::App for UpdateWindow {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let done = self.progress.load(Ordering::Relaxed);
        let frac = if self.total > 0 { (done as f32 / self.total as f32).min(1.0) } else { 0.0 };
        let err = self.error.lock().unwrap().clone();
        egui::Frame::central_panel(ui.style()).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(8.0);
                ui.label(egui::RichText::new("Güncelleniyor").size(18.0).strong());
                ui.add_space(10.0);
                ui.add(egui::ProgressBar::new(frac).show_percentage());
                ui.add_space(6.0);
                let text = match &err {
                    Some(e) => format!("Güncelleme yapılamadı: {e}"),
                    None => format!("{:.1} / {:.1} MB", done as f64 / 1e6, self.total as f64 / 1e6),
                };
                ui.label(egui::RichText::new(text).weak());
            });
        });
        if self.finished.load(Ordering::Relaxed) {
            restart();
        }
        ui.ctx().request_repaint_after(Duration::from_millis(50));
    }
}

/// Call first thing at startup. Returns normally when no update is needed (or it failed to
/// check); otherwise installs the update, restarts and never returns.
pub fn run_if_needed() {
    if let Ok((_, old, _)) = exe_paths() {
        let _ = std::fs::remove_file(old); // leftover from the previous update
    }
    let Some(current) = CURRENT else { return };
    if std::env::var_os(SKIP_ENV).is_some() {
        return;
    }
    let token = token();
    let Ok(Some(rel)) = check(current, token.as_deref()) else { return };

    let progress = Arc::new(AtomicU64::new(0));
    let error = Arc::new(Mutex::new(None));
    let finished = Arc::new(AtomicBool::new(false));
    let total = rel.size;
    {
        let (progress, error, finished) = (progress.clone(), error.clone(), finished.clone());
        std::thread::spawn(move || {
            match install(&rel, token.as_deref(), &progress) {
                Ok(()) => progress.store(total, Ordering::Relaxed),
                Err(e) => {
                    *error.lock().unwrap() = Some(format!("{e:#}"));
                    std::thread::sleep(Duration::from_secs(3)); // let the user read it
                }
            }
            finished.store(true, Ordering::Relaxed);
        });
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("LanRemote güncelleme")
            .with_inner_size([380.0, 130.0])
            .with_resizable(false)
            .with_maximize_button(false),
        ..Default::default()
    };
    let app = UpdateWindow { total, progress, error, finished };
    let _ = eframe::run_native("LanRemote güncelleme", options, Box::new(move |cc| {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        Ok(Box::new(app))
    }));
    // Window closed early: continue with whatever exe is in place (winit cannot open a second
    // event loop in this process).
    restart();
}
