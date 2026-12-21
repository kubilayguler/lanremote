//! Keyboard capture: forwards raw scancodes (incl. Win, Alt+Tab) while capture is on.
//! Ctrl+Alt+Shift toggles capture.
//!
//! Windows does not call a WH_KEYBOARD_LL hook while a window of the hooking process
//! itself is in the foreground (measured on Windows 11: the hook fires only when another
//! app is focused). The viewer is always the foreground window when keys should be
//! forwarded, so the hook runs in a small helper process (`lanremote keyhook <viewer pid>`)
//! that talks to the viewer over its stdin/stdout:
//!
//! viewer -> helper: `S <connected 0|1> <capture 0|1> [<char mode 0|1>]` (state changes)
//! helper -> viewer: `K <scan> <vk> <extended 0|1> <down 0|1>`, `C <code point> <down 0|1>`
//! (typed character, char mode), `T <capture 0|1>` (hotkey toggle), `M <char mode 0|1>`
//! (Ctrl+Alt+F9 toggle)
//!
//! The helper exits when its stdin closes (viewer exited or was killed).
use crate::proto::{C2H, INJECT_TAG, InputEvent, debug_log};
use crossbeam_channel::Sender;
use eframe::egui;
use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, GetKeyboardLayout, ToUnicodeEx, VK_CAPITAL, VK_CONTROL, VK_F9, VK_LCONTROL, VK_LWIN, VK_RWIN, VK_LMENU, VK_LSHIFT, VK_MENU, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, HC_ACTION,
    KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_UP, MSG, SetWindowsHookExW, TranslateMessage, WH_KEYBOARD_LL,
};

// ---------------------------------------------------------------- viewer side

/// Whether keyboard (and in input mode, mouse) goes to the host.
pub static CAPTURE: AtomicBool = AtomicBool::new(false);
/// Set while the TCP session is alive.
pub static CONNECTED: AtomicBool = AtomicBool::new(false);
/// Typed characters are sent as Unicode instead of scancodes (layout independent). Per session.
pub static CHAR_MODE: AtomicBool = AtomicBool::new(true);
/// Shift / Alt physically held. While capturing, the hook swallows these keys, so egui never
/// sees them; the helper still reports them.
pub static SHIFT_DOWN: AtomicBool = AtomicBool::new(false);
pub static ALT_DOWN: AtomicBool = AtomicBool::new(false);
static HELPER_IN: Mutex<Option<ChildStdin>> = Mutex::new(None);

pub fn set_capture(on: bool) {
    CAPTURE.store(on, Ordering::Relaxed);
    sync_helper();
}

pub fn set_connected(on: bool) {
    CONNECTED.store(on, Ordering::Relaxed);
    sync_helper();
}

pub fn set_char_mode(on: bool) {
    CHAR_MODE.store(on, Ordering::Relaxed);
    sync_helper();
}

fn sync_helper() {
    if let Some(stdin) = HELPER_IN.lock().unwrap().as_mut() {
        let _ = writeln!(
            stdin,
            "S {} {} {}",
            CONNECTED.load(Ordering::Relaxed) as u8,
            CAPTURE.load(Ordering::Relaxed) as u8,
            CHAR_MODE.load(Ordering::Relaxed) as u8
        );
        let _ = stdin.flush();
    }
}

/// Starts the hook helper process and forwards its key events to the host.
pub fn install(tx: Sender<C2H>, ctx: egui::Context) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = Command::new(std::env::current_exe()?)
        .args(["keyhook", &std::process::id().to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    *HELPER_IN.lock().unwrap() = child.stdin.take();
    sync_helper();
    std::thread::Builder::new().name("keyhook-reader".into()).spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let f: Vec<&str> = line.split_whitespace().collect();
            match f.as_slice() {
                ["K", scan, vk, ext, down] => {
                    let (Ok(scan), Ok(vk)) = (scan.parse(), vk.parse()) else { continue };
                    match vk {
                        0x10 | 0xA0 | 0xA1 => SHIFT_DOWN.store(*down == "1", Ordering::Relaxed),
                        0x12 | 0xA4 | 0xA5 => ALT_DOWN.store(*down == "1", Ordering::Relaxed),
                        _ => {}
                    }
                    let _ = tx.send(C2H::Input(InputEvent::Key { scan, vk, extended: *ext == "1", down: *down == "1" }));
                }
                ["C", code, down] => {
                    let Ok(code) = code.parse() else { continue };
                    let _ = tx.send(C2H::Input(InputEvent::Char { code, down: *down == "1" }));
                }
                ["M", on] => {
                    CHAR_MODE.store(*on == "1", Ordering::Relaxed);
                    ctx.request_repaint();
                }
                ["T", on] => {
                    SHIFT_DOWN.store(false, Ordering::Relaxed);
                    ALT_DOWN.store(false, Ordering::Relaxed);
                    CAPTURE.store(*on == "1", Ordering::Relaxed);
                    let _ = tx.send(C2H::Input(InputEvent::ReleaseAll));
                    ctx.request_repaint();
                }
                _ => {}
            }
        }
        let _ = child.wait();
    })?;
    Ok(())
}

// ---------------------------------------------------------------- helper process

static VIEWER_PID: AtomicU32 = AtomicU32::new(0);
static H_CONNECTED: AtomicBool = AtomicBool::new(false);
static H_CAPTURE: AtomicBool = AtomicBool::new(false);
static H_CHAR: AtomicBool = AtomicBool::new(true);
static F9_SWALLOWED: AtomicBool = AtomicBool::new(false);
/// Keys (scan | extended << 8) whose key-down was sent as a character -> that code point.
static CHAR_KEYS: Mutex<Vec<(u16, u32)>> = Mutex::new(Vec::new());
static MODS: AtomicU8 = AtomicU8::new(0);
static OUT: OnceLock<Sender<String>> = OnceLock::new();
static DEBUG: OnceLock<bool> = OnceLock::new();

/// Entry point of `lanremote keyhook <viewer pid>`.
pub fn run_helper(viewer_pid: u32) -> anyhow::Result<()> {
    VIEWER_PID.store(viewer_pid, Ordering::Relaxed);
    let _ = DEBUG.set(std::env::var_os("LANREMOTE_DEBUG_INPUT").is_some());

    // Writes never block the hook callback: lines go through a channel to this thread.
    let (out_tx, out_rx) = crossbeam_channel::unbounded::<String>();
    let _ = OUT.set(out_tx);
    std::thread::spawn(move || {
        let mut stdout = std::io::stdout().lock();
        for line in out_rx {
            if writeln!(stdout, "{line}").and_then(|_| stdout.flush()).is_err() {
                std::process::exit(0);
            }
        }
    });
    std::thread::spawn(|| {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if let ["S", connected, capture, rest @ ..] = f.as_slice() {
                H_CONNECTED.store(*connected == "1", Ordering::Relaxed);
                H_CAPTURE.store(*capture == "1", Ordering::Relaxed);
                if let Some(m) = rest.first() {
                    H_CHAR.store(*m == "1", Ordering::Relaxed);
                }
            }
        }
        std::process::exit(0); // viewer gone
    });

    unsafe {
        let module = GetModuleHandleW(None)?;
        let installed = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), Some(HINSTANCE(module.0)), 0);
        debug_log(&format!("keyhook helper for {viewer_pid}: {installed:?}"));
        installed?;
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

fn viewer_is_foreground() -> bool {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        pid == VIEWER_PID.load(Ordering::Relaxed)
    }
}

/// The character this key press types with the viewer's keyboard layout, if any.
fn typed_char(kb: &KBDLLHOOKSTRUCT, mods: u8) -> Option<u32> {
    // Ctrl or Alt alone (shortcuts) and the Windows key are never text; Ctrl+Alt is AltGr.
    if matches!(mods & 3, 1 | 2) {
        return None;
    }
    unsafe {
        if GetAsyncKeyState(VK_LWIN.0 as i32) < 0 || GetAsyncKeyState(VK_RWIN.0 as i32) < 0 {
            return None;
        }
        let mut state = [0u8; 256];
        if mods & 4 != 0 {
            state[VK_SHIFT.0 as usize] = 0x80;
        }
        if mods & 3 == 3 {
            state[VK_CONTROL.0 as usize] = 0x80;
            state[VK_MENU.0 as usize] = 0x80;
        }
        if GetKeyState(VK_CAPITAL.0 as i32) & 1 != 0 {
            state[VK_CAPITAL.0 as usize] = 1;
        }
        let thread = GetWindowThreadProcessId(GetForegroundWindow(), None);
        let layout = GetKeyboardLayout(thread);
        let mut buf = [0u16; 4];
        // Flag 4: do not change the dead-key state of the layout.
        let n = ToUnicodeEx(kb.vkCode, kb.scanCode, &state, &mut buf, 4, Some(layout));
        if n != 1 {
            return None;
        }
        let c = char::from_u32(buf[0] as u32)?;
        (!c.is_control()).then_some(c as u32)
    }
}

fn emit(line: String) {
    if let Some(out) = OUT.get() {
        let _ = out.send(line);
    }
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && H_CONNECTED.load(Ordering::Relaxed) {
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let foreground = viewer_is_foreground();
        if *DEBUG.get().unwrap_or(&false) {
            debug_log(&format!(
                "hook vk={:#04x} scan={:#04x} flags={:#x} extra={:#x} capture={} fg={foreground}",
                kb.vkCode,
                kb.scanCode,
                kb.flags.0,
                kb.dwExtraInfo,
                H_CAPTURE.load(Ordering::Relaxed)
            ));
        }
        // Only our own host's injected events are skipped (same-machine loop). Other injected
        // keys (PowerToys remaps, AutoHotkey, vendor keyboard software) are real user input.
        if kb.dwExtraInfo != INJECT_TAG && foreground {
            let up = kb.flags.0 & LLKHF_UP.0 != 0;
            let vk = kb.vkCode as u16;
            let bit = match vk {
                v if v == VK_LCONTROL.0 || v == VK_RCONTROL.0 || v == VK_CONTROL.0 => 1,
                v if v == VK_LMENU.0 || v == VK_RMENU.0 || v == VK_MENU.0 => 2,
                v if v == VK_LSHIFT.0 || v == VK_RSHIFT.0 || v == VK_SHIFT.0 => 4,
                _ => 0,
            };
            let mods = MODS.load(Ordering::Relaxed);
            // Ctrl+Alt+F9: toggle char mode for this session.
            if vk == VK_F9.0 && mods == 3 && !up {
                let now = !H_CHAR.load(Ordering::Relaxed);
                H_CHAR.store(now, Ordering::Relaxed);
                F9_SWALLOWED.store(true, Ordering::Relaxed);
                emit(format!("M {}", now as u8));
                return LRESULT(1);
            }
            if vk == VK_F9.0 && up && F9_SWALLOWED.swap(false, Ordering::Relaxed) {
                return LRESULT(1);
            }
            if bit != 0 {
                if up {
                    MODS.fetch_and(!bit, Ordering::Relaxed);
                } else {
                    let prev = MODS.fetch_or(bit, Ordering::Relaxed);
                    if prev | bit == 7 && prev != 7 {
                        // Ctrl+Alt+Shift just completed: toggle capture.
                        let now = !H_CAPTURE.load(Ordering::Relaxed);
                        H_CAPTURE.store(now, Ordering::Relaxed);
                        emit(format!("T {}", now as u8));
                        return LRESULT(1);
                    }
                }
            }
            if H_CAPTURE.load(Ordering::Relaxed) {
                let ext = kb.flags.0 & LLKHF_EXTENDED.0 != 0;
                let key_id = kb.scanCode as u16 | (ext as u16) << 8;
                if up {
                    let mut keys = CHAR_KEYS.lock().unwrap();
                    if let Some(i) = keys.iter().position(|(k, _)| *k == key_id) {
                        let (_, code) = keys.swap_remove(i);
                        emit(format!("C {code} 0"));
                        return LRESULT(1);
                    }
                } else if bit == 0 && H_CHAR.load(Ordering::Relaxed) {
                    if let Some(code) = typed_char(kb, MODS.load(Ordering::Relaxed)) {
                        let mut keys = CHAR_KEYS.lock().unwrap();
                        if !keys.iter().any(|(k, _)| *k == key_id) {
                            keys.push((key_id, code));
                        }
                        emit(format!("C {code} 1"));
                        return LRESULT(1);
                    }
                }
                emit(format!("K {} {vk} {} {}", kb.scanCode as u16, ext as u8, (!up) as u8));
                // Let modifier key-ups through locally so local modifier state never sticks.
                if !(up && bit != 0) {
                    return LRESULT(1);
                }
            }
        } else if !foreground {
            MODS.store(0, Ordering::Relaxed);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}
