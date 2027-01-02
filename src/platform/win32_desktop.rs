use anyhow::{Context, Result, bail};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, Win32WindowHandle, WindowHandle, WindowsDisplayHandle,
};
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::num::NonZeroIsize;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{
    COLORREF, CloseHandle, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, STILL_ACTIVE,
    WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, InvalidateRect, MONITORINFO,
    MONITORINFOEXW, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW,
    RedrawWindow, ScreenToClient,
};
use windows::Win32::System::Console::{
    FreeConsole, GetConsoleProcessList, GetConsoleWindow, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetStdHandle,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::{
    EmptyWorkingSet, GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{
    GR_GDIOBJECTS, GR_USEROBJECTS, GetCurrentProcess, GetCurrentThreadId, GetExitCodeProcess,
    GetGuiResources, GetProcessHandleCount, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    ProcessExtensionPointDisablePolicy, SetProcessMitigationPolicy,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EnumWindows, FindWindowExW, FindWindowW, GW_HWNDNEXT, GWL_EXSTYLE, GWL_STYLE, GetClientRect,
    GetCursorPos, GetParent, GetSystemMetrics, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextW, HWND_BOTTOM, IsIconic, IsWindow, IsWindowVisible, LWA_ALPHA, MSG, PM_REMOVE,
    PeekMessageW, RegisterClassExW, RegisterWindowMessageW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SMTO_NORMAL, SPI_GETDESKWALLPAPER, SPI_SETDESKWALLPAPER,
    SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNOACTIVATE,
    SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSENDCHANGING, SWP_NOSIZE, SWP_SHOWWINDOW,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendMessageTimeoutW, SetForegroundWindow,
    SetLayeredWindowAttributes, SetParent, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
    WINDOWPOS, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_WINDOWPOSCHANGING, WNDCLASSEXW,
    WS_CHILD, WS_CLIPSIBLINGS, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW,
    WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
};
use windows::core::{BOOL, PCWSTR, w};

const WINDOW_CLASS_NAME: PCWSTR = w!("OurWallpaperSurfaceHost");
const SHELL_LISTENER_CLASS_NAME: PCWSTR = w!("OurWallpaperShellListener");
const WM_SPAWN_WORKERW: u32 = 0x052C;

static CLASS_REGISTERED: OnceLock<bool> = OnceLock::new();
static SHELL_CLASS_REGISTERED: OnceLock<bool> = OnceLock::new();
static TASKBAR_CREATED_MSG: OnceLock<u32> = OnceLock::new();
static DESKTOP_REATTACH_SIGNAL: AtomicBool = AtomicBool::new(false);
static TRACKED_WINDOWS: Mutex<Vec<isize>> = Mutex::new(Vec::new());
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static CLEANED_UP: AtomicBool = AtomicBool::new(false);
static MAIN_THREAD_ID: AtomicU32 = AtomicU32::new(0);
/// Set while OurWallpaper itself intentionally calls `ShowWindow`/`SetWindowPos`/`DestroyWindow`
/// so `WM_WINDOWPOSCHANGING` allows our own visibility transitions while blocking external shell
/// reshuffles from unexpectedly hiding `OurWallpaperSurfaceHost`.
static ALLOW_INTERNAL_HIDE: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesktopAttachMode {
    /// Windows 11 24H2+ raised desktop: SHELLDLL_DefView remains a direct child of Progman,
    /// with a layered/child WorkerW hosted behind SHELLDLL_DefView inside Progman.
    Win11RaisedDesktop24H2,
    /// Classic Windows 10 / Windows 11 (<= 23H2): SHELLDLL_DefView moves into a top-level WorkerW,
    /// and wallpaper attaches to the sibling WorkerW immediately after it.
    ClassicWorkerW,
    /// Fallback attachment directly inside Progman at HWND_BOTTOM.
    ProgmanFallback,
}

impl DesktopAttachMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Win11RaisedDesktop24H2 => "Windows 11 24H2+ Raised Desktop (Progman -> WorkerW)",
            Self::ClassicWorkerW => "Classic Win10/Win11 WorkerW",
            Self::ProgmanFallback => "Progman Direct Fallback",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorDesc {
    /// Monitor interface path, independent of enumeration order and primary status.
    #[serde(default)]
    pub interface_id: String,
    pub device_name: String,
    pub index: usize,
    pub is_primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct VirtualDesktopRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct DesktopHost {
    pub parent_hwnd: HWND,
    pub progman_hwnd: HWND,
    pub defview_hwnd: Option<HWND>,
    pub mode: DesktopAttachMode,
    pub parent_is_layered: bool,
}

/// Explorer replaces its child WorkerW on every display mode change, for example when a game enters
/// or leaves exclusive fullscreen, and destroys our surfaces with it. Progman survives. Once raised
/// it has no redirection bitmap that could paint over its children, so our surfaces can sit there.
fn progman_hosts_surfaces(progman_ex: u32) -> bool {
    progman_ex & WS_EX_NOREDIRECTIONBITMAP.0 != 0
}

/// The raised Progman that hosts our surfaces directly, or 0.
static WATCHED_PROGMAN: AtomicIsize = AtomicIsize::new(0);

/// Explorer stacks each replacement WorkerW in front of our surfaces, showing the static wallpaper.
/// React to its window events instead of waiting for the daemon's one-second placement check.
fn clear_watched_progman(raw: isize) {
    let _ = WATCHED_PROGMAN.compare_exchange(raw, 0, Ordering::AcqRel, Ordering::Relaxed);
}

fn watch_shell_layers(progman: HWND) {
    use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent};
    use windows::Win32::UI::WindowsAndMessaging::{
        EVENT_OBJECT_CREATE, EVENT_OBJECT_REORDER, GetMessageW, GetWindowThreadProcessId, SetTimer,
        WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
    };
    let raw = progman.0 as isize;
    if WATCHED_PROGMAN.swap(raw, Ordering::AcqRel) == raw {
        return;
    }
    struct WatchResetGuard(isize);
    impl Drop for WatchResetGuard {
        fn drop(&mut self) {
            clear_watched_progman(self.0);
        }
    }
    let spawned = std::thread::Builder::new().name("shell-layers".into()).spawn(move || unsafe {
        let _reset_guard = WatchResetGuard(raw);
        let progman = HWND(raw as *mut c_void);
        let mut pid = 0;
        let tid = GetWindowThreadProcessId(progman, Some(&mut pid));
        if tid == 0 || pid == 0 {
            log::warn!("Desktop layer events unavailable (Progman pid/tid=0); relying on periodic placement check");
            return;
        }
        // Create, destroy, show, hide and reorder of the desktop thread only.
        let hook = SetWinEventHook(
            EVENT_OBJECT_CREATE, EVENT_OBJECT_REORDER, None, Some(shell_layer_event),
            pid, tid, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        if hook.is_invalid() {
            log::warn!("Desktop layer events unavailable; relying on the periodic placement check");
        } else {
            raise_over_shell_worker(progman);
            // The timer wakes the loop periodically so it exits promptly on shutdown or Explorer restart.
            SetTimer(None, 0, 5_000, None);
            let mut msg = MSG::default();
            while !shutdown_requested()
                && WATCHED_PROGMAN.load(Ordering::Acquire) == raw
                && IsWindow(Some(progman)).as_bool()
            {
                let mut cur_pid = 0;
                let cur_tid = GetWindowThreadProcessId(progman, Some(&mut cur_pid));
                if cur_tid != tid || cur_pid != pid {
                    break;
                }
                if GetMessageW(&mut msg, None, 0, 0).0 <= 0 {
                    break;
                }
                let _ = DispatchMessageW(&msg);
            }
            let _ = UnhookWinEvent(hook);
        }
    });
    if let Err(err) = spawned {
        clear_watched_progman(raw);
        log::warn!("Could not watch desktop layers: {err}");
    }
}

unsafe extern "system" fn shell_layer_event(
    _: windows::Win32::UI::Accessibility::HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32,
) {
    if shutdown_requested() {
        return;
    }
    let raw = WATCHED_PROGMAN.load(Ordering::Acquire);
    if raw != 0 {
        unsafe { raise_over_shell_worker(HWND(raw as *mut c_void)) }
    }
}

/// Move our surfaces back in front of Explorer's WorkerW, directly behind the desktop icons.
/// Moving the WorkerW instead would wait for Explorer, which is busy for 80-230 ms at that moment.
unsafe fn raise_over_shell_worker(progman: HWND) {
    use windows::Win32::UI::WindowsAndMessaging::SWP_ASYNCWINDOWPOS;
    unsafe {
        let child = |class| FindWindowExW(Some(progman), None, class, PCWSTR::null());
        let (Ok(worker), Ok(defview)) = (child(w!("WorkerW")), child(w!("SHELLDLL_DefView"))) else {
            return;
        };
        // Copied so the lock is never held across a call into Explorer.
        let ours = TRACKED_WINDOWS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for hwnd in ours.into_iter().map(|h| HWND(h as *mut c_void)) {
            if is_hwnd_behind_sibling(worker, hwnd) {
                // Async Z-order move avoids cross-thread SendMessage deadlock if the daemon
                // thread is momentarily blocked in a GPU/DXGI call during fullscreen transition.
                let _ = SetWindowPos(
                    hwnd, Some(defview), 0, 0, 0, 0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOSENDCHANGING | SWP_ASYNCWINDOWPOS,
                );
            }
        }
    }
}

// Explorer sometimes publishes its child WorkerW after the initial Progman
// fallback has already produced a valid surface. Alive HWNDs alone miss this.
fn layer_became_available(on_progman: bool, has_defview: bool, has_worker: bool) -> bool {
    on_progman && has_defview && has_worker
}

impl DesktopHost {
    pub fn has_new_shell_layer(&self) -> bool {
        if self.parent_hwnd != self.progman_hwnd {
            return false;
        }
        unsafe {
            // Attached here on purpose: a WorkerW coming or going does not affect our surfaces.
            if WATCHED_PROGMAN.load(Ordering::Acquire) == self.progman_hwnd.0 as isize {
                return false;
            }
            let child = |class| FindWindowExW(Some(self.progman_hwnd), None, class, PCWSTR::null()).is_ok();
            layer_became_available(true, child(w!("SHELLDLL_DefView")), child(w!("WorkerW")))
                || (self.mode == DesktopAttachMode::ProgmanFallback
                    && FindWindowExW(None, None, w!("WorkerW"), PCWSTR::null()).is_ok_and(|worker| {
                        FindWindowExW(Some(worker), None, w!("SHELLDLL_DefView"), PCWSTR::null()).is_ok()
                            && FindWindowExW(None, Some(worker), w!("WorkerW"), PCWSTR::null()).is_ok()
                    }))
        }
    }
}

/// Wrapper around a desktop-attached Win32 HWND implementing raw-window-handle 0.6
/// so `wgpu::Instance::create_surface` can bind directly with zero winit overhead.
pub struct WallpaperWindow {
    hwnd: HWND,
    hinstance: HINSTANCE,
    pub screen_x: i32,
    pub screen_y: i32,
    pub width: u32,
    pub height: u32,
}

// HWND is an OS handle safe to pass across threads as long as Win32 messages are pumped on creator thread.
unsafe impl Send for WallpaperWindow {}
unsafe impl Sync for WallpaperWindow {}

/// Pure decision helper verifying whether our desktop-attached wallpaper surface must be rebuilt
/// (e.g., Windows Explorer restarted, `Progman`/`WorkerW`/`DefView` changed, or monitors hot-plugged).
#[allow(clippy::too_many_arguments)]
pub fn needs_desktop_reattach(
    window_alive: bool,
    parent_alive: bool,
    progman_alive: bool,
    defview_alive: bool,
    parent_matches: bool,
    progman_matches: bool,
    monitors_changed: bool,
) -> bool {
    !(window_alive
        && parent_alive
        && progman_alive
        && defview_alive
        && parent_matches
        && progman_matches
        && !monitors_changed)
}

/// Canonical display topology fingerprint used to detect monitor hot-plug/unplug or resolution changes.
pub fn monitor_topology_signature(monitors: &[MonitorDesc]) -> Vec<(String, i32, i32, u32, u32, bool)> {
    monitors
        .iter()
        .map(|m| (format!("{}|{}", m.device_name, m.widget_id()), m.x, m.y, m.width, m.height, m.is_primary))
        .collect()
}

impl WallpaperWindow {
    /// Returns `true` if the underlying Win32 HWND is still valid.
    pub fn is_alive(&self) -> bool {
        unsafe { IsWindow(Some(self.hwnd)).as_bool() }
    }

    /// Show or hide this desktop-attached wallpaper surface cleanly without activating it.
    pub fn set_visible(&self, visible: bool) {
        unsafe {
            if IsWindow(Some(self.hwnd)).as_bool() {
                if !visible {
                    ALLOW_INTERNAL_HIDE.store(true, Ordering::SeqCst);
                }
                let _ = ShowWindow(
                    self.hwnd,
                    if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
                );
                if !visible {
                    ALLOW_INTERNAL_HIDE.store(false, Ordering::SeqCst);
                }
            }
        }
    }

    /// Query current client dimensions `(width, height)` for safe swapchain reconfiguration.
    pub fn current_client_size(&self) -> (u32, u32) {
        unsafe {
            let mut rc = RECT::default();
            if GetClientRect(self.hwnd, &mut rc).is_ok() {
                let w = (rc.right - rc.left).max(1) as u32;
                let h = (rc.bottom - rc.top).max(1) as u32;
                return (w, h);
            }
        }
        (self.width.max(1), self.height.max(1))
    }

    /// Verify the desktop host window hierarchy is alive (including `Progman`, `SHELLDLL_DefView`,
    /// parent `WorkerW`, and Explorer identity) and re-assert visibility & Z-order strictly behind icons.
    /// Returns `false` if Explorer restarted or our host changed and full re-attachment is required.
    pub fn ensure_visible_behind_icons(&self, host: &DesktopHost) -> bool {
        unsafe {
            let window_alive = IsWindow(Some(self.hwnd)).as_bool();
            let parent_alive = IsWindow(Some(host.parent_hwnd)).as_bool();
            let progman_alive = IsWindow(Some(host.progman_hwnd)).as_bool();
            let defview_alive = host
                .defview_hwnd
                .is_none_or(|dv| IsWindow(Some(dv)).as_bool());
            let parent_matches = GetParent(self.hwnd)
                .map(|p| p == host.parent_hwnd)
                .unwrap_or(false);
            let progman_matches = FindWindowW(w!("Progman"), PCWSTR::null())
                .map(|p| p == host.progman_hwnd)
                .unwrap_or(false);

            if needs_desktop_reattach(
                window_alive,
                parent_alive,
                progman_alive,
                defview_alive,
                parent_matches,
                progman_matches,
                false,
            ) {
                return false;
            }

            let mut origin = POINT {
                x: self.screen_x,
                y: self.screen_y,
            };
            let _ = ScreenToClient(host.parent_hwnd, &mut origin);

            // Detect genuine visibility, geometry, or Z-order drift BEFORE calling `SetWindowPos`,
            // avoiding unnecessary periodic DWM re-composition pulses while repairing any shell
            // reshuffle (Explorer redraw, Win+Shift+S, Alt+Tab, Win+D) immediately without hiding!
            let self_visible = IsWindowVisible(self.hwnd).as_bool();
            let parent_visible = IsWindowVisible(host.parent_hwnd).as_bool();
            let mut wr = RECT::default();
            let rect_matches = GetWindowRect(self.hwnd, &mut wr).is_ok()
                && wr.left == self.screen_x
                && wr.top == self.screen_y
                && (wr.right - wr.left) == self.width as i32
                && (wr.bottom - wr.top) == self.height as i32;

            let zorder_drifted = if matches!(
                host.mode,
                DesktopAttachMode::Win11RaisedDesktop24H2 | DesktopAttachMode::ProgmanFallback
            ) && let Some(defview) = host.defview_hwnd
            {
                if host.parent_hwnd == host.progman_hwnd {
                    // `self.hwnd` must sit strictly behind `SHELLDLL_DefView` inside `Progman`,
                    // and in front of the WorkerW that paints the static wallpaper.
                    !is_hwnd_behind_sibling(defview, self.hwnd)
                        || FindWindowExW(Some(host.progman_hwnd), None, w!("WorkerW"), PCWSTR::null())
                            .is_ok_and(|worker| is_hwnd_behind_sibling(worker, self.hwnd))
                } else {
                    // Child `WorkerW` must sit strictly behind `SHELLDLL_DefView` inside `Progman`!
                    !is_hwnd_behind_sibling(defview, host.parent_hwnd)
                }
            } else {
                false
            };

            if self_visible && parent_visible && rect_matches && !zorder_drifted {
                return true;
            }

            log::info!(
                "Restoring desktop surface {:?} placement (visible={}, parent_visible={}, rect_ok={}, zorder_drift={})",
                self.hwnd.0,
                self_visible,
                parent_visible,
                rect_matches,
                zorder_drifted
            );

            let insert_after = if host.parent_hwnd == host.progman_hwnd {
                host.defview_hwnd.unwrap_or(HWND_BOTTOM)
            } else {
                HWND_BOTTOM
            };

            let _ = SetWindowPos(
                self.hwnd,
                Some(insert_after),
                origin.x,
                origin.y,
                self.width as i32,
                self.height as i32,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);

            if host.mode == DesktopAttachMode::Win11RaisedDesktop24H2
                && host.parent_hwnd != host.progman_hwnd
                && let Some(defview) = host.defview_hwnd
            {
                let _ = SetWindowPos(
                    host.parent_hwnd,
                    Some(defview),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = ShowWindow(host.parent_hwnd, SW_SHOWNOACTIVATE);
            }

            true
        }
    }
}

impl HasWindowHandle for WallpaperWindow {
    fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
        let hwnd = NonZeroIsize::new(self.hwnd.0 as isize).ok_or(HandleError::Unavailable)?;
        let mut handle = Win32WindowHandle::new(hwnd);
        handle.hinstance = NonZeroIsize::new(self.hinstance.0 as isize);
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Win32(handle)) })
    }
}

impl HasDisplayHandle for WallpaperWindow {
    fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
        let handle = WindowsDisplayHandle::new();
        Ok(unsafe { DisplayHandle::borrow_raw(RawDisplayHandle::Windows(handle)) })
    }
}

impl Drop for WallpaperWindow {
    fn drop(&mut self) {
        let raw = self.hwnd.0 as isize;
        if raw != 0 {
            let mut list = TRACKED_WINDOWS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            list.retain(|&h| h != raw);
            drop(list);
            unsafe {
                if IsWindow(Some(self.hwnd)).as_bool() {
                    ALLOW_INTERNAL_HIDE.store(true, Ordering::SeqCst);
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                    let _ = DestroyWindow(self.hwnd);
                    ALLOW_INTERNAL_HIDE.store(false, Ordering::SeqCst);
                }
            }
        }
    }
}

/// Enable Per-Monitor DPI Awareness V2 before creating any windows or querying monitor bounds.
pub fn enable_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Keep third-party overlays (RivaTuner/RTSS and similar) out of the wallpaper and Studio.
///
/// RTSS injects through a global `SetWindowsHookEx` hook, which the extension point policy blocks
/// for this process only. Its Vulkan layer is separate and honours its own opt-out variable.
/// The policy also blocks legacy (non-TSF) IMEs. It cannot unload a DLL that is already present,
/// so call this first in `main`, before creating windows or threads. Best effort: a failure only
/// means overlays can still attach.
pub fn block_overlay_injection() {
    // PROCESS_MITIGATION_EXTENSION_POINT_DISABLE_POLICY, bit 0: DisableExtensionPoints.
    let flags: u32 = 1;
    unsafe {
        std::env::set_var("DISABLE_RTSS_LAYER", "1");
        let _ = SetProcessMitigationPolicy(
            ProcessExtensionPointDisablePolicy,
            (&raw const flags).cast(),
            size_of_val(&flags),
        );
    }
}

/// Detach an auto-created console window when launched by double-click or Windows Startup
/// (only if this process is the sole owner of the console; preserves parent terminal for CLI runs).
///
/// Critical Windows fix: After `FreeConsole()`, we MUST clear the PEB standard handles via
/// `SetStdHandle(..., NULL)`. Otherwise Windows leaves stale ConDrv handles in the PEB, which
/// causes two nasty bugs:
/// 1. `std::process::Command::spawn()` fails with `ERROR_NOT_SUPPORTED (os error 50)` when
///    attempting to duplicate inherited handles.
/// 2. Subsequent file opens (like `ourwallpaper.log`) can reuse the freed stderr handle index.
///
/// Returns `true` if the console was detached (so logging should not echo to stderr).
pub fn detach_console_if_owned() -> bool {
    unsafe {
        let console = GetConsoleWindow();
        if console.is_invalid() {
            return false;
        }
        let mut pids = [0u32; 4];
        let count = GetConsoleProcessList(&mut pids);
        if count == 1 {
            let _ = ShowWindow(console, SW_HIDE);
            let _ = FreeConsole();
            let null_handle = HANDLE::default();
            let _ = SetStdHandle(STD_INPUT_HANDLE, null_handle);
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, null_handle);
            let _ = SetStdHandle(STD_ERROR_HANDLE, null_handle);
            return true;
        }
        false
    }
}

/// Mark only the frame's own HWND, after eframe has presented its first frame.
const STUDIO_READY: PCWSTR = w!("OurWallpaper.Studio.FrameReady");

pub fn signal_studio_ready(frame: &eframe::Frame) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::SetPropW;
    let RawWindowHandle::Win32(win) = frame.window_handle()?.as_raw() else {
        bail!("Studio has no Win32 HWND");
    };
    let hwnd = HWND(win.hwnd.get() as *mut _);
    let pid = HANDLE(std::process::id() as usize as *mut _);
    unsafe { SetPropW(hwnd, STUDIO_READY, Some(pid))? };
    Ok(())
}

pub fn primary_work_area() -> ([i32; 4], u32) {
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI, GetDpiForSystem};
    unsafe {
        let monitor = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default()
        };
        let (mut x, mut y) = (0, 0);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_err() || x == 0 {
            x = GetDpiForSystem().max(96);
        }
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let r = info.rcWork;
            return ([r.left, r.top, r.right, r.bottom], x);
        }
        let (left, top, width, height) = primary_monitor_bounds();
        ([left, top, left + width as i32, top + height as i32], x)
    }
}

pub fn studio_window(title: &str, expected: Option<u32>) -> Option<HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{GetPropW, GetWindowThreadProcessId};
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    let mut after = None;
    unsafe {
        while let Ok(hwnd) = FindWindowExW(None, after, PCWSTR::null(), PCWSTR(wide.as_ptr())) {
            let mut owner = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut owner));
            if owner != 0 && expected.is_none_or(|pid| owner == pid)
                && GetPropW(hwnd, STUDIO_READY).0 as usize == owner as usize
            {
                return Some(hwnd);
            }
            after = Some(hwnd);
        }
    }
    None
}

/// Whether any part of this process's Studio window is on screen and not covered.
/// Call it off the UI thread, `WindowFromPoint` sends messages to windows of the calling thread.
pub fn studio_in_view(title: &str) -> bool {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, WindowFromPoint};
    let Some(hwnd) = studio_window(title, Some(std::process::id())) else { return false };
    let mut r = RECT::default();
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() || GetWindowRect(hwnd, &mut r).is_err() {
            return false;
        }
        (0..25).any(|i| {
            let at = |low: i32, high: i32, step: i32| low + (high - low) * (step * 2 + 1) / 10;
            let point = POINT { x: at(r.left, r.right, i % 5), y: at(r.top, r.bottom, i / 5) };
            GetAncestor(WindowFromPoint(point), GA_ROOT) == hwnd
        })
    }
}

/// Ask Studio to close as if the user had clicked X. Returns the owning process ID.
pub fn close_studio(hwnd: HWND) -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, PostMessageW, WM_CLOSE};
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)).ok()?;
    }
    (pid != 0).then_some(pid)
}

#[derive(Debug, PartialEq)]
pub enum StudioActivation {

    Focused,
    Notified,
    Unavailable,
}

pub fn request_studio_activation(title: &str) -> bool {
    studio_window(title, None)
        .is_some_and(|hwnd| activate_studio(hwnd) != StudioActivation::Unavailable)
}

pub fn activate_studio(hwnd: HWND) -> StudioActivation {
    use windows::Win32::Graphics::Gdi::{MonitorFromRect, MONITOR_DEFAULTTONULL};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, IsHungAppWindow, ShowWindowAsync, SWP_ASYNCWINDOWPOS, SWP_NOZORDER,
    };
    unsafe {
        if IsHungAppWindow(hwnd).as_bool() {
            return StudioActivation::Unavailable;
        }
        let mut restore_posted = false;
        if IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            let cmd = if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW };
            if !ShowWindowAsync(hwnd, cmd).as_bool() {
                return StudioActivation::Unavailable;
            }
            restore_posted = true;
            // ShowWindowAsync queues the restore on Studio's UI thread; poll briefly so
            // IsIconic/IsWindowVisible reflect the restored state before bounds checks.
            for _ in 0..10 {
                if IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(15));
                if !IsWindow(Some(hwnd)).as_bool() || IsHungAppWindow(hwnd).as_bool() {
                    return StudioActivation::Unavailable;
                }
            }
        }
        let mut r = RECT::default();
        if IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() {
            if GetWindowRect(hwnd, &mut r).is_err() {
                return StudioActivation::Unavailable;
            }
            if r.right <= r.left || r.bottom <= r.top ||
                MonitorFromRect(&r, MONITOR_DEFAULTTONULL).is_invalid()
            {
                let ([l, t, right, bottom], _) = primary_work_area();
                let width = (r.right - r.left).max(960).min(right - l);
                let height = (r.bottom - r.top).max(580).min(bottom - t);
                if SetWindowPos(hwnd, None, l, t, width, height,
                    SWP_ASYNCWINDOWPOS | SWP_NOZORDER | SWP_NOACTIVATE).is_err() {
                    return StudioActivation::Unavailable;
                }
            }
        } else if !restore_posted || !IsWindow(Some(hwnd)).as_bool() || IsHungAppWindow(hwnd).as_bool() {
            return StudioActivation::Unavailable;
        }
        if GetForegroundWindow() == hwnd || SetForegroundWindow(hwnd).as_bool() {
            return StudioActivation::Focused;
        }
        // Foreground lock is normal for background callers. Do not start a
        // second process, misreport focus, or try to bypass Windows policy.
        use windows::Win32::UI::WindowsAndMessaging::{FLASHWINFO, FLASHW_TRAY, FlashWindowEx};
        let _ = FlashWindowEx(&FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd, dwFlags: FLASHW_TRAY, uCount: 3, dwTimeout: 0,
        });
        log::info!("Windows declined Studio foreground, requested taskbar attention");
        StudioActivation::Notified
    }
}

/// Inspect a top-level window by exact title: returns `Some((hwnd_raw, is_visible, left, top, right, bottom))`.
pub fn inspect_window_by_title(title: &str) -> Option<(isize, bool, i32, i32, i32, i32)> {
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let hwnd = FindWindowW(PCWSTR::null(), PCWSTR(wide.as_ptr())).ok()?;
        if hwnd.is_invalid() {
            return None;
        }
        let visible = IsWindowVisible(hwnd).as_bool();
        let mut rc = RECT::default();
        GetWindowRect(hwnd, &mut rc).ok()?;
        Some((hwnd.0 as isize, visible, rc.left, rc.top, rc.right, rc.bottom))
    }
}

/// Return the primary monitor bounds `(x, y, width, height)` for centering UI windows on-screen.
pub fn primary_monitor_bounds() -> (i32, i32, u32, u32) {
    let monitors = enumerate_monitors();
    let primary = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first());
    if let Some(m) = primary {
        (m.x, m.y, m.width, m.height)
    } else {
        (0, 0, 1920, 1080)
    }
}

pub fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
}

pub fn request_shutdown() {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

unsafe extern "system" fn console_ctrl_handler(ctrl_type: u32) -> BOOL {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    // CTRL_CLOSE_EVENT (2), CTRL_LOGOFF_EVENT (5), CTRL_SHUTDOWN_EVENT (6):
    // Windows terminates the process as soon as this handler returns, so give the main daemon
    // loop a short window to finish destroying surfaces and restoring the native wallpaper.
    if matches!(ctrl_type, 2 | 5 | 6) {
        for _ in 0..100 {
            if CLEANED_UP.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
    BOOL(1)
}

/// Install Ctrl+C / console close handler and panic hook so desktop wallpaper is ALWAYS restored cleanly.
pub fn install_safety_hooks() {
    let tid = unsafe { GetCurrentThreadId() };
    MAIN_THREAD_ID.store(tid, Ordering::SeqCst);
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(console_ctrl_handler), true);
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("Daemon panic (PID={}): {info}\n{}", std::process::id(),
            std::backtrace::Backtrace::force_capture());
        let cur_tid = unsafe { GetCurrentThreadId() };
        let main_tid = MAIN_THREAD_ID.load(Ordering::SeqCst);
        if main_tid == 0 || cur_tid == main_tid {
            log::error!(
                "OurWallpaper main-thread panic detected: {info}. Cleaning up desktop windows..."
            );
            cleanup_desktop_and_restore_wallpaper();
        } else {
            log::error!(
                "OurWallpaper worker-thread panic detected (tid={cur_tid}): {info}"
            );
        }
        prev(info);
    }));
}

/// Destroy all tracked wallpaper windows and force Windows Explorer to repaint the native desktop wallpaper.
pub fn cleanup_desktop_and_restore_wallpaper() {
    if CLEANED_UP.swap(true, Ordering::SeqCst) {
        return;
    }

    let hwnds: Vec<isize> = {
        let mut list = TRACKED_WINDOWS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *list)
    };

    unsafe {
        ALLOW_INTERNAL_HIDE.store(true, Ordering::SeqCst);
        for raw in hwnds {
            if raw != 0 {
                let hwnd = HWND(raw as *mut c_void);
                if IsWindow(Some(hwnd)).as_bool() {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
        ALLOW_INTERNAL_HIDE.store(false, Ordering::SeqCst);
    }

    refresh_native_wallpaper();
}

/// Persist and apply a validated PNG image as the native Windows static desktop wallpaper
/// (`SPI_SETDESKWALLPAPER | SPIF_UPDATEINIFILE | SPIF_SENDCHANGE`) so Windows boot, lock-screen
/// unlock, and monitor wake show the current live wallpaper frame with zero old-wallpaper flash.
pub fn set_static_desktop_wallpaper(image_path: &std::path::Path) -> Result<()> {
    crate::config::validate_static_frame_path(image_path)?;
    let abs = std::fs::canonicalize(image_path).unwrap_or_else(|_| image_path.to_path_buf());
    // Strip Windows extended verbatim prefix (`\\?\`) because `SPI_SETDESKWALLPAPER` prefers standard Win32 paths.
    let raw = abs.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let mut wide: Vec<u16> = clean.encode_utf16().collect();
    wide.push(0);
    unsafe {
        SystemParametersInfoW(
            SPI_SETDESKWALLPAPER,
            0,
            Some(wide.as_mut_ptr() as *mut c_void),
            SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
        )
        .context("SystemParametersInfoW(SPI_SETDESKWALLPAPER) failed")?;
    }
    Ok(())
}

/// Refresh the native Windows desktop wallpaper via `SystemParametersInfoW` so no ghost frame remains.
pub fn refresh_native_wallpaper() {
    unsafe {
        let mut path_buf = [0u16; 520];
        let got_path = SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            path_buf.len() as u32,
            Some(path_buf.as_mut_ptr() as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok();

        let has_non_empty = got_path && path_buf[0] != 0;
        let param_ptr = if has_non_empty {
            Some(path_buf.as_mut_ptr() as *mut c_void)
        } else {
            None
        };

        let res = SystemParametersInfoW(SPI_SETDESKWALLPAPER, 0, param_ptr, SPIF_SENDCHANGE);
        if let Err(err) = res {
            log::debug!("SPI_SETDESKWALLPAPER returned warning: {err}");
        }

        if let Ok(progman) = FindWindowW(w!("Progman"), PCWSTR::null())
            && !progman.is_invalid()
        {
            let _ = InvalidateRect(Some(progman), None, true);
            let _ = RedrawWindow(
                Some(progman),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN | RDW_UPDATENOW,
            );
        }
    }
}

/// Query virtual desktop bounding box across all monitors.
pub fn virtual_desktop_rect() -> VirtualDesktopRect {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32;
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32;
        VirtualDesktopRect {
            x,
            y,
            width,
            height,
        }
    }
}

impl MonitorDesc {
    pub fn widget_id(&self) -> &str {
        if self.interface_id.is_empty() { &self.device_name } else { &self.interface_id }
    }
}

fn monitor_interface(name: &[u16]) -> String {
    use windows::Win32::Graphics::Gdi::{DISPLAY_DEVICEW, EnumDisplayDevicesW};
    const EDD_GET_DEVICE_INTERFACE_NAME: u32 = 1;
    let mut d = DISPLAY_DEVICEW {
        cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // MONITORINFOEXW.szDevice is a NUL-terminated GDI adapter name.
    if name.contains(&0) && unsafe {
        EnumDisplayDevicesW(windows::core::PCWSTR(name.as_ptr()), 0, &mut d, EDD_GET_DEVICE_INTERFACE_NAME)
    }.as_bool() {
        let end = d.DeviceID.iter().position(|&c| c == 0).unwrap_or(d.DeviceID.len());
        return String::from_utf16_lossy(&d.DeviceID[..end]).to_ascii_lowercase();
    }
    String::new()
}

/// Enumerate all active physical monitors using `EnumDisplayMonitors`.
pub fn enumerate_monitors() -> Vec<MonitorDesc> {
    struct EnumState {
        monitors: Vec<MonitorDesc>,
    }

    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        unsafe {
            let state = &mut *(lparam.0 as *mut EnumState);
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(hmon, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool()
            {
                let rc = info.monitorInfo.rcMonitor;
                let width = (rc.right - rc.left).max(1) as u32;
                let height = (rc.bottom - rc.top).max(1) as u32;
                let nul_pos = info
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(info.szDevice.len());
                let device_name = String::from_utf16_lossy(&info.szDevice[..nul_pos]);
                let is_primary = (info.monitorInfo.dwFlags & 1) != 0; // MONITORINFOF_PRIMARY
                let index = state.monitors.len();
                state.monitors.push(MonitorDesc {
                    interface_id: monitor_interface(&info.szDevice),
                    device_name,
                    index,
                    is_primary,
                    x: rc.left,
                    y: rc.top,
                    width,
                    height,
                });
            }
            BOOL(1)
        }
    }

    let mut state = EnumState {
        monitors: Vec::new(),
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM(&mut state as *mut EnumState as isize),
        );
    }

    if state.monitors.is_empty() {
        let vd = virtual_desktop_rect();
        state.monitors.push(MonitorDesc {
            interface_id: String::new(),
            device_name: r"\\.\DISPLAY1".to_string(),
            index: 0,
            is_primary: true,
            x: vd.x,
            y: vd.y,
            width: vd.width,
            height: vd.height,
        });
    } else {
        // Stable ordering: primary display first, then left-to-right, top-to-bottom.
        state.monitors.sort_by(|a, b| {
            b.is_primary
                .cmp(&a.is_primary)
                .then_with(|| a.x.cmp(&b.x))
                .then_with(|| a.y.cmp(&b.y))
        });
        for (idx, mon) in state.monitors.iter_mut().enumerate() {
            mon.index = idx;
        }
    }

    state.monitors
}

/// Locate the Windows desktop host window, supporting BOTH:
/// 1. Windows 11 24H2+ raised desktop (SHELLDLL_DefView inside Progman + child WorkerW behind it)
/// 2. Classic Windows 10 / Windows 11 (<= 23H2) WorkerW sibling behind SHELLDLL_DefView
pub fn discover_desktop_host() -> Result<DesktopHost> {
    unsafe {
        let progman = FindWindowW(w!("Progman"), PCWSTR::null())
            .context("Failed to locate Windows Progman desktop window")?;
        if progman.is_invalid() {
            bail!("Progman handle is invalid");
        }

        // Trigger Explorer to spawn the background WorkerW layer.
        // 0xD / 0x1 is required on Windows 11; fallback to 0 / 0 ensures classic Win10 behavior.
        let mut msg_result: usize = 0;
        let _ = SendMessageTimeoutW(
            progman,
            WM_SPAWN_WORKERW,
            WPARAM(0x0000_000D),
            LPARAM(0x0000_0001),
            SMTO_NORMAL,
            1000,
            Some(&mut msg_result),
        );

        let defview_in_progman =
            FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), PCWSTR::null()).ok();

        if let Some(defview) = defview_in_progman.filter(|h| !h.is_invalid()) {
            // Windows 11 24H2+ Raised Desktop architecture:
            // SHELLDLL_DefView remains a direct child of Progman, and Explorer creates a child
            // WorkerW inside Progman positioned behind SHELLDLL_DefView.
            let mut workerw_child =
                FindWindowExW(Some(progman), None, w!("WorkerW"), PCWSTR::null()).ok();

            if workerw_child.as_ref().is_none_or(|h| h.is_invalid()) {
                // Retry with fallback 0, 0 params if WorkerW child wasn't created on first ping.
                let _ = SendMessageTimeoutW(
                    progman,
                    WM_SPAWN_WORKERW,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_NORMAL,
                    1000,
                    Some(&mut msg_result),
                );
                workerw_child =
                    FindWindowExW(Some(progman), None, w!("WorkerW"), PCWSTR::null()).ok();
            }

            let progman_ex = GetWindowLongPtrW(progman, GWL_EXSTYLE) as u32;
            let progman_layered = (progman_ex & WS_EX_LAYERED.0) != 0;

            if let Some(workerw) = workerw_child.filter(|h| !h.is_invalid()) {
                let worker_ex = GetWindowLongPtrW(workerw, GWL_EXSTYLE) as u32;
                let worker_layered = (worker_ex & WS_EX_LAYERED.0) != 0;

                // Ensure the child WorkerW stays strictly behind SHELLDLL_DefView so desktop icons
                // remain crisp, visible, and fully clickable.
                let _ = SetWindowPos(
                    workerw,
                    Some(defview),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let _ = ShowWindow(workerw, SW_SHOWNOACTIVATE);

                log::info!(
                    "Detected Windows 11 24H2+ raised desktop: Progman={:?} (layered={}), DefView={:?}, ChildWorkerW={:?} (layered={})",
                    progman.0,
                    progman_layered,
                    defview.0,
                    workerw.0,
                    worker_layered
                );

                if progman_hosts_surfaces(progman_ex) {
                    watch_shell_layers(progman);
                    return Ok(DesktopHost {
                        parent_hwnd: progman,
                        progman_hwnd: progman,
                        defview_hwnd: Some(defview),
                        mode: DesktopAttachMode::Win11RaisedDesktop24H2,
                        parent_is_layered: progman_layered,
                    });
                }

                return Ok(DesktopHost {
                    parent_hwnd: workerw,
                    progman_hwnd: progman,
                    defview_hwnd: Some(defview),
                    mode: DesktopAttachMode::Win11RaisedDesktop24H2,
                    parent_is_layered: worker_layered || progman_layered,
                });
            }

            log::info!(
                "Detected Windows 11 24H2+ raised desktop (no child WorkerW yet): attaching behind DefView={:?} inside Progman={:?} (layered={})",
                defview.0,
                progman.0,
                progman_layered
            );

            if progman_hosts_surfaces(progman_ex) {
                watch_shell_layers(progman);
            }

            return Ok(DesktopHost {
                parent_hwnd: progman,
                progman_hwnd: progman,
                defview_hwnd: Some(defview),
                mode: DesktopAttachMode::Win11RaisedDesktop24H2,
                parent_is_layered: progman_layered,
            });
        }

        // Classic Windows 10 / Windows 11 (<= 23H2) layout:
        // Send fallback 0,0 as well to guarantee WorkerW sibling creation, then locate the
        // top-level WorkerW containing SHELLDLL_DefView and grab the WorkerW directly after it.
        let _ = SendMessageTimeoutW(
            progman,
            WM_SPAWN_WORKERW,
            WPARAM(0),
            LPARAM(0),
            SMTO_NORMAL,
            1000,
            Some(&mut msg_result),
        );

        struct SearchCtx {
            workerw: Option<HWND>,
            defview: Option<HWND>,
        }

        unsafe extern "system" fn find_worker_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            unsafe {
                let ctx = &mut *(lparam.0 as *mut SearchCtx);
                if let Ok(defview) =
                    FindWindowExW(Some(hwnd), None, w!("SHELLDLL_DefView"), PCWSTR::null())
                    && !defview.is_invalid()
                {
                    ctx.defview = Some(defview);
                    if let Ok(sibling) =
                        FindWindowExW(None, Some(hwnd), w!("WorkerW"), PCWSTR::null())
                        && !sibling.is_invalid()
                    {
                        ctx.workerw = Some(sibling);
                    }
                    return BOOL(0);
                }
                BOOL(1)
            }
        }

        let mut search = SearchCtx {
            workerw: None,
            defview: None,
        };
        let _ = EnumWindows(
            Some(find_worker_proc),
            LPARAM(&mut search as *mut SearchCtx as isize),
        );

        if let Some(workerw) = search.workerw {
            let worker_ex = GetWindowLongPtrW(workerw, GWL_EXSTYLE) as u32;
            let worker_layered = (worker_ex & WS_EX_LAYERED.0) != 0;
            let _ = ShowWindow(workerw, SW_SHOWNOACTIVATE);
            log::info!(
                "Detected Classic WorkerW desktop: WorkerW={:?} (layered={}), DefView={:?}",
                workerw.0,
                worker_layered,
                search.defview.map(|h| h.0)
            );
            return Ok(DesktopHost {
                parent_hwnd: workerw,
                progman_hwnd: progman,
                defview_hwnd: search.defview,
                mode: DesktopAttachMode::ClassicWorkerW,
                parent_is_layered: worker_layered,
            });
        }

        let progman_ex = GetWindowLongPtrW(progman, GWL_EXSTYLE) as u32;
        log::warn!(
            "Could not locate WorkerW; falling back to Progman={:?}",
            progman.0
        );
        Ok(DesktopHost {
            parent_hwnd: progman,
            progman_hwnd: progman,
            defview_hwnd: search.defview,
            mode: DesktopAttachMode::ProgmanFallback,
            parent_is_layered: (progman_ex & WS_EX_LAYERED.0) != 0,
        })
    }
}

/// Consume a real-time shell event signal (`WM_DISPLAYCHANGE`, `WM_DPICHANGED`, or `TaskbarCreated`)
/// requesting immediate monitor topology / desktop-host re-verification.
pub fn take_desktop_reattach_signal() -> bool {
    DESKTOP_REATTACH_SIGNAL.swap(false, Ordering::AcqRel)
}

fn taskbar_created_msg() -> u32 {
    *TASKBAR_CREATED_MSG.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

/// Hidden top-level (`WS_POPUP`) listener window so Windows shell broadcasts (`WM_DISPLAYCHANGE`,
/// `WM_DPICHANGED`, and `TaskbarCreated`) are reliably delivered to the daemon process.
/// Child windows parented under `WorkerW` do not reliably receive top-level broadcasts.
pub struct ShellEventListener {
    hwnd: HWND,
    session_events: bool,
    display_events: Option<windows::Win32::System::Power::HPOWERNOTIFY>,
}

impl ShellEventListener {
    pub fn new() -> Result<Self> {
        unsafe {
            let hmodule = GetModuleHandleW(None).context("GetModuleHandleW failed")?;
            let hinstance = HINSTANCE(hmodule.0);
            // Prime registered TaskbarCreated message before window creation.
            let tb_msg = taskbar_created_msg();
            SHELL_CLASS_REGISTERED.get_or_init(|| {
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(shell_listener_wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: SHELL_LISTENER_CLASS_NAME,
                    ..Default::default()
                };
                let _ = RegisterClassExW(&wc);
                true
            });
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                SHELL_LISTENER_CLASS_NAME,
                w!("OurWallpaper Shell Listener"),
                WS_POPUP,
                -32000,
                -32000,
                0,
                0,
                None,
                None,
                Some(hinstance),
                None,
            )
            .context("CreateWindowExW failed for shell event listener")?;
            if tb_msg != 0 {
                use windows::Win32::UI::WindowsAndMessaging::{
                    ChangeWindowMessageFilterEx, MSGFLT_ALLOW,
                };
                let _ = ChangeWindowMessageFilterEx(hwnd, tb_msg, MSGFLT_ALLOW, None);
            }
            use windows::Win32::System::{RemoteDesktop::*, Power::RegisterPowerSettingNotification,
                SystemServices::GUID_SESSION_DISPLAY_STATUS};
            let session_events = WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION).is_ok();
            if !session_events { log::warn!("Session notifications unavailable, polling WTS"); }
            LOCKED.store(session_locked().unwrap_or(false), Ordering::Release);
            let display_events = RegisterPowerSettingNotification(
                windows::Win32::Foundation::HANDLE(hwnd.0), &GUID_SESSION_DISPLAY_STATUS,
                windows::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_WINDOW_HANDLE,
            ).map_err(|err| log::warn!("Display power notification unavailable: {err}")).ok();
            Ok(Self { hwnd, session_events, display_events })
        }
    }

    pub fn refresh_session(&mut self) {
        if !self.session_events {
            use windows::Win32::System::RemoteDesktop::*;
            self.session_events = unsafe { WTSRegisterSessionNotification(self.hwnd, NOTIFY_FOR_THIS_SESSION) }.is_ok();
            if let Some(locked) = session_locked() {
                LOCKED.store(locked, Ordering::Release);
            }
        }
    }
}

fn session_locked() -> Option<bool> {
    use windows::Win32::System::RemoteDesktop::*;
    unsafe {
        let mut data = windows::core::PWSTR::null();
        let mut size = 0;
        WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSSessionInfoEx, &mut data, &mut size).ok()?;
        if data.is_null() { return None; }
        let result = if size as usize >= std::mem::size_of::<WTSINFOEXW>() {
            let info = data.0.cast::<WTSINFOEXW>().read_unaligned();
            if info.Level == 1 {
                Some(info.Data.WTSInfoExLevel1.SessionFlags as u32 == WTS_SESSIONSTATE_LOCK)
            } else { None }
        } else { None };
        WTSFreeMemory(data.0.cast());
        result
    }
}

static LOCKED: AtomicBool = AtomicBool::new(false);
static DISPLAY_OFF: AtomicBool = AtomicBool::new(false);

pub fn desktop_visibility() -> (bool, bool) {
    (LOCKED.load(Ordering::Acquire), DISPLAY_OFF.load(Ordering::Acquire))
}

impl Drop for ShellEventListener {
    fn drop(&mut self) {
        if !self.hwnd.is_invalid() {
            unsafe {
                if self.session_events {
                    let _ = windows::Win32::System::RemoteDesktop::WTSUnRegisterSessionNotification(self.hwnd);
                }
                if let Some(handle) = self.display_events.take() {
                    let _ = windows::Win32::System::Power::UnregisterPowerSettingNotification(handle);
                }
                if IsWindow(Some(self.hwnd)).as_bool() {
                    let _ = DestroyWindow(self.hwnd);
                }
            }
        }
    }
}

static POWER_CHANGED: AtomicBool = AtomicBool::new(false);

pub fn take_power_change() -> bool {
    POWER_CHANGED.swap(false, Ordering::AcqRel)
}

const WM_POWERBROADCAST_MSG: u32 = 0x0218;
const PBT_APMRESUMESUSPEND_CODE: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC_CODE: usize = 0x0012;

unsafe extern "system" fn shell_listener_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let tb_msg = taskbar_created_msg();
    if tb_msg != 0 && msg == tb_msg {
        DESKTOP_REATTACH_SIGNAL.store(true, Ordering::Release);
    }
    use windows::Win32::UI::WindowsAndMessaging::{
        WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK, PBT_POWERSETTINGCHANGE,
    };
    if msg == WM_WTSSESSION_CHANGE {
        match wparam.0 as u32 {
            WTS_SESSION_LOCK => LOCKED.store(true, Ordering::Release),
            WTS_SESSION_UNLOCK => LOCKED.store(false, Ordering::Release),
            _ => {}
        }
        POWER_CHANGED.store(true, Ordering::Release);
    }
    if msg == WM_POWERBROADCAST_MSG {
        if wparam.0 == PBT_POWERSETTINGCHANGE as usize && lparam.0 != 0 {
            use windows::Win32::System::{Power::POWERBROADCAST_SETTING, SystemServices::GUID_SESSION_DISPLAY_STATUS};
            // Windows owns this variable-length structure only for this callback.
            let p = lparam.0 as *const POWERBROADCAST_SETTING;
            unsafe {
                if std::ptr::addr_of!((*p).PowerSetting).read_unaligned() == GUID_SESSION_DISPLAY_STATUS
                    && std::ptr::addr_of!((*p).DataLength).read_unaligned() == 4 {
                    let state = std::ptr::addr_of!((*p).Data).cast::<u32>().read_unaligned();
                    // Dimmed (2) is still visible.
                    DISPLAY_OFF.store(state == 0, Ordering::Release);
                }
            }
        }
        POWER_CHANGED.store(true, Ordering::Release);
    }
    if matches!(msg, WM_DISPLAYCHANGE | WM_DPICHANGED)
        || (msg == WM_POWERBROADCAST_MSG
            && matches!(
                wparam.0,
                PBT_APMRESUMESUSPEND_CODE | PBT_APMRESUMEAUTOMATIC_CODE
            ))
    {
        DESKTOP_REATTACH_SIGNAL.store(true, Ordering::Release);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Apply native Windows 11 dark immersive titlebar (`DWMWA_USE_IMMERSIVE_DARK_MODE`) and
/// obsidian caption color (`#080B11`) to a top-level window matched by exact title.
pub fn apply_dark_titlebar_to_window(title: &str) {
    let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(wide.as_ptr()))
            && !hwnd.is_invalid()
        {
            let dark: u32 = 1;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
            // COLORREF is 0x00BBGGRR -> RGB(8, 11, 17) deep obsidian matching BG_LEFT_RAIL.
            let caption_color: u32 = 0x0011_0B08;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR,
                &caption_color as *const u32 as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );
        }
    }
}

/// Walk `GW_HWNDNEXT` starting from `front_sibling` (`SHELLDLL_DefView`) to confirm `target`
/// (`WorkerW` or our surface HWND) is genuinely stacked behind it in Z-order.
unsafe fn is_hwnd_behind_sibling(front_sibling: HWND, target: HWND) -> bool {
    let mut cur = front_sibling;
    for _ in 0..64 {
        let Ok(next) = (unsafe { GetWindow(cur, GW_HWNDNEXT) }) else {
            return false;
        };
        if next.is_invalid() {
            return false;
        }
        if next == target {
            return true;
        }
        cur = next;
    }
    false
}

unsafe extern "system" fn wallpaper_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let tb_msg = taskbar_created_msg();
    if tb_msg != 0 && msg == tb_msg {
        DESKTOP_REATTACH_SIGNAL.store(true, Ordering::Release);
    }
    match msg {
        WM_ERASEBKGND => LRESULT(1), // Prevent GDI background flicker; wgpu owns every pixel.
        WM_WINDOWPOSCHANGING => {
            if lparam.0 != 0 {
                unsafe {
                    let wp = &mut *(lparam.0 as *mut WINDOWPOS);
                    // Never allow the wallpaper surface to steal keyboard focus/activation.
                    wp.flags |= SWP_NOACTIVATE;
                    // Block stray external shell reshuffles from hiding our live wallpaper surface;
                    // our own intentional hide/teardown sets `ALLOW_INTERNAL_HIDE`.
                    if !ALLOW_INTERNAL_HIDE.load(Ordering::SeqCst)
                        && (wp.flags.0 & SWP_HIDEWINDOW.0) != 0
                    {
                        wp.flags = windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS(
                            wp.flags.0 & !SWP_HIDEWINDOW.0,
                        );
                    }
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            DESKTOP_REATTACH_SIGNAL.store(true, Ordering::Release);
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn ensure_window_class_registered(hinstance: HINSTANCE) {
    CLASS_REGISTERED.get_or_init(|| unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wallpaper_wnd_proc),
            hInstance: hinstance,
            lpszClassName: WINDOW_CLASS_NAME,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);
        true
    });
}

/// Create a desktop-attached wallpaper window covering `(screen_x, screen_y, width, height)` in
/// virtual desktop coordinates, strictly behind desktop icons and excluded from Taskbar / Alt+Tab.
pub fn create_wallpaper_window(
    host: &DesktopHost,
    monitor_name: String,
    screen_x: i32,
    screen_y: i32,
    width: u32,
    height: u32,
) -> Result<WallpaperWindow> {
    unsafe {
        let hmodule = GetModuleHandleW(None).context("GetModuleHandleW failed")?;
        let hinstance = HINSTANCE(hmodule.0);
        ensure_window_class_registered(hinstance);

        // Convert screen coordinates into parent-relative client coordinates.
        // Handles negative monitor coordinates (monitors left/above primary) automatically.
        let mut origin = POINT {
            x: screen_x,
            y: screen_y,
        };
        let _ = ScreenToClient(host.parent_hwnd, &mut origin);

        let ex_style = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT;
        let initial_style = WS_POPUP | WS_CLIPSIBLINGS;

        let width = width.max(1);
        let height = height.max(1);

        let hwnd = CreateWindowExW(
            ex_style,
            WINDOW_CLASS_NAME,
            w!("OurWallpaper Surface"),
            initial_style,
            origin.x,
            origin.y,
            width as i32,
            height as i32,
            None,
            None,
            Some(hinstance),
            None,
        )
        .context("CreateWindowExW failed for wallpaper surface")?;

        // Reparent into the desktop host (WorkerW or Progman) and apply child style so it
        // survives Win+D (Show Desktop), stays out of Alt+Tab/Taskbar, and never steals focus.
        let _ = SetParent(hwnd, Some(host.parent_hwnd));

        let child_style = (WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS).0 as isize;
        let _ = SetWindowLongPtrW(hwnd, GWL_STYLE, child_style);

        // Verify attachment AFTER setting `WS_CHILD` (`GetParent` returns owner=NULL for `WS_POPUP`).
        if GetParent(hwnd).ok() != Some(host.parent_hwnd) {
            ALLOW_INTERNAL_HIDE.store(true, Ordering::SeqCst);
            let _ = DestroyWindow(hwnd);
            ALLOW_INTERNAL_HIDE.store(false, Ordering::SeqCst);
            bail!(
                "SetParent into desktop host {:?} did not attach (desktop host may have restarted)",
                host.parent_hwnd.0
            );
        }

        // Match parent layered composition on Win11 24H2+ raised desktop when parent is layered.
        let mut final_ex = ex_style;
        if host.mode == DesktopAttachMode::Win11RaisedDesktop24H2 && host.parent_is_layered {
            final_ex = WINDOW_EX_STYLE(final_ex.0 | WS_EX_LAYERED.0);
        }
        let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, final_ex.0 as isize);
        if (final_ex.0 & WS_EX_LAYERED.0) != 0 {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }

        // Enforce strict Z-order behind desktop icons (SHELLDLL_DefView).
        let insert_after = if host.parent_hwnd == host.progman_hwnd {
            host.defview_hwnd.unwrap_or(HWND_BOTTOM)
        } else {
            HWND_BOTTOM
        };

        let _ = SetWindowPos(
            hwnd,
            Some(insert_after),
            origin.x,
            origin.y,
            width as i32,
            height as i32,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );

        // On Win11 24H2+, re-assert that child WorkerW stays below SHELLDLL_DefView inside Progman.
        if host.mode == DesktopAttachMode::Win11RaisedDesktop24H2
            && host.parent_hwnd != host.progman_hwnd
            && let Some(defview) = host.defview_hwnd
        {
            let _ = SetWindowPos(
                host.parent_hwnd,
                Some(defview),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }

        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);

        {
            let mut list = TRACKED_WINDOWS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            list.push(hwnd.0 as isize);
        }

        log::info!(
            "Created desktop wallpaper window {:?} for '{}' at screen ({},{}) -> client ({},{}) size {}x{} [mode: {}]",
            hwnd.0,
            monitor_name,
            screen_x,
            screen_y,
            origin.x,
            origin.y,
            width,
            height,
            host.mode.label()
        );

        Ok(WallpaperWindow {
            hwnd,
            hinstance,
            screen_x,
            screen_y,
            width,
            height,
        })
    }
}

/// Non-blocking Win32 message pump for tray-icon + wallpaper windows.
pub fn pump_win32_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_HOTKEY
                && msg.hwnd.0.is_null() && crate::automation::receive(msg.wParam.0)
            {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Non-intrusive global cursor position via `GetCursorPos` (screen pixels).
pub fn cursor_position() -> Option<(i32, i32)> {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ProcessMemoryStats {
    pub working_set_mb: f64,
    pub private_mb: f64,
}

/// Measure current process Working Set and Private Bytes (Commit) in MB via `GetProcessMemoryInfo`.
pub fn current_process_memory_stats() -> ProcessMemoryStats {
    unsafe {
        let proc: HANDLE = GetCurrentProcess();
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        if GetProcessMemoryInfo(
            proc,
            &mut counters as *mut PROCESS_MEMORY_COUNTERS_EX as *mut _,
            counters.cb,
        )
        .is_ok()
        {
            ProcessMemoryStats {
                working_set_mb: counters.WorkingSetSize as f64 / (1024.0 * 1024.0),
                private_mb: counters.PrivateUsage as f64 / (1024.0 * 1024.0),
            }
        } else {
            ProcessMemoryStats {
                working_set_mb: 0.0,
                private_mb: 0.0,
            }
        }
    }
}

/// Measure current process working set RAM in megabytes via `GetProcessMemoryInfo`.
pub fn current_process_ram_mb() -> f64 {
    current_process_memory_stats().working_set_mb
}

#[derive(Debug, Clone, Copy)]
pub struct ProcessResourceSnapshot {
    pub handle_count: u32,
    pub gdi_objects: u32,
    pub user_objects: u32,
    pub working_set_mb: f64,
    pub private_mb: f64,
}

/// Capture live Windows kernel handles, GDI objects, USER objects, and RAM for a target PID.
pub fn process_resource_snapshot(pid: u32) -> Option<ProcessResourceSnapshot> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return None;
        };
        let mut handle_count = 0u32;
        let _ = GetProcessHandleCount(proc, &mut handle_count);
        let gdi_objects = GetGuiResources(proc, GR_GDIOBJECTS);
        let user_objects = GetGuiResources(proc, GR_USEROBJECTS);
        let mut counters = PROCESS_MEMORY_COUNTERS_EX {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let (working_set_mb, private_mb) = if GetProcessMemoryInfo(
            proc,
            &mut counters as *mut PROCESS_MEMORY_COUNTERS_EX as *mut _,
            counters.cb,
        )
        .is_ok()
        {
            (
                counters.WorkingSetSize as f64 / (1024.0 * 1024.0),
                counters.PrivateUsage as f64 / (1024.0 * 1024.0),
            )
        } else {
            (0.0, 0.0)
        };
        let _ = CloseHandle(proc);
        Some(ProcessResourceSnapshot {
            handle_count,
            gdi_objects,
            user_objects,
            working_set_mb,
            private_mb,
        })
    }
}

/// Returns `true` if `pid` corresponds to a currently running Windows process.
pub fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let alive = GetExitCodeProcess(proc, &mut code).is_ok() && code == STILL_ACTIVE.0 as u32;
        let _ = CloseHandle(proc);
        alive
    }
}

/// Count how many visible top-level windows currently match `title` exactly.
pub fn count_windows_by_title(title: &str) -> usize {
    struct Ctx {
        target: Vec<u16>,
        count: usize,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut Ctx);
            if !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut buf = [0u16; 256];
            let len = GetWindowTextW(hwnd, &mut buf);
            if len > 0 && buf.get(..len as usize) == Some(ctx.target.as_slice()) {
                ctx.count += 1;
            }
            BOOL(1)
        }
    }
    let mut ctx = Ctx {
        target: title.encode_utf16().collect(),
        count: 0,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    ctx.count
}

/// Hint Windows memory manager to trim cold initialization / shader-compiler pages when entering pause.
pub fn trim_working_set() {
    unsafe {
        let _ = EmptyWorkingSet(GetCurrentProcess());
    }
}

/// Suppress unused warnings for `WINDOW_STYLE` imports if any.
#[allow(dead_code)]
fn _keep_types(_: WINDOW_STYLE) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_raised_progman_hosts_surfaces_directly() {
        assert!(progman_hosts_surfaces(0x0020_0080));
        assert!(!progman_hosts_surfaces(0x0000_0080));
        assert!(!progman_hosts_surfaces(WS_EX_LAYERED.0));
    }

    #[test]
    fn watch_shell_layers_resets_watched_progman_on_invalid_hwnd() {
        let prev = WATCHED_PROGMAN.swap(0, Ordering::AcqRel);
        // Bogus non-window HWND causes GetWindowThreadProcessId == 0 and immediate thread exit;
        // WatchResetGuard must clear WATCHED_PROGMAN back to 0 so future retries are never blocked.
        let fake = HWND(0x0000_7FFF_BEEFusize as *mut c_void);
        watch_shell_layers(fake);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while WATCHED_PROGMAN.load(Ordering::Acquire) != 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let cleared = WATCHED_PROGMAN.load(Ordering::Acquire);
        WATCHED_PROGMAN.store(prev, Ordering::Release);
        assert_eq!(cleared, 0, "WATCHED_PROGMAN must reset to 0 after watcher exits");
    }

    #[test]
    fn delayed_worker_requires_both_desktop_layers() {
        assert!(layer_became_available(true, true, true));
        assert!(!layer_became_available(false, true, true));
        assert!(!layer_became_available(true, false, true));
        assert!(!layer_became_available(true, true, false));
    }

    #[test]
    fn detects_explorer_restart_and_monitor_hotplug_reattachment() {
        // Healthy attached state: no reattach needed
        assert!(!needs_desktop_reattach(true, true, true, true, true, true, false));

        // Explorer restarted: Progman HWND replaced or WorkerW parent invalidated
        assert!(needs_desktop_reattach(true, false, true, true, true, true, false));
        assert!(needs_desktop_reattach(true, true, false, true, true, true, false));
        assert!(needs_desktop_reattach(true, true, true, false, true, true, false));
        assert!(needs_desktop_reattach(true, true, true, true, false, true, false));
        assert!(needs_desktop_reattach(true, true, true, true, true, false, false));

        // Monitor plugged/unplugged or resolution changed
        assert!(needs_desktop_reattach(true, true, true, true, true, true, true));

        let m1 = vec![MonitorDesc {
            interface_id: String::new(),
            device_name: r"\\.\DISPLAY1".to_string(),
            index: 0,
            is_primary: true,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        }];
        let m2 = vec![MonitorDesc {
            interface_id: String::new(),
            device_name: r"\\.\DISPLAY1".to_string(),
            index: 0,
            is_primary: true,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }];
        assert_ne!(
            monitor_topology_signature(&m1),
            monitor_topology_signature(&m2)
        );
        let mut secondary = m1.clone();
        secondary[0].is_primary = false;
        assert_ne!(monitor_topology_signature(&m1), monitor_topology_signature(&secondary));
    }
}
