//! Built-in system-wide glass/translucency controller for external Windows applications.
//!
//! Applies DWM Blur / Acrylic (`SetWindowCompositionAttribute`) and optional `WS_EX_LAYERED` alpha
//! to eligible top-level windows without DLL injection, guarded by a single-owner named mutex so
//! multiple RustyFiles processes (Dock + main windows) never fight over external windows.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{COLORREF, CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Threading::{CreateMutexW, OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetClassNameW, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
    LWA_ALPHA, SetLayeredWindowAttributes, SetWindowLongW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, PCSTR, PCWSTR, PWSTR};

const WCA_ACCENT_POLICY: u32 = 19;
const ACCENT_DISABLED: u32 = 0;
const ACCENT_ENABLE_BLURBEHIND: u32 = 3;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExtGlassMode {
    #[default]
    Off,
    Blur,
    Acrylic,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtGlassConfig {
    pub mode: ExtGlassMode,
    pub opacity: u8,
    pub tint_abgr: u32,
    pub exclude_exes: Vec<String>,
}

impl Default for ExtGlassConfig {
    fn default() -> Self {
        Self { mode: ExtGlassMode::Off, opacity: 225, tint_abgr: 0x99_18_18_18, exclude_exes: Vec::new() }
    }
}

#[repr(C)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attrib: u32,
    pv_data: *mut c_void,
    cb_data: usize,
}

type SetWindowCompositionAttributeFn = unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> BOOL;

fn set_wca_fn() -> Option<SetWindowCompositionAttributeFn> {
    static FN: OnceLock<Option<SetWindowCompositionAttributeFn>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let mod_name = crate::wide::wide("user32.dll");
        let hmod = GetModuleHandleW(PCWSTR(mod_name.as_ptr())).ok()?;
        let proc = GetProcAddress(hmod, PCSTR(c"SetWindowCompositionAttribute".as_ptr().cast()))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, SetWindowCompositionAttributeFn>(proc))
    })
}

pub fn should_skip_class(cls: &str) -> bool {
    matches!(
        cls,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "Windows.UI.Core.CoreWindow"
            | "TaskListThumbnailWnd"
            | "tooltips_class32"
            | "#32768"
            | "MultitaskingViewFrame"
            | "ForegroundStaging"
            | "EdgeUiInputTopWndClass"
            | "Shell_InputSwitchTopLevelWindow"
    )
}

pub fn should_skip_exe(exe: &str, excludes: &[String]) -> bool {
    let lower = exe.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "rustyfiles.exe" | "directlook.exe" | "rustyfiles-shellguard.exe") {
        return true;
    }
    excludes.iter().any(|e| e.trim().eq_ignore_ascii_case(&lower))
}

pub fn is_fullscreen_rect(win: RECT, mon: RECT) -> bool {
    win.left <= mon.left && win.top <= mon.top && win.right >= mon.right && win.bottom >= mon.bottom
}

fn hwnd_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n <= 0 { String::new() } else { String::from_utf16_lossy(&buf[..n as usize]) }
}

fn pid_exe_name(pid: u32) -> String {
    unsafe {
        let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(proc, PROCESS_NAME_FORMAT(0), PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(proc);
        if !ok {
            return String::new();
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&full).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

fn monitor_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let hm = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(hm, &mut mi).as_bool().then_some(mi.rcMonitor)
    }
}

#[derive(Clone, Copy)]
struct SavedWindow {
    had_layered: bool,
    applied_layered: bool,
}

fn apply_accent_policy(hwnd: HWND, mode: ExtGlassMode, tint_abgr: u32) {
    let Some(func) = set_wca_fn() else { return };
    let state = match mode {
        ExtGlassMode::Off => ACCENT_DISABLED,
        ExtGlassMode::Blur => ACCENT_ENABLE_BLURBEHIND,
        ExtGlassMode::Acrylic => ACCENT_ENABLE_ACRYLICBLURBEHIND,
    };
    let mut policy = AccentPolicy {
        accent_state: state,
        accent_flags: if mode == ExtGlassMode::Off { 0 } else { 2 },
        gradient_color: if mode == ExtGlassMode::Off { 0 } else { tint_abgr },
        animation_id: 0,
    };
    let mut data = WindowCompositionAttribData {
        attrib: WCA_ACCENT_POLICY,
        pv_data: (&mut policy as *mut AccentPolicy).cast(),
        cb_data: size_of::<AccentPolicy>(),
    };
    unsafe {
        let _ = func(hwnd, &mut data);
    }
}

fn apply_to_window(hwnd: HWND, cfg: &ExtGlassConfig, tracked: &mut HashMap<isize, SavedWindow>) {
    let key = hwnd.0 as isize;
    let saved = tracked.entry(key).or_insert_with(|| {
        let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        SavedWindow { had_layered: (ex & WS_EX_LAYERED.0) != 0, applied_layered: false }
    });
    apply_accent_policy(hwnd, cfg.mode, cfg.tint_abgr);
    if cfg.opacity < 255 {
        let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if (ex & WS_EX_LAYERED.0) == 0 {
            unsafe { SetWindowLongW(hwnd, GWL_EXSTYLE, (ex | WS_EX_LAYERED.0) as i32) };
            saved.applied_layered = true;
        }
        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), cfg.opacity, LWA_ALPHA);
        }
    } else if saved.applied_layered {
        let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        unsafe { SetWindowLongW(hwnd, GWL_EXSTYLE, (ex & !WS_EX_LAYERED.0) as i32) };
        saved.applied_layered = false;
    }
}

fn restore_window(hwnd: HWND, saved: SavedWindow) {
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return;
    }
    apply_accent_policy(hwnd, ExtGlassMode::Off, 0);
    if saved.applied_layered && !saved.had_layered {
        let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        unsafe { SetWindowLongW(hwnd, GWL_EXSTYLE, (ex & !WS_EX_LAYERED.0) as i32) };
    } else if saved.had_layered {
        unsafe {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
    }
}

fn restore_all(tracked: &mut HashMap<isize, SavedWindow>) {
    for (h, saved) in tracked.drain() {
        restore_window(HWND(h as *mut c_void), saved);
    }
}

fn collect_eligible_windows(cfg: &ExtGlassConfig) -> Vec<HWND> {
    struct Ctx<'a> {
        our_pid: u32,
        cfg: &'a ExtGlassConfig,
        out: Vec<HWND>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lp.0 as *mut Ctx<'_>) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let ex = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
        if (ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0)) != 0 {
            return BOOL(1);
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() || r.right <= r.left || r.bottom <= r.top {
            return BOOL(1);
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == 0 || pid == ctx.our_pid {
            return BOOL(1);
        }
        let cls = hwnd_class(hwnd);
        if cls.is_empty() || should_skip_class(&cls) {
            return BOOL(1);
        }
        let exe = pid_exe_name(pid);
        if !exe.is_empty() && should_skip_exe(&exe, &ctx.cfg.exclude_exes) {
            return BOOL(1);
        }
        if let Some(mon) = monitor_rect(hwnd)
            && is_fullscreen_rect(r, mon)
        {
            return BOOL(1);
        }
        ctx.out.push(hwnd);
        BOOL(1)
    }
    let mut ctx = Ctx { our_pid: std::process::id(), cfg, out: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM((&mut ctx as *mut Ctx<'_>) as isize));
    }
    ctx.out
}

enum Msg {
    Config(ExtGlassConfig),
    Shutdown,
}

static TX: Mutex<Option<mpsc::Sender<Msg>>> = Mutex::new(None);

fn try_claim_owner_mutex() -> Option<windows::Win32::Foundation::HANDLE> {
    let name = crate::wide::wide(r"Local\rustyfiles-ext-glass-owner");
    unsafe {
        let h = CreateMutexW(None, false, PCWSTR(name.as_ptr())).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(h);
            return None;
        }
        Some(h)
    }
}

fn ensure_thread() -> Option<mpsc::Sender<Msg>> {
    let mut guard = TX.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(tx) = guard.as_ref() {
        return Some(tx.clone());
    }
    let owner_mutex = try_claim_owner_mutex()?;
    let mutex_raw = owner_mutex.0 as usize;
    let (tx, rx) = mpsc::channel::<Msg>();
    let spawned = std::thread::Builder::new().name("rf-ext-glass".into()).spawn(move || {
        let _mutex_raw = mutex_raw;
        let mut cfg = ExtGlassConfig::default();
        let mut tracked: HashMap<isize, SavedWindow> = HashMap::new();
        loop {
            let msg = if cfg.mode == ExtGlassMode::Off {
                match rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => break,
                }
            } else {
                match rx.recv_timeout(Duration::from_millis(600)) {
                    Ok(m) => Some(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            };
            if let Some(m) = msg {
                match m {
                    Msg::Config(next) => {
                        cfg = next;
                        if cfg.mode == ExtGlassMode::Off {
                            restore_all(&mut tracked);
                            continue;
                        }
                    }
                    Msg::Shutdown => {
                        restore_all(&mut tracked);
                        break;
                    }
                }
            }
            if cfg.mode != ExtGlassMode::Off {
                let eligible = collect_eligible_windows(&cfg);
                let live_set: std::collections::HashSet<isize> = eligible.iter().map(|h| h.0 as isize).collect();
                let stale: Vec<isize> = tracked.keys().copied().filter(|k| !live_set.contains(k)).collect();
                for k in stale {
                    if let Some(saved) = tracked.remove(&k) {
                        restore_window(HWND(k as *mut c_void), saved);
                    }
                }
                for hwnd in eligible {
                    apply_to_window(hwnd, &cfg, &mut tracked);
                }
            }
        }
        let _ = unsafe { CloseHandle(windows::Win32::Foundation::HANDLE(_mutex_raw as *mut c_void)) };
    });
    if spawned.is_err() {
        unsafe { let _ = CloseHandle(owner_mutex); };
        return None;
    }
    *guard = Some(tx.clone());
    Some(tx)
}

/// Updates the system-wide external window glass configuration.
pub fn set_config(cfg: ExtGlassConfig) {
    if cfg.mode == ExtGlassMode::Off && TX.lock().unwrap_or_else(|p| p.into_inner()).is_none() {
        return;
    }
    if let Some(tx) = ensure_thread() {
        let _ = tx.send(Msg::Config(cfg));
    }
}

/// Restores all external windows touched by this process and stops the controller thread.
pub fn shutdown() {
    if let Some(tx) = TX.lock().unwrap_or_else(|p| p.into_inner()).take() {
        let _ = tx.send(Msg::Shutdown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_shell_overlay_and_own_classes() {
        assert!(should_skip_class("Shell_TrayWnd"));
        assert!(should_skip_class("Progman"));
        assert!(!should_skip_class("Notepad"));
        assert!(!should_skip_class("ApplicationFrameWindow"));
    }

    #[test]
    fn skips_rustyfiles_and_user_excluded_exes() {
        let ex = vec!["Valorant.exe".into(), "obs64.exe".into()];
        assert!(should_skip_exe("rustyfiles.exe", &ex));
        assert!(should_skip_exe("RustyFiles-ShellGuard.exe", &ex));
        assert!(should_skip_exe("valorant.exe", &ex));
        assert!(!should_skip_exe("notepad.exe", &ex));
    }

    #[test]
    fn detects_fullscreen_window_covering_monitor() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(is_fullscreen_rect(mon, mon));
        assert!(!is_fullscreen_rect(RECT { left: 100, top: 100, right: 900, bottom: 700 }, mon));
    }
}
