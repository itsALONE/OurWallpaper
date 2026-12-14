use crate::config::PauseMode;
use std::ffi::c_void;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_STYLE, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed, WS_CAPTION,
};
use windows::core::{BOOL, PWSTR};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityDecision {
    pub should_pause: bool,
    pub reason: String,
}

impl ActivityDecision {
    pub fn active() -> Self {
        Self {
            should_pause: false,
            reason: "Desktop visible".to_string(),
        }
    }
}

/// Polls Windows shell notification state and window geometry across all monitors every 250ms
/// to detect exclusive D3D games, borderless fullscreen games, fullscreen browsers/video players
/// (YouTube/Chrome/Edge/Firefox/VLC), and maximized applications.
pub struct ActivityMonitor {
    poll_interval: Duration,
    last_poll: Instant,
    last_decision: ActivityDecision,
    self_pid: u32,
}

impl ActivityMonitor {
    pub fn new() -> Self {
        Self {
            poll_interval: Duration::from_millis(250),
            last_poll: Instant::now() - Duration::from_secs(1),
            last_decision: ActivityDecision::active(),
            self_pid: std::process::id(),
        }
    }

    pub fn poll(&mut self, mode: PauseMode) -> &ActivityDecision {
        if self.last_poll.elapsed() < self.poll_interval {
            return &self.last_decision;
        }
        self.last_poll = Instant::now();
        self.last_decision = evaluate_desktop_activity(mode, self.self_pid);
        &self.last_decision
    }
}

fn evaluate_desktop_activity(mode: PauseMode, self_pid: u32) -> ActivityDecision {
    if mode == PauseMode::AlwaysRun {
        return ActivityDecision::active();
    }

    // 1. Lightweight Shell notification state check (exclusive D3D fullscreen / presentation / busy).
    unsafe {
        if let Ok(state) = SHQueryUserNotificationState() {
            if state == QUNS_RUNNING_D3D_FULL_SCREEN {
                return ActivityDecision {
                    should_pause: true,
                    reason: "Exclusive D3D fullscreen app".to_string(),
                };
            }
            if state == QUNS_PRESENTATION_MODE {
                return ActivityDecision {
                    should_pause: true,
                    reason: "Windows presentation mode".to_string(),
                };
            }
            if state == QUNS_BUSY {
                let fg = GetForegroundWindow();
                if !is_ignored_window(fg, self_pid) {
                    return ActivityDecision {
                        should_pause: true,
                        reason: "Fullscreen app / game active".to_string(),
                    };
                }
            }
        }
    }

    // 2. Foreground window check (fullscreen borderless game, fullscreen browser/video, or maximized app).
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.is_invalid()
            && IsWindowVisible(fg).as_bool()
            && !IsIconic(fg).as_bool()
            && !is_window_cloaked(fg)
            && !is_ignored_window(fg, self_pid)
        {
            if let Some(reason) = check_window_fullscreen_or_max(fg, mode) {
                return ActivityDecision {
                    should_pause: true,
                    reason,
                };
            }
        }
    }

    // 3. Multi-monitor fullscreen scan: detect fullscreen video players (YouTube/Chrome/Edge/VLC)
    // or borderless games running fullscreen on ANY monitor even if focus moved to another monitor.
    if let Some(reason) = find_any_fullscreen_window(self_pid) {
        return ActivityDecision {
            should_pause: true,
            reason,
        };
    }

    ActivityDecision::active()
}

unsafe fn check_window_fullscreen_or_max(hwnd: HWND, mode: PauseMode) -> Option<String> {
    unsafe {
        let proc_name = process_exe_name_for_hwnd(hwnd).unwrap_or_else(|| "App".to_string());

        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
            return None;
        }

        if is_hwnd_covering_monitor_fullscreen(hwnd, mi.rcMonitor) {
            return Some(format!("Fullscreen active ({proc_name})"));
        }

        if mode == PauseMode::Maximized {
            if IsZoomed(hwnd).as_bool() {
                return Some(format!("Maximized window ({proc_name})"));
            }
            if let Some(rc) = dwm_or_window_rect(hwnd) {
                let w = mi.rcWork;
                let covers_work = rc.left <= w.left + 4
                    && rc.top <= w.top + 4
                    && rc.right >= w.right - 4
                    && rc.bottom >= w.bottom - 4;
                if covers_work {
                    return Some(format!("Maximized window ({proc_name})"));
                }
            }
        }

        None
    }
}

/// Returns true if `hwnd` covers the full monitor bounds `rcMonitor` (including taskbar area),
/// matching borderless fullscreen games and fullscreen browser/video players (Chrome/Edge/Firefox/VLC).
unsafe fn is_hwnd_covering_monitor_fullscreen(hwnd: HWND, m: RECT) -> bool {
    unsafe {
        let covers = |rc: RECT| -> bool {
            let mw = m.right - m.left;
            let mh = m.bottom - m.top;
            let rw = rc.right - rc.left;
            let rh = rc.bottom - rc.top;
            mw > 0
                && mh > 0
                && rw >= mw - 4
                && rh >= mh - 4
                && rc.left <= m.left + 2
                && rc.top <= m.top + 2
                && rc.right >= m.right - 2
                && rc.bottom >= m.bottom - 2
        };

        let mut win_rc = RECT::default();
        let win_covers = GetWindowRect(hwnd, &mut win_rc).is_ok() && covers(win_rc);

        let mut dwm_rc = RECT::default();
        let dwm_covers = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut dwm_rc as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            && covers(dwm_rc);

        if !(win_covers || dwm_covers) {
            return false;
        }

        // Distinguish true fullscreen from maximized non-fullscreen windows:
        // True fullscreen covers full `rcMonitor` (not just `rcWork`), and typically lacks `WS_CAPTION`
        // or extends completely over the taskbar region.
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
        let is_zoomed = IsZoomed(hwnd).as_bool();

        // Borderless fullscreen / fullscreen video players either drop WS_CAPTION or cover full rcMonitor even when not zoomed.
        !has_caption || !is_zoomed || dwm_covers
    }
}

fn find_any_fullscreen_window(self_pid: u32) -> Option<String> {
    struct ScanCtx {
        self_pid: u32,
        found: Option<String>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut ScanCtx);
            if !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || is_window_cloaked(hwnd)
                || is_ignored_window(hwnd, ctx.self_pid)
            {
                return BOOL(1);
            }

            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool()
                && is_hwnd_covering_monitor_fullscreen(hwnd, mi.rcMonitor)
            {
                let proc_name = process_exe_name_for_hwnd(hwnd).unwrap_or_else(|| "App".to_string());
                ctx.found = Some(format!("Fullscreen active ({proc_name})"));
                return BOOL(0);
            }

            BOOL(1)
        }
    }

    let mut ctx = ScanCtx {
        self_pid,
        found: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut ScanCtx as isize));
    }
    ctx.found
}

unsafe fn is_ignored_window(hwnd: HWND, self_pid: u32) -> bool {
    unsafe {
        if hwnd.is_invalid() {
            return true;
        }
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == self_pid {
            return true;
        }

        let mut class_buf = [0u16; 128];
        let len = GetClassNameW(hwnd, &mut class_buf);
        if len > 0 {
            let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
            if matches!(
                class_name.as_str(),
                "Progman"
                    | "WorkerW"
                    | "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "NotifyIconOverflowWindow"
                    | "Windows.UI.Core.CoreWindow"
                    | "OurWallpaperSurfaceHost"
                    | "EdgeUiInputTopWndClass"
                    | "NativeHWNDHost"
            ) {
                return true;
            }
        }

        if let Some(exe) = process_exe_name_for_pid(pid)
            && exe.eq_ignore_ascii_case("ourwallpaper.exe")
        {
            return true;
        }

        false
    }
}

unsafe fn is_window_cloaked(hwnd: HWND) -> bool {
    unsafe {
        let mut cloaked: u32 = 0;
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            std::mem::size_of::<u32>() as u32,
        );
        hr.is_ok() && cloaked != 0
    }
}

unsafe fn dwm_or_window_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let mut rc = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rc as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
        {
            return Some(rc);
        }
        if GetWindowRect(hwnd, &mut rc).is_ok() {
            return Some(rc);
        }
        None
    }
}

unsafe fn process_exe_name_for_hwnd(hwnd: HWND) -> Option<String> {
    unsafe {
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        process_exe_name_for_pid(pid)
    }
}

unsafe fn process_exe_name_for_pid(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
    }
}
