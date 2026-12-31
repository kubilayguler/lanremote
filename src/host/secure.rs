//! Optional host helper for the UAC prompt. Windows shows it on a separate "secure desktop"
//! that only SYSTEM processes can see or click, so a small service (`lanremote secure-service`,
//! installed on request with admin approval) keeps a SYSTEM process (`lanremote secure-helper`)
//! in the console session. The app talks to it over two named pipes:
//!
//! - input pipe (app -> helper): `InputEvent` messages, injected on the current desktop.
//!   This also reaches windows of elevated apps, which Windows hides from normal processes.
//! - frame pipe (helper -> app): a state byte every ~100 ms, plus I420 images while the UAC
//!   prompt is open. Encoding and networking stay in the unprivileged app.
//!
//! The helper only acts on the normal desktop and on the UAC prompt, never on the lock screen.
use super::capture::Capturer;
use super::inject::Injector;
use crate::h264::I420;
use crate::net;
use crate::proto::InputEvent;
use anyhow::{Context, Result, bail};
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::FromRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, ERROR_SERVICE_DOES_NOT_EXIST, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::*;
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Pipes::*;
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId};
use windows::Win32::System::Services::*;
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::{PCWSTR, PWSTR, w};

/// Raise when the helper or its pipe protocol changes: the launcher then offers to update
/// the installed copy (self-update cannot write to Program Files).
const VERSION: &str = "1";
const SERVICE: PCWSTR = w!("LanRemoteSecure");
const INPUT_PIPE: &str = r"\\.\pipe\LanRemoteSecureInput";
const FRAME_PIPE: &str = r"\\.\pipe\LanRemoteSecureFrames";
const EXE: &str = "lanremote-secure.exe";
const VERSION_FILE: &str = "secure.version";
const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;

const STATE_NORMAL: u8 = 0;
const STATE_PROMPT: u8 = 1;
const STATE_FRAME: u8 = 2;

fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain(Some(0)).collect()
}

// ---------------------------------------------------------------- desktop state

/// Handle and name of the desktop that currently receives input. Fails for a normal process
/// while the UAC prompt or the lock screen is shown.
fn input_desktop() -> Result<(HDESK, String)> {
    unsafe {
        let h = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x01FF))?;
        let mut buf = [0u16; 64];
        let r = GetUserObjectInformationW(
            HANDLE(h.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&buf) as u32,
            None,
        );
        if let Err(e) = r {
            let _ = CloseDesktop(h);
            return Err(e.into());
        }
        let len = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        Ok((h, String::from_utf16_lossy(&buf[..len])))
    }
}

/// True while the normal desktop is shown (no UAC prompt, no lock screen).
pub fn normal_desktop() -> bool {
    match input_desktop() {
        Ok((h, name)) => {
            let _ = unsafe { CloseDesktop(h) };
            name.eq_ignore_ascii_case("Default")
        }
        Err(_) => false,
    }
}

/// True when the secure desktop belongs to a UAC prompt of this session (not the lock screen).
pub fn uac_prompt_open() -> bool {
    unsafe {
        let mut own = 0u32;
        let _ = ProcessIdToSessionId(std::process::id(), &mut own);
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return false };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let (mut consent, mut logon) = (false, false);
        let mut more = Process32FirstW(snap, &mut e).is_ok();
        while more {
            let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
            if name == "consent.exe" || name == "logonui.exe" {
                let mut session = own;
                let _ = ProcessIdToSessionId(e.th32ProcessID, &mut session);
                if session == own {
                    consent |= name == "consent.exe";
                    logon |= name == "logonui.exe";
                }
            }
            more = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
        consent && !logon
    }
}

// ---------------------------------------------------------------- app side

/// Injects through the helper when it is installed, directly otherwise.
#[derive(Default)]
pub struct Router {
    local: Injector,
    pipe: Option<File>,
    last_try: Option<Instant>,
}

impl Router {
    pub fn apply(&mut self, ev: InputEvent) {
        if self.pipe.is_none() && self.last_try.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
            self.last_try = Some(Instant::now());
            self.pipe = open_pipe(INPUT_PIPE, true).ok();
            if self.pipe.is_some() {
                self.local.release_all();
            }
        }
        if let Some(p) = &mut self.pipe {
            if net::send_msg(p, &ev).is_ok() {
                return;
            }
            self.pipe = None; // helper gone: it released its keys when the pipe closed
        }
        self.local.apply(ev);
    }
}

fn open_pipe(name: &str, write: bool) -> std::io::Result<File> {
    // Identification only: the pipe server must not be able to act as this user.
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    std::fs::OpenOptions::new().read(!write).write(write).security_qos_flags(SECURITY_IDENTIFICATION).open(name)
}

/// Images of the UAC prompt from the helper. Stops when dropped.
pub struct Feed(Arc<FeedState>);

#[derive(Default)]
struct FeedState {
    stop: AtomicBool,
    prompt: AtomicBool,
    frame: Mutex<Option<I420>>,
}

impl Feed {
    pub fn start() -> Self {
        let st = Arc::new(FeedState::default());
        let s = st.clone();
        std::thread::spawn(move || {
            while !s.stop.load(Ordering::Relaxed) {
                if let Ok(mut pipe) = open_pipe(FRAME_PIPE, false) {
                    let _ = s.read(&mut pipe);
                    s.prompt.store(false, Ordering::Relaxed);
                    s.frame.lock().unwrap().take();
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        Self(st)
    }

    /// The helper is running and sees the UAC prompt.
    pub fn prompt(&self) -> bool {
        self.0.prompt.load(Ordering::Relaxed)
    }

    pub fn take_frame(&self) -> Option<I420> {
        self.0.frame.lock().unwrap().take()
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::Relaxed);
    }
}

impl FeedState {
    fn read(&self, pipe: &mut impl Read) -> Result<()> {
        while !self.stop.load(Ordering::Relaxed) {
            let mut state = [0u8];
            pipe.read_exact(&mut state)?;
            if state[0] == STATE_FRAME {
                let mut dim = [0u8; 8];
                pipe.read_exact(&mut dim)?;
                let w = u32::from_le_bytes(dim[..4].try_into()?) as usize;
                let h = u32::from_le_bytes(dim[4..].try_into()?) as usize;
                if w == 0 || h == 0 || w > 16384 || h > 16384 || w % 2 + h % 2 != 0 {
                    bail!("bad frame size {w}x{h}");
                }
                let mut f = I420::new(w, h);
                pipe.read_exact(&mut f.y)?;
                pipe.read_exact(&mut f.u)?;
                pipe.read_exact(&mut f.v)?;
                *self.frame.lock().unwrap() = Some(f);
            }
            if state[0] == STATE_NORMAL {
                self.frame.lock().unwrap().take();
            }
            self.prompt.store(state[0] != STATE_NORMAL, Ordering::Relaxed);
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- helper process (SYSTEM)

/// Entry point of `lanremote secure-helper`.
pub fn run_helper() -> Result<()> {
    std::thread::spawn(|| {
        serve(FRAME_PIPE, PIPE_ACCESS_OUTBOUND, 1 << 20, |mut pipe| {
            let _ = send_frames(&mut pipe);
        })
    });
    serve(INPUT_PIPE, PIPE_ACCESS_INBOUND, 1 << 16, |mut pipe| {
        let mut injector = Injector::default();
        let mut desk = Desk::default();
        while let Ok(ev) = net::recv_msg::<InputEvent, _>(&mut pipe) {
            if desk.follow(|| {}) {
                injector.apply(ev);
            }
        }
        if desk.follow(|| {}) {
            injector.release_all();
        }
    })
}

/// Accepts one local client at a time from this session and hands its pipe to `handle`.
fn serve(name: &str, access: FILE_FLAGS_AND_ATTRIBUTES, buffer: u32, handle: impl Fn(File)) -> Result<()> {
    // SYSTEM: full access. Logged-on local users: read/write. Network logons: none.
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;GRGW;;;IU)"),
            1,
            &mut sd,
            None,
        )?
    };
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let name = wide(name);
    let mut own = 0u32;
    unsafe { ProcessIdToSessionId(std::process::id(), &mut own)? };
    loop {
        let pipe = unsafe {
            CreateNamedPipeW(
                PCWSTR(name.as_ptr()),
                access | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                buffer,
                buffer,
                0,
                Some(&sa),
            )
        };
        if pipe.is_invalid() {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        let file = unsafe { File::from_raw_handle(pipe.0 as _) };
        let connected = match unsafe { ConnectNamedPipe(pipe, None) } {
            Ok(()) => true,
            Err(e) => e.code() == ERROR_PIPE_CONNECTED.to_hresult(),
        };
        let mut session = u32::MAX;
        let same = unsafe { GetNamedPipeClientSessionId(pipe, &mut session).is_ok() } && session == own;
        if connected && same {
            handle(file);
        } else {
            drop(file);
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

/// The desktop the calling thread is attached to.
#[derive(Default)]
struct Desk {
    handle: Option<HDESK>,
    name: String,
    checked: Option<(Instant, bool)>,
}

impl Desk {
    /// Attaches the thread to the current input desktop (`before_switch` runs first).
    /// Returns whether the helper may act there: normal desktop or UAC prompt.
    fn follow(&mut self, before_switch: impl FnOnce()) -> bool {
        let Ok((h, name)) = input_desktop() else { return false };
        if name == self.name {
            let _ = unsafe { CloseDesktop(h) };
        } else {
            before_switch();
            if unsafe { SetThreadDesktop(h) }.is_err() {
                let _ = unsafe { CloseDesktop(h) };
                return false;
            }
            if let Some(old) = self.handle.replace(h) {
                let _ = unsafe { CloseDesktop(old) };
            }
            self.name = name;
            self.checked = None;
        }
        self.is_normal() || self.is_prompt()
    }

    fn is_normal(&self) -> bool {
        self.name.eq_ignore_ascii_case("Default")
    }

    fn is_prompt(&mut self) -> bool {
        if !self.name.eq_ignore_ascii_case("Winlogon") {
            return false;
        }
        match self.checked {
            Some((t, open)) if t.elapsed() < Duration::from_millis(150) => open,
            _ => {
                let open = uac_prompt_open();
                self.checked = Some((Instant::now(), open));
                open
            }
        }
    }
}

fn send_frames(pipe: &mut File) -> Result<()> {
    let mut desk = Desk::default();
    let mut cap: Option<(Capturer, I420)> = None;
    loop {
        let allowed = desk.follow(|| cap = None);
        if !allowed || desk.is_normal() {
            cap = None;
            pipe.write_all(&[STATE_NORMAL])?;
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        if cap.is_none() {
            cap = Capturer::new().ok().map(|c| {
                let yuv = I420::new(c.width, c.height);
                (c, yuv)
            });
        }
        let got = match &mut cap {
            Some((c, yuv)) => c.capture(100, yuv),
            None => {
                std::thread::sleep(Duration::from_millis(100));
                Ok(false)
            }
        };
        match (got, &cap) {
            (Ok(true), Some((_, f))) => {
                let mut head = vec![STATE_FRAME];
                head.extend_from_slice(&(f.width as u32).to_le_bytes());
                head.extend_from_slice(&(f.height as u32).to_le_bytes());
                pipe.write_all(&head)?;
                pipe.write_all(&f.y)?;
                pipe.write_all(&f.u)?;
                pipe.write_all(&f.v)?;
                std::thread::sleep(Duration::from_millis(30)); // ~30 fps is plenty for a dialog
            }
            (Ok(_), _) => pipe.write_all(&[STATE_PROMPT])?,
            (Err(_), _) => {
                cap = None;
                pipe.write_all(&[STATE_PROMPT])?;
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

// ---------------------------------------------------------------- service

static STOP: AtomicBool = AtomicBool::new(false);
static STATUS: AtomicIsize = AtomicIsize::new(0);

/// Entry point of `lanremote secure-service` (started by the service manager).
pub fn run_service() -> Result<()> {
    let mut name = wide("LanRemoteSecure");
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr())? };
    Ok(())
}

fn set_service_state(state: SERVICE_STATUS_CURRENT_STATE) {
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
        ..Default::default()
    };
    let _ = unsafe { SetServiceStatus(SERVICE_STATUS_HANDLE(STATUS.load(Ordering::Relaxed) as _), &st) };
}

unsafe extern "system" fn service_control(
    control: u32,
    _ty: u32,
    _data: *mut core::ffi::c_void,
    _ctx: *mut core::ffi::c_void,
) -> u32 {
    if control == SERVICE_CONTROL_STOP || control == SERVICE_CONTROL_SHUTDOWN {
        STOP.store(true, Ordering::Relaxed);
    }
    0
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let Ok(h) = (unsafe { RegisterServiceCtrlHandlerExW(SERVICE, Some(service_control), None) }) else { return };
    STATUS.store(h.0 as isize, Ordering::Relaxed);
    set_service_state(SERVICE_RUNNING);
    let mut helper: Option<Helper> = None;
    while !STOP.load(Ordering::Relaxed) {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if helper.as_ref().is_some_and(|c| c.session != session || c.exited()) {
            helper = None;
        }
        if helper.is_none() && session != u32::MAX {
            helper = Helper::spawn(session).ok();
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    drop(helper);
    set_service_state(SERVICE_STOPPED);
}

/// Helper process inside a kill-on-close job, so it never outlives the service.
struct Helper {
    session: u32,
    process: HANDLE,
    job: HANDLE,
}

impl Helper {
    fn spawn(session: u32) -> Result<Self> {
        unsafe {
            let mut own = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own)?;
            let mut token = HANDLE::default();
            let dup = DuplicateTokenEx(own, TOKEN_ALL_ACCESS, None, SecurityIdentification, TokenPrimary, &mut token);
            let _ = CloseHandle(own);
            dup?;
            let r = Self::spawn_with(token, session);
            let _ = CloseHandle(token);
            r
        }
    }

    unsafe fn spawn_with(token: HANDLE, session: u32) -> Result<Self> {
        unsafe {
            SetTokenInformation(token, TokenSessionId, (&raw const session).cast(), 4)?;
            let exe = std::env::current_exe()?;
            let app = wide(&exe);
            let mut cmd = wide(format!("\"{}\" secure-helper", exe.display()));
            let mut desktop = wide("winsta0\\default");
            let si = STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop.as_mut_ptr()),
                ..Default::default()
            };
            let job = CreateJobObjectW(None, PCWSTR::null())?;
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let mut pi = PROCESS_INFORMATION::default();
            let started = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )
            .and_then(|_| {
                CreateProcessAsUserW(
                    Some(token),
                    PCWSTR(app.as_ptr()),
                    Some(PWSTR(cmd.as_mut_ptr())),
                    None,
                    None,
                    false,
                    CREATE_NO_WINDOW | CREATE_SUSPENDED,
                    None,
                    PCWSTR::null(),
                    &si,
                    &mut pi,
                )
            });
            if let Err(e) = started {
                let _ = CloseHandle(job);
                return Err(e.into());
            }
            if let Err(e) = AssignProcessToJobObject(job, pi.hProcess) {
                let _ = TerminateProcess(pi.hProcess, 1);
                let _ = CloseHandle(pi.hThread);
                let _ = CloseHandle(pi.hProcess);
                let _ = CloseHandle(job);
                return Err(e.into());
            }
            ResumeThread(pi.hThread);
            let _ = CloseHandle(pi.hThread);
            Ok(Self { session, process: pi.hProcess, job })
        }
    }

    fn exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.process, 0) == WAIT_OBJECT_0 }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.job); // kills the helper
            WaitForSingleObject(self.process, 3000);
            let _ = CloseHandle(self.process);
        }
    }
}

// ---------------------------------------------------------------- install / uninstall

#[derive(Clone, Copy, PartialEq)]
pub enum Installed {
    No,
    Running,
    Stopped,
    /// An older helper is installed than this build expects.
    Outdated,
}

struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn install_dir() -> Result<PathBuf> {
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)?;
        let s = p.to_string();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        Ok(PathBuf::from(s?).join("LanRemote"))
    }
}

fn service_state(svc: &Sc) -> Option<SERVICE_STATUS_CURRENT_STATE> {
    let mut st = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(svc.0, &mut st).ok()? };
    Some(st.dwCurrentState)
}

pub fn installed() -> Installed {
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).map(Sc) else {
            return Installed::No;
        };
        let Ok(svc) = OpenServiceW(scm.0, SERVICE, SERVICE_QUERY_STATUS).map(Sc) else { return Installed::No };
        let version = install_dir().and_then(|d| Ok(std::fs::read_to_string(d.join(VERSION_FILE))?)).unwrap_or_default();
        if version.trim() != VERSION {
            return Installed::Outdated;
        }
        match service_state(&svc) {
            Some(SERVICE_RUNNING) => Installed::Running,
            _ => Installed::Stopped,
        }
    }
}

/// Runs this exe elevated with `secure-install` / `secure-uninstall` and waits for it.
/// Windows shows its own admin prompt.
pub fn request(install: bool) -> Result<()> {
    let exe = std::env::current_exe()?.display().to_string().replace('\'', "''");
    let cmd = if install { "secure-install" } else { "secure-uninstall" };
    let script = format!(
        "try {{ $p = Start-Process -FilePath '{exe}' -ArgumentList '{cmd}' -Verb RunAs -Wait -PassThru; \
         exit $p.ExitCode }} catch {{ exit 3 }}"
    );
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW_FLAG)
        .status()
        .context("powershell.exe")?;
    match status.code() {
        Some(0) => Ok(()),
        Some(3) => bail!("Yönetici izni verilmedi"),
        c => bail!("İşlem başarısız (kod {c:?})"),
    }
}

/// Stops the service and waits, so its exe can be replaced.
fn stop_service(svc: &Sc) {
    let mut st = SERVICE_STATUS::default();
    let _ = unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) };
    for _ in 0..50 {
        if service_state(svc).is_none_or(|s| s == SERVICE_STOPPED) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn open_existing(scm: &Sc) -> Result<Option<Sc>> {
    match unsafe { OpenServiceW(scm.0, SERVICE, SERVICE_ALL_ACCESS) } {
        Ok(h) => Ok(Some(Sc(h))),
        Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Entry point of `lanremote secure-install` (elevated).
pub fn install() -> Result<()> {
    let scm = Sc(unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)? });
    let existing = open_existing(&scm)?;
    if let Some(s) = &existing {
        stop_service(s);
    }
    // Program Files: only admins can replace the exe that runs as SYSTEM.
    let dir = install_dir()?;
    std::fs::create_dir_all(&dir)?;
    let exe = dir.join(EXE);
    let src = std::env::current_exe()?;
    let mut tries = 0;
    while let Err(e) = std::fs::copy(&src, &exe) {
        tries += 1;
        if tries > 20 {
            return Err(e).context("copy");
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    std::fs::write(dir.join(VERSION_FILE), VERSION)?;
    let svc = match existing {
        Some(s) => s,
        None => {
            let cmd = wide(format!("\"{}\" secure-service", exe.display()));
            Sc(unsafe {
                CreateServiceW(
                    scm.0,
                    SERVICE,
                    w!("LanRemote UAC desteği"),
                    SERVICE_ALL_ACCESS,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(cmd.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                )?
            })
        }
    };
    unsafe { StartServiceW(svc.0, None)? };
    Ok(())
}

/// Entry point of `lanremote secure-uninstall` (elevated).
pub fn uninstall() -> Result<()> {
    let scm = Sc(unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)? });
    if let Some(svc) = open_existing(&scm)? {
        stop_service(&svc);
        unsafe { DeleteService(svc.0)? };
    }
    let dir = install_dir()?;
    for _ in 0..20 {
        if !dir.join(EXE).exists() || std::fs::remove_file(dir.join(EXE)).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let _ = std::fs::remove_file(dir.join(VERSION_FILE));
    let _ = std::fs::remove_dir(&dir); // only when empty
    Ok(())
}
