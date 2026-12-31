//! Persistent settings and pairing tokens in %APPDATA%\LanRemote\config.json.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct AppConfig {
    pub device_id: u64,
    /// Devices allowed to control this PC: client device id (hex) -> token.
    pub trusted: BTreeMap<String, String>,
    /// Hosts this PC was approved by: host device id (hex) -> token.
    pub known_hosts: BTreeMap<String, String>,
    pub video: bool,
    pub fps: u32,
    /// Experimental GPU (Media Foundation) H.264 encoding on the host.
    pub hw_encode: bool,
    /// Host: name fragment of the virtual cable the client microphone is played into
    /// (empty = VB-Cable).
    pub mic_device: String,
    /// Access key of this PC's LAN Pano (shared board).
    pub pano_token: String,
    /// Closing the main window keeps the app in the notification area.
    pub close_to_tray: bool,
    /// Started by Windows: open without a window.
    pub start_hidden: bool,
    /// Viewer choices remembered between sessions (bitrate 0 = automatic).
    pub view_bitrate: u32,
    pub view_volume: u32,
    pub view_pinned: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            device_id: random_u64(),
            trusted: BTreeMap::new(),
            known_hosts: BTreeMap::new(),
            video: true,
            fps: 60,
            hw_encode: false,
            mic_device: String::new(),
            pano_token: String::new(),
            close_to_tray: true,
            start_hidden: true,
            view_bitrate: 0,
            view_volume: 100,
            view_pinned: false,
        }
    }
}

pub fn app_dir(env: &str) -> PathBuf {
    // LANREMOTE_HOME: separate settings dir (e.g. a second instance for testing).
    if let Some(home) = std::env::var_os("LANREMOTE_HOME") {
        return PathBuf::from(home);
    }
    let base = std::env::var_os(env).map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("LanRemote")
}

fn path() -> PathBuf {
    app_dir("APPDATA").join("config.json")
}

impl AppConfig {
    pub fn load() -> Self {
        let cfg = std::fs::read(path())
            .ok()
            .and_then(|b| serde_json::from_slice::<AppConfig>(&b).ok())
            .unwrap_or_default();
        cfg.save();
        cfg
    }

    pub fn save(&self) {
        let p = path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_vec_pretty(self) {
            let tmp = p.with_extension("tmp");
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(tmp, p);
            }
        }
    }
}

pub fn id_key(id: u64) -> String {
    format!("{id:016x}")
}

pub fn random_u64() -> u64 {
    // RandomState is seeded from the OS RNG; SipHash output is unpredictable without its keys.
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    h.finish()
}

pub fn random_token() -> String {
    format!("{:016x}{:016x}", random_u64(), random_u64())
}

pub fn device_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into())
}
