//! Windows shell integration of the main menu: single instance, start with Windows,
//! notification-area (tray) icon.
use crate::config::app_dir;
use anyhow::{Result, bail};
use crossbeam_channel::Sender;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, LRESULT, POINT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

#[derive(Clone, Copy, PartialEq)]
pub enum Cmd {
    Show,
    Quit,
}

// ---------------------------------------------------------------- single instance

/// Held by the one running main menu (per settings folder).
pub struct Instance(HANDLE);

// The handle is only waited on.
unsafe impl Send for Instance {}

impl Instance {
    /// `None`: already running. The other instance is asked to show its window, unless this
    /// one was only started by Windows (`startup`).
    pub fn acquire(startup: bool) -> Option<Self> {
        let mut h = DefaultHasher::new();
        app_dir("APPDATA").to_string_lossy().to_lowercase().hash(&mut h);
        let name = wide(&format!("Local\\LanRemote-{:016x}", h.finish()));
        // Restarted by the self-update: the old process may need a moment to exit.
        let updated = std::env::var_os(crate::updater::SKIP_ENV).is_some();
        for left in (0..if updated { 25 } else { 1 }).rev() {
            unsafe {
                let Ok(ev) = CreateEventW(None, false, false, PCWSTR(name.as_ptr())) else { return Some(Self(HANDLE::default())) };
                if GetLastError() != ERROR_ALREADY_EXISTS {
                    return Some(Self(ev));
                }
                if left == 0 && !startup {
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    let _ = SetEvent(ev);
                }
                let _ = CloseHandle(ev);
            }
            if left > 0 {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        None
    }

    /// Reports later starts of the app as `Cmd::Show`.
    pub fn watch(self, send: impl Fn(Cmd) + Send + 'static) {
        std::thread::spawn(move || {
            let this = self;
            while !this.0.is_invalid() && unsafe { WaitForSingleObject(this.0, INFINITE) } == WAIT_OBJECT_0 {
                send(Cmd::Show);
            }
        });
    }
}

// ---------------------------------------------------------------- start with Windows

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_NAME: PCWSTR = w!("LanRemote");

fn run_command() -> Result<String> {
    Ok(format!("\"{}\" --startup", std::env::current_exe()?.display()))
}

fn registered() -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut len = std::mem::size_of_val(&buf) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut len))
    };
    r.is_ok().then(|| String::from_utf16_lossy(&buf[..(len as usize / 2).saturating_sub(1)]))
}

pub fn autostart() -> bool {
    registered().is_some()
}

pub fn set_autostart(on: bool) -> Result<()> {
    let r = if on {
        let v = wide(&run_command()?);
        unsafe {
            RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME, REG_SZ.0, Some(v.as_ptr().cast()), (v.len() * 2) as u32)
        }
    } else {
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_NAME) }
    };
    if r.is_err() {
        bail!("kayıt defteri hatası {}", r.0);
    }
    Ok(())
}

// ---------------------------------------------------------------- icon

pub const ICON_SIZE: usize = 32;

/// App icon (a monitor), drawn in code: RGBA, `ICON_SIZE` squared.
pub fn icon_rgba() -> Vec<u8> {
    let mut px = vec![0u8; ICON_SIZE * ICON_SIZE * 4];
    let mut fill = |x0: usize, y0: usize, x1: usize, y1: usize, c: [u8; 4]| {
        for y in y0..y1 {
            for x in x0..x1 {
                px[(y * ICON_SIZE + x) * 4..][..4].copy_from_slice(&c);
            }
        }
    };
    let (frame, screen) = ([235, 238, 245, 255], [40, 120, 240, 255]);
    fill(2, 4, 30, 24, frame);
    fill(4, 6, 28, 22, screen);
    fill(13, 24, 19, 27, frame);
    fill(9, 27, 23, 29, frame);
    fill(8, 10, 20, 12, frame);
    fill(8, 14, 16, 16, frame);
    px
}

// ---------------------------------------------------------------- tray

const WM_TRAY: u32 = WM_APP + 1;
const MENU_SHOW: usize = 1;
const MENU_QUIT: usize = 2;
static SENDER: OnceLock<Box<dyn Fn(Cmd) + Send + Sync>> = OnceLock::new();
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static ICON: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

fn icon_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut d = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: HICON(ICON.load(Ordering::Relaxed) as _),
        ..Default::default()
    };
    for (d, s) in d.szTip.iter_mut().zip("LanRemote".encode_utf16()) {
        *d = s;
    }
    d
}

fn emit(cmd: Cmd) {
    if let Some(f) = SENDER.get() {
        f(cmd);
    }
}

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TRAY => match lp.0 as u32 {
                WM_LBUTTONUP => emit(Cmd::Show),
                WM_RBUTTONUP => {
                    if let Ok(menu) = CreatePopupMenu() {
                        let _ = AppendMenuW(menu, MF_STRING, MENU_SHOW, w!("Aç"));
                        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, w!("Çıkış"));
                        let mut p = POINT::default();
                        let _ = GetCursorPos(&mut p);
                        // Needed so the menu closes when the user clicks elsewhere.
                        let _ = SetForegroundWindow(hwnd);
                        match TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, None, hwnd, None).0 as usize {
                            MENU_SHOW => emit(Cmd::Show),
                            MENU_QUIT => emit(Cmd::Quit),
                            _ => {}
                        }
                        let _ = DestroyMenu(menu);
                    }
                }
                _ => {}
            },
            // Explorer restarted: its icons are gone.
            m if m != 0 && m == TASKBAR_CREATED.load(Ordering::Relaxed) => {
                let _ = Shell_NotifyIconW(NIM_ADD, &icon_data(hwnd));
            }
            _ => return DefWindowProcW(hwnd, msg, wp, lp),
        }
        LRESULT(0)
    }
}

/// Shows the tray icon; `send` is called on its thread.
pub fn start_tray(send: impl Fn(Cmd) + Send + Sync + 'static) {
    let _ = SENDER.set(Box::new(send));
    std::thread::spawn(|| unsafe {
        let mut bgra = icon_rgba();
        for p in bgra.chunks_exact_mut(4) {
            p.swap(0, 2);
        }
        let mask = [0u8; ICON_SIZE * ICON_SIZE / 8];
        let size = ICON_SIZE as i32;
        if let Ok(i) = CreateIcon(None, size, size, 1, 32, mask.as_ptr(), bgra.as_ptr()) {
            ICON.store(i.0 as isize, Ordering::Relaxed);
        }
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);
        let Ok(module) = GetModuleHandleW(PCWSTR::null()) else { return };
        let class = WNDCLASSW {
            lpfnWndProc: Some(tray_proc),
            hInstance: module.into(),
            lpszClassName: w!("LanRemoteTray"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("LanRemoteTray"),
            w!("LanRemoteTray"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            None,
        ) else {
            return;
        };
        WINDOW.store(hwnd.0 as isize, Ordering::Relaxed);
        // At logon the taskbar may not be ready yet; TaskbarCreated covers a later start.
        for _ in 0..10 {
            if Shell_NotifyIconW(NIM_ADD, &icon_data(hwnd)).as_bool() {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

pub fn remove_tray() {
    let hwnd = WINDOW.load(Ordering::Relaxed);
    if hwnd != 0 {
        let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &icon_data(HWND(hwnd as _))) };
    }
}

/// `send` for `start_tray` and `Instance::watch`: queues the command and wakes the UI.
pub fn forward(tx: Sender<Cmd>, ctx: eframe::egui::Context) -> impl Fn(Cmd) + Send + Sync + Clone + 'static {
    move |cmd| {
        let _ = tx.send(cmd);
        ctx.request_repaint();
    }
}
