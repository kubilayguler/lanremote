//! LAN Pano: shared text / image / file board between the two PCs (and phones via QR).
//!
//! A small HTTP server (port 8765, or the next free one) serves the embedded web page,
//! a live feed over Server-Sent Events, uploads and downloads. Requests from this PC are
//! always allowed; others need the pano token. During a remote session the token is
//! handed to the other PC over the already authenticated control channel, so
//! "Panoyu aç" opens the same board on both PCs.
mod clipboard;

use crate::config::{AppConfig, random_token};
use anyhow::{Context, Result, bail};
use crossbeam_channel::Sender;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const PAGE: &str = include_str!("index.html");
const DEFAULT_PORT: u16 = 8765;
const MAX_ITEMS: usize = 200;
const MAX_TEXT: u64 = 10 << 20;

pub struct Pano {
    pub port: u16,
    pub token: String,
    name: String,
    dir: PathBuf,
    feed: Mutex<Feed>,
}

#[derive(Default)]
struct Feed {
    items: Vec<Value>,
    next_id: u64,
    subs: Vec<Sender<String>>,
}

static PANO: Mutex<Option<Arc<Pano>>> = Mutex::new(None);

/// Starts the pano server on first use and returns it.
pub fn ensure(cfg: &Arc<Mutex<AppConfig>>) -> Result<Arc<Pano>> {
    let mut slot = PANO.lock().unwrap();
    if let Some(p) = slot.as_ref() {
        return Ok(p.clone());
    }
    let token = {
        let mut c = cfg.lock().unwrap();
        if c.pano_token.is_empty() {
            c.pano_token = random_token();
            c.save();
        }
        c.pano_token.clone()
    };
    let first = std::env::var("LANREMOTE_PANO_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
    // The next ports are a fallback for a busy port (e.g. the old Python LAN Pano still running).
    let listener = (first..first.saturating_add(10))
        .find_map(|p| TcpListener::bind(("0.0.0.0", p)).ok())
        .with_context(|| format!("pano portu açılamadı ({first}+)"))?;
    let port = listener.local_addr()?.port();
    let dir = upload_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("{}", dir.display()))?;

    let pano = Arc::new(Pano { port, token, name: crate::config::device_name(), dir, feed: Mutex::default() });
    pano.preload_files();
    let p = pano.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let p = p.clone();
            std::thread::spawn(move || {
                let _ = p.handle(stream);
            });
        }
    });
    *slot = Some(pano.clone());
    Ok(pano)
}

/// Files go to %USERPROFILE%\Downloads\LanPano (LANREMOTE_HOME\pano for tests).
fn upload_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("LANREMOTE_HOME") {
        return PathBuf::from(home).join("pano");
    }
    let base = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("Downloads").join("LanPano")
}

impl Pano {
    pub fn open_local(&self) {
        open_url(&format!("http://localhost:{}/", self.port));
    }

    // ------------------------------------------------------------ feed

    fn add(&self, mut item: Value) {
        let mut f = self.feed.lock().unwrap();
        f.next_id += 1;
        item["id"] = json!(f.next_id);
        if item.get("ts").is_none() {
            item["ts"] = json!(now_ms());
        }
        f.items.push(item.clone());
        let excess = f.items.len().saturating_sub(MAX_ITEMS);
        f.items.drain(..excess);
        let msg = json!({"t": "add", "item": item}).to_string();
        f.subs.retain(|s| s.send(msg.clone()).is_ok());
    }

    fn clear(&self) {
        let mut f = self.feed.lock().unwrap();
        f.items.clear();
        let msg = json!({"t": "clear"}).to_string();
        f.subs.retain(|s| s.send(msg.clone()).is_ok());
    }

    fn preload_files(&self) {
        let Ok(rd) = std::fs::read_dir(&self.dir) else { return };
        let mut files: Vec<(SystemTime, String, u64)> = rd
            .flatten()
            .filter_map(|e| {
                let m = e.metadata().ok().filter(|m| m.is_file())?;
                Some((m.modified().ok()?, e.file_name().to_string_lossy().into_owned(), m.len()))
            })
            .collect();
        files.sort();
        for (mt, name, size) in files.into_iter().rev().take(30).rev() {
            let ts = mt.duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
            self.add(json!({"kind": "file", "name": name, "size": size, "mime": mime(&name), "src": "eski", "ts": ts}));
        }
    }

    // ------------------------------------------------------------ HTTP

    fn handle(&self, stream: TcpStream) -> Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let local = stream.peer_addr()?.ip().is_loopback();
        let mut r = BufReader::with_capacity(1 << 16, stream.try_clone()?);
        let mut w = stream;

        let mut line = String::new();
        r.read_line(&mut line)?;
        let mut parts = line.split_whitespace();
        let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("/").to_string());
        let mut len = 0u64;
        loop {
            let mut h = String::new();
            if r.read_line(&mut h)? == 0 || h.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
        }
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let path = pct_decode(path, false);
        let qs: HashMap<String, String> = query
            .split('&')
            .filter_map(|kv| kv.split_once('=').or(Some((kv, ""))))
            .map(|(k, v)| (pct_decode(k, true), pct_decode(v, true)))
            .collect();

        if !local && qs.get("k") != Some(&self.token) {
            return send(&mut w, 403, "text/plain; charset=utf-8", "Erişim yok: LanRemote'tan \"Panoyu aç\" kullanın veya QR kodu okutun.".as_bytes());
        }
        // Label of the sender: this PC's name, the other PC's name (n=...), or a phone.
        let src = if local {
            self.name.clone()
        } else {
            qs.get("n").filter(|n| !n.is_empty()).cloned().unwrap_or_else(|| "Telefon".into())
        };

        match (method.as_str(), path.as_str()) {
            ("GET", "/") => {
                let cfg = json!({
                    "k": self.token,
                    "n": if local { "" } else { qs.get("n").map(String::as_str).unwrap_or("") },
                    "url": format!("http://{}:{}/?k={}", lan_ip(), self.port, self.token),
                    "local": local,
                    "name": self.name,
                });
                let page = PAGE.replace("/*CFG*/null", &cfg.to_string());
                send(&mut w, 200, "text/html; charset=utf-8", page.as_bytes())
            }
            ("GET", "/events") => self.sse(&mut w),
            ("GET", p) if p.starts_with("/f/") => self.serve_file(&mut w, &p[3..], qs.contains_key("dl")),
            ("GET", "/pcclip") => match clipboard::get_text() {
                Some(text) if !text.is_empty() => {
                    self.add(json!({"kind": "text", "text": text, "src": "pc-pano"}));
                    send_json(&mut w, 200, json!({"ok": true}))
                }
                _ => send_json(&mut w, 200, json!({"ok": false, "err": format!("{} panosunda metin yok", self.name)})),
            },
            ("POST", "/text") => {
                if len > MAX_TEXT {
                    return send_json(&mut w, 400, json!({"err": "çok büyük"}));
                }
                let mut body = Vec::with_capacity(len as usize);
                (&mut r).take(len).read_to_end(&mut body)?;
                let text = serde_json::from_slice::<Value>(&body)
                    .ok()
                    .and_then(|v| v.get("text").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_default();
                if text.is_empty() {
                    return send_json(&mut w, 400, json!({"err": "boş"}));
                }
                self.add(json!({"kind": "text", "text": text, "src": src}));
                // Text from another device lands on this PC's clipboard too.
                let copied = !local && clipboard::set_text(&text);
                send_json(&mut w, 200, json!({"ok": true, "pcCopied": copied}))
            }
            ("POST", "/upload") => {
                let name = qs.get("name").cloned().unwrap_or_else(|| "dosya".into());
                self.upload(&mut r, &mut w, &name, len, src)
            }
            ("POST", "/clear") => {
                self.clear();
                send_json(&mut w, 200, json!({"ok": true}))
            }
            _ => send_json(&mut w, 404, json!({"err": "yok"})),
        }
    }

    fn sse(&self, w: &mut TcpStream) -> Result<()> {
        let (tx, rx) = crossbeam_channel::unbounded::<String>();
        let snapshot = {
            let mut f = self.feed.lock().unwrap();
            f.subs.push(tx);
            json!({"t": "init", "items": f.items}).to_string()
        };
        w.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        )?;
        w.write_all(format!("retry: 1000\ndata: {snapshot}\n\n").as_bytes())?;
        loop {
            let chunk = match rx.recv_timeout(Duration::from_secs(15)) {
                Ok(msg) => format!("data: {msg}\n\n"),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => ": ping\n\n".into(),
                Err(_) => return Ok(()),
            };
            w.write_all(chunk.as_bytes())?; // error = browser closed: drops rx, sub is pruned
        }
    }

    fn serve_file(&self, w: &mut TcpStream, name: &str, download: bool) -> Result<()> {
        let name = base_name(name);
        let path = self.dir.join(&name);
        let size = match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => m.len(),
            _ => return send_json(w, 404, json!({"err": "dosya yok"})),
        };
        let mut f = File::open(&path)?;
        let disp = if download { "attachment" } else { "inline" };
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {size}\r\nContent-Disposition: {disp}; filename*=UTF-8''{}\r\nCache-Control: private, max-age=86400\r\nConnection: close\r\n\r\n",
            mime(&name).unwrap_or("application/octet-stream"),
            pct_encode(&name)
        );
        w.write_all(head.as_bytes())?;
        std::io::copy(&mut f, &mut BufWriter::with_capacity(1 << 20, w))?;
        Ok(())
    }

    fn upload(&self, r: &mut impl Read, w: &mut TcpStream, name: &str, len: u64, src: String) -> Result<()> {
        let (name, file) = self.open_unique(name)?;
        let path = self.dir.join(&name);
        let mut out = BufWriter::with_capacity(1 << 20, file);
        let copied = std::io::copy(&mut r.take(len), &mut out).and_then(|n| out.flush().map(|_| n));
        drop(out);
        if !matches!(copied, Ok(n) if n == len) {
            let _ = std::fs::remove_file(&path);
            return send_json(w, 400, json!({"err": "yükleme yarım kaldı"}));
        }
        self.add(json!({"kind": "file", "name": name, "size": len, "mime": mime(&name), "src": src}));
        send_json(w, 200, json!({"ok": true, "name": name}))
    }

    fn open_unique(&self, name: &str) -> Result<(String, File)> {
        let name = base_name(name);
        let (stem, ext) = match name.rfind('.') {
            Some(i) if i > 0 => (&name[..i], &name[i..]),
            _ => (name.as_str(), ""),
        };
        for i in 0..10_000 {
            let cand = if i == 0 { name.clone() } else { format!("{stem} ({i}){ext}") };
            match std::fs::OpenOptions::new().write(true).create_new(true).open(self.dir.join(&cand)) {
                Ok(f) => return Ok((cand, f)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("dosya adı bulunamadı")
    }
}

fn send(w: &mut TcpStream, code: u16, ctype: &str, body: &[u8]) -> Result<()> {
    let reason = match code {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        _ => "Not Found",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    w.write_all(head.as_bytes())?;
    w.write_all(body)?;
    Ok(())
}

fn send_json(w: &mut TcpStream, code: u16, v: Value) -> Result<()> {
    send(w, code, "application/json", v.to_string().as_bytes())
}

/// File name without directories or characters Windows rejects.
fn base_name(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = name
        .chars()
        .map(|c| if c < ' ' || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .take(150)
        .collect();
    let clean = clean.trim_matches([' ', '.']).to_string();
    if clean.is_empty() { "dosya".into() } else { clean }
}

fn mime(name: &str) -> Option<&'static str> {
    let ext = name.rsplit('.').next()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "txt" | "log" => "text/plain; charset=utf-8",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mp3" => "audio/mpeg",
        "zip" => "application/zip",
        _ => return None,
    })
}

fn pct_decode(s: &str, plus_is_space: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (b[i], hex) {
            (b'%', Some(v)) => {
                out.push(v);
                i += 3;
                continue;
            }
            (b'+', _) if plus_is_space => out.push(b' '),
            (c, _) => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn pct_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn lan_ip() -> String {
    crate::discovery::local_ip().map(|i| i.to_string()).unwrap_or_else(|| "127.0.0.1".into())
}

/// Opens a pano page: as an app window in Edge when available, else the default browser.
pub fn open_url(url: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // Tests: LANREMOTE_PANO_OPEN_LOG=<file> records the URL instead of opening a window.
    if let Some(log) = std::env::var_os("LANREMOTE_PANO_OPEN_LOG") {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log) {
            let _ = writeln!(f, "{} {url}", std::process::id());
        }
        return;
    }
    static EDGE: OnceLock<Option<PathBuf>> = OnceLock::new();
    let edge = EDGE.get_or_init(|| {
        ["ProgramFiles(x86)", "ProgramFiles"]
            .iter()
            .filter_map(std::env::var_os)
            .map(|d| PathBuf::from(d).join(r"Microsoft\Edge\Application\msedge.exe"))
            .find(|p| p.is_file())
    });
    let ok = match edge {
        Some(e) => std::process::Command::new(e).arg(format!("--app={url}")).spawn().is_ok(),
        None => false,
    };
    if !ok {
        let _ = std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn();
    }
}
