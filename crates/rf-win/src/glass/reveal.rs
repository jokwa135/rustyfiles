//! Cross-process HyperGlass freeze-and-reveal handshake for screen snips on Windows 10 (`CaptureMode::Affinity`).
//!
//! When Windows.Graphics.Capture `SetWindowExclusionList` is unavailable (Windows 10), HyperGlass uses DXGI Desktop Duplication with
//! `WDA_EXCLUDEFROMCAPTURE`, which hides glass windows (and registered popups) from every screen capture, including our own snip tool.
//! Before `BitBlt` captures the screen, [`reveal_for_capture`] asks every active affinity glass engine process to temporarily freeze on
//! its last presented swap-chain frame and clear `WDA_EXCLUDEFROMCAPTURE` (`WDA_NONE`), waits until all have acknowledged and DWM has
//! composited the revealed frames, and restores `WDA_EXCLUDEFROMCAPTURE` (and resets monitor duplication) as soon as [`RevealGuard`] drops.

use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcessId, INFINITE, OpenEventW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, ReleaseMutex, ResetEvent, SetEvent, SYNCHRONIZATION_SYNCHRONIZE, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
};
use windows::core::{PCWSTR, PWSTR, w};

const REVEAL_EVENT: &str = "Local\\rustyfiles.glass.reveal.v1";
const REVEAL_LOCK: &str = "Local\\rustyfiles.glass.reveal.lock.v1";
const MAXIMUM_WAIT_OBJECTS: usize = 64;
pub(super) const EXTERNAL_REVEAL_HOLD: Duration = Duration::from_millis(750);

/// Whether the process executable basename belongs to a screenshot or snipping tool that we should temporarily reveal to.
pub(super) fn is_snip_process_name(exe_name: &str) -> bool {
    matches!(
        exe_name.to_ascii_lowercase().as_str(),
        "snippingtool.exe"
            | "screensketch.exe"
            | "screenclippinghost.exe"
            | "sharex.exe"
            | "greenshot.exe"
            | "lightshot.exe"
            | "snipaste.exe"
            | "flameshot.exe"
    )
}

/// Whether the window class belongs to Windows Snipping Tool or Screen Clipping overlays.
pub(super) fn is_snip_window_class(class: &str) -> bool {
    matches!(
        class.to_ascii_lowercase().as_str(),
        "microsoft-windows-snippertoolbar"
            | "microsoft-windows-tablet-snippertoolbar"
            | "microsoft-windows-snippercaptureform"
            | "microsoft-windows-tablet-snippercaptureform"
            | "microsoft-windows-snippereditor"
            | "microsoft-windows-tablet-snippereditor"
            | "screenclippinghost"
    )
}

/// Pure state transition for external-snip capture reveal with a brief hold grace window after the tool closes or loses focus.
pub(super) fn external_reveal_step(
    currently_revealed: bool,
    hold_until: Option<Instant>,
    snip_active: bool,
    now: Instant,
    hold: Duration,
) -> (bool, Option<Instant>) {
    if snip_active {
        (true, Some(now + hold))
    } else if currently_revealed && hold_until.is_some_and(|t| now < t) {
        (true, hold_until)
    } else {
        (false, None)
    }
}

fn window_class_name(hwnd: HWND) -> Option<String> {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    (n > 0).then(|| String::from_utf16_lossy(&buf[..n as usize]))
}

fn process_basename(hwnd: HWND) -> Option<String> {
    let mut pid = 0u32;
    unsafe {
        if GetWindowThreadProcessId(hwnd, Some(&mut pid)) == 0 || pid == 0 {
            return None;
        }
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 260];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(proc, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(proc);
        if !ok || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        Some(path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string())
    }
}

fn is_visible_non_iconic_class(class: PCWSTR) -> bool {
    let Ok(h) = (unsafe { FindWindowW(class, PCWSTR::null()) }) else {
        return false;
    };
    !h.is_invalid() && unsafe { IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() }
}

/// Whether Windows Snipping Tool, Snip & Sketch (`ScreenClippingHost` / `ScreenSketch`), or another recognized screenshot tool is
/// actively taking or focusing a capture right now.
pub(super) fn is_external_snip_active() -> bool {
    let fg = unsafe { GetForegroundWindow() };
    if !fg.is_invalid() {
        if window_class_name(fg).is_some_and(|c| is_snip_window_class(&c)) {
            return true;
        }
        if let Some(exe) = process_basename(fg) {
            if is_snip_process_name(&exe) {
                return true;
            }
            if exe.eq_ignore_ascii_case("ApplicationFrameHost.exe")
                && let Ok(child) = unsafe { FindWindowExW(Some(fg), None, w!("Windows.UI.Core.CoreWindow"), PCWSTR::null()) }
                && !child.is_invalid()
                && process_basename(child).is_some_and(|c| is_snip_process_name(&c))
            {
                return true;
            }
        }
    }
    // Also detect Windows 10 Snipping Tool's capture/toolbar windows directly when active alongside another foreground window (never the
    // background SnipperEditor window, so leaving the editor open lets live glass resume).
    is_visible_non_iconic_class(w!("Microsoft-Windows-SnipperToolbar"))
        || is_visible_non_iconic_class(w!("Microsoft-Windows-Tablet-SnipperToolbar"))
        || is_visible_non_iconic_class(w!("Microsoft-Windows-SnipperCaptureForm"))
        || is_visible_non_iconic_class(w!("Microsoft-Windows-Tablet-SnipperCaptureForm"))
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn ack_event_name(pid: u32) -> Vec<u16> {
    wide_z(&format!("Local\\rustyfiles.glass.revealed.v1.{pid}"))
}

#[derive(Clone, Copy)]
struct RawHandle(isize);

// SAFETY: Win32 kernel event/mutex handles may be waited on, signaled, or closed from another thread while valid.
unsafe impl Send for RawHandle {}
unsafe impl Sync for RawHandle {}

impl RawHandle {
    fn from_handle(h: HANDLE) -> Self {
        Self(h.0 as isize)
    }

    fn as_handle(self) -> HANDLE {
        HANDLE(self.0 as *mut c_void)
    }

    fn close(self) {
        if self.0 != 0 {
            unsafe {
                let _ = CloseHandle(self.as_handle());
            }
        }
    }
}

/// Engine-side state while `CaptureMode::Affinity` is active.
///
/// A lightweight watcher thread blocks on `REVEAL_EVENT` so a glass engine parked in `Idle` or `AcquireNextFrame` wakes immediately when
/// a snip starts.
pub(super) struct AffinityReveal {
    reveal: RawHandle,
    ack: RawHandle,
    stop: RawHandle,
    resumed: RawHandle,
    watcher: Option<std::thread::JoinHandle<()>>,
}

impl AffinityReveal {
    pub(super) fn start() -> Option<Self> {
        let reveal_name = wide_z(REVEAL_EVENT);
        let ack_name = ack_event_name(unsafe { GetCurrentProcessId() });
        Self::start_with_names(&reveal_name, &ack_name, true)
    }

    fn start_with_names(reveal_name: &[u16], ack_name: &[u16], wake_engine: bool) -> Option<Self> {
        let reveal = match unsafe { CreateEventW(None, true, false, PCWSTR(reveal_name.as_ptr())) } {
            Ok(h) => RawHandle::from_handle(h),
            Err(e) => {
                log::warn!("glass: cannot create reveal event: {e}");
                return None;
            }
        };
        let ack = match unsafe { CreateEventW(None, true, false, PCWSTR(ack_name.as_ptr())) } {
            Ok(h) => RawHandle::from_handle(h),
            Err(e) => {
                log::warn!("glass: cannot create reveal ack event: {e}");
                reveal.close();
                return None;
            }
        };
        let stop = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(h) => RawHandle::from_handle(h),
            Err(e) => {
                log::warn!("glass: cannot create reveal stop event: {e}");
                ack.close();
                reveal.close();
                return None;
            }
        };
        let resumed = match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
            Ok(h) => RawHandle::from_handle(h),
            Err(e) => {
                log::warn!("glass: cannot create reveal resumed event: {e}");
                stop.close();
                ack.close();
                reveal.close();
                return None;
            }
        };

        let watcher = std::thread::Builder::new()
            .name("rf-glass-reveal-watch".into())
            .spawn(move || {
                let wait_req = [stop.as_handle(), reveal.as_handle()];
                let wait_resume = [stop.as_handle(), resumed.as_handle()];
                loop {
                    let r = unsafe { WaitForMultipleObjects(&wait_req, false, INFINITE) };
                    if r == WAIT_OBJECT_0 || r.0 != WAIT_OBJECT_0.0 + 1 {
                        break;
                    }
                    if wake_engine {
                        super::send_if_running(super::Cmd::RevealWake);
                    }
                    let done = unsafe { WaitForMultipleObjects(&wait_resume, false, 2000) };
                    if done == WAIT_OBJECT_0 {
                        break;
                    }
                    if unsafe { WaitForSingleObject(reveal.as_handle(), 0) } == WAIT_OBJECT_0 {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            })
            .ok()?;

        Some(Self { reveal, ack, stop, resumed, watcher: Some(watcher) })
    }

    pub(super) fn is_requested(&self) -> bool {
        unsafe { WaitForSingleObject(self.reveal.as_handle(), 0) == WAIT_OBJECT_0 }
    }

    pub(super) fn set_acknowledged(&self, on: bool) {
        unsafe {
            let _ = if on { SetEvent(self.ack.as_handle()) } else { ResetEvent(self.ack.as_handle()) };
        }
    }

    pub(super) fn force_clear_request(&self) {
        unsafe {
            let _ = ResetEvent(self.reveal.as_handle());
        }
    }

    pub(super) fn notify_resumed(&self) {
        unsafe {
            let _ = SetEvent(self.resumed.as_handle());
        }
    }
}

impl Drop for AffinityReveal {
    fn drop(&mut self) {
        unsafe {
            let _ = SetEvent(self.stop.as_handle());
        }
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        unsafe {
            let _ = ResetEvent(self.ack.as_handle());
        }
        self.resumed.close();
        self.stop.close();
        self.ack.close();
        self.reveal.close();
    }
}

/// Guard returned by [`reveal_for_capture`]. Dropping it ends the reveal and lets every glass engine restore `WDA_EXCLUDEFROMCAPTURE`.
pub struct RevealGuard {
    reveal: Option<RawHandle>,
    mutex: Option<RawHandle>,
}

impl RevealGuard {
    fn noop() -> Self {
        Self { reveal: None, mutex: None }
    }
}

impl Drop for RevealGuard {
    fn drop(&mut self) {
        if let Some(reveal) = self.reveal.take() {
            unsafe {
                let _ = ResetEvent(reveal.as_handle());
            }
            reveal.close();
        }
        if let Some(mutex) = self.mutex.take() {
            unsafe {
                let _ = ReleaseMutex(mutex.as_handle());
            }
            mutex.close();
        }
    }
}

fn open_ack_handles(pids: impl IntoIterator<Item = u32>) -> Vec<RawHandle> {
    let mut out = Vec::new();
    for pid in pids {
        if out.len() >= MAXIMUM_WAIT_OBJECTS {
            break;
        }
        let name = ack_event_name(pid);
        if let Ok(h) = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) } {
            out.push(RawHandle::from_handle(h));
        }
    }
    out
}

fn close_handles(handles: Vec<RawHandle>) {
    for h in handles {
        h.close();
    }
}

/// Temporarily freezes all active `CaptureMode::Affinity` HyperGlass windows across Rustyfiles processes and lifts
/// `WDA_EXCLUDEFROMCAPTURE` until the returned guard is dropped.
///
/// Returns an immediate no-op guard on Windows 11 `CaptureMode::Session` or when no affinity glass windows exist.
pub fn reveal_for_capture() -> RevealGuard {
    let initial_pids = super::crossproc::marked_pids();
    if initial_pids.is_empty() {
        return RevealGuard::noop();
    }
    let probe = open_ack_handles(initial_pids);
    let any_affinity = !probe.is_empty();
    close_handles(probe);
    if !any_affinity {
        return RevealGuard::noop();
    }

    let lock_name = wide_z(REVEAL_LOCK);
    let Ok(mutex_h) = (unsafe { CreateMutexW(None, false, PCWSTR(lock_name.as_ptr())) }) else {
        return RevealGuard::noop();
    };
    let mutex = RawHandle::from_handle(mutex_h);
    let lock_wait = unsafe { WaitForSingleObject(mutex.as_handle(), 1500) };
    if lock_wait != WAIT_OBJECT_0 && lock_wait != WAIT_ABANDONED {
        mutex.close();
        return RevealGuard::noop();
    }

    let ack_handles = open_ack_handles(super::crossproc::marked_pids());
    if ack_handles.is_empty() {
        unsafe {
            let _ = ReleaseMutex(mutex.as_handle());
        }
        mutex.close();
        return RevealGuard::noop();
    }

    // Ensure no ack handle is still signaled from an immediately preceding capture before signaling the next request.
    let settle_start = Instant::now();
    while settle_start.elapsed() < Duration::from_millis(100) {
        let still_set = ack_handles.iter().any(|h| unsafe { WaitForSingleObject(h.as_handle(), 0) == WAIT_OBJECT_0 });
        if !still_set {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let reveal_name = wide_z(REVEAL_EVENT);
    let Ok(reveal_h) = (unsafe { CreateEventW(None, true, false, PCWSTR(reveal_name.as_ptr())) }) else {
        close_handles(ack_handles);
        unsafe {
            let _ = ReleaseMutex(mutex.as_handle());
        }
        mutex.close();
        return RevealGuard::noop();
    };
    let reveal = RawHandle::from_handle(reveal_h);
    if unsafe { SetEvent(reveal.as_handle()) }.is_err() {
        close_handles(ack_handles);
        reveal.close();
        unsafe {
            let _ = ReleaseMutex(mutex.as_handle());
        }
        mutex.close();
        return RevealGuard::noop();
    }
    super::send_if_running(super::Cmd::RevealWake);

    let raw_acks: Vec<HANDLE> = ack_handles.iter().map(|h| h.as_handle()).collect();
    let _ = unsafe { WaitForMultipleObjects(&raw_acks, true, 250) };
    close_handles(ack_handles);

    unsafe {
        let _ = DwmFlush();
        let _ = DwmFlush();
    }

    RevealGuard { reveal: Some(reveal), mutex: Some(mutex) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_acknowledges_and_resumes() {
        let pid = unsafe { GetCurrentProcessId() };
        let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(1);
        let reveal_str = format!("Local\\rustyfiles.glass.test.reveal.{pid}.{suffix}");
        let ack_str = format!("Local\\rustyfiles.glass.test.ack.{pid}.{suffix}");
        let reveal_name = wide_z(&reveal_str);
        let ack_name = wide_z(&ack_str);

        let state = AffinityReveal::start_with_names(&reveal_name, &ack_name, false).expect("start affinity reveal");
        assert!(!state.is_requested());

        let req = RawHandle::from_handle(unsafe { CreateEventW(None, true, false, PCWSTR(reveal_name.as_ptr())) }.expect("reveal event"));
        let ack = RawHandle::from_handle(unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(ack_name.as_ptr())) }.expect("ack event"));

        unsafe { SetEvent(req.as_handle()) }.expect("signal reveal");
        assert!(state.is_requested());

        state.set_acknowledged(true);
        assert_eq!(unsafe { WaitForSingleObject(ack.as_handle(), 100) }, WAIT_OBJECT_0);

        unsafe { ResetEvent(req.as_handle()) }.expect("reset reveal");
        assert!(!state.is_requested());

        state.set_acknowledged(false);
        state.notify_resumed();
        assert_ne!(unsafe { WaitForSingleObject(ack.as_handle(), 0) }, WAIT_OBJECT_0);

        ack.close();
        req.close();
    }

    #[test]
    fn reveal_for_capture_completes_without_blocking() {
        let guard = reveal_for_capture();
        drop(guard);
    }

    #[test]
    fn snip_process_and_class_matchers_cover_windows_tools() {
        assert!(is_snip_process_name("SnippingTool.exe"));
        assert!(is_snip_process_name("ScreenSketch.exe"));
        assert!(is_snip_process_name("ScreenClippingHost.exe"));
        assert!(is_snip_process_name("ShareX.exe"));
        assert!(!is_snip_process_name("explorer.exe"));

        assert!(is_snip_window_class("Microsoft-Windows-SnipperToolbar"));
        assert!(is_snip_window_class("Microsoft-Windows-Tablet-SnipperCaptureForm"));
        assert!(is_snip_window_class("ScreenClippingHost"));
        assert!(!is_snip_window_class("CabinetWClass"));
    }

    #[test]
    fn external_reveal_step_holds_briefly_and_expires() {
        let t0 = Instant::now();
        let hold = Duration::from_millis(750);

        // Becomes active and refreshes hold deadline.
        let (rev, until) = external_reveal_step(false, None, true, t0, hold);
        assert!(rev);
        assert_eq!(until, Some(t0 + hold));

        // Stays revealed while within grace window even after active check turns false.
        let (rev, until) = external_reveal_step(true, until, false, t0 + Duration::from_millis(300), hold);
        assert!(rev);
        assert_eq!(until, Some(t0 + hold));

        // Restores once hold deadline elapses.
        let (rev, until) = external_reveal_step(true, until, false, t0 + hold, hold);
        assert!(!rev);
        assert_eq!(until, None);
    }
}
