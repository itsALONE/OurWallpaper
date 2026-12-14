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
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, IsZoomed,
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

/// Polls Windows shell notification state, foreground window bounds, maximized state,
/// and user process blocklist every 250ms to enable 0%-GPU automatic pausing.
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

    pub fn poll(&mut self, mode: PauseMode, blocklist: &[String]) -> &ActivityDecision {
        if self.last_poll.elapsed() < self.poll_interval {
            return &self.last_decision;
        }
        self.last_poll = Instant::now();
        self.last_decision = evaluate_desktop_activity(mode, blocklist, self.self_pid);
        &self.last_decision
    }
}

fn evaluate_desktop_activity(
    mode: PauseMode,
    blocklist: &[String],
    self_pid: u32,
) -> ActivityDecision {
    if mode == PauseMode::AlwaysRun && blocklist.is_empty() {
        return ActivityDecision::active();
    }

    // 1. Check user custom process blocklist against visible non-minimized top-level windows.
    if !blocklist.is_empty()
        && let Some(matched) = find_running_blocklisted_window(blocklist, self_pid)
    {
        return ActivityDecision {
            should_pause: true,
            reason: format!("Blocklisted app active ({matched})"),
        };
    }

    if mode == PauseMode::AlwaysRun {
        return ActivityDecision::active();
    }

    // 2. Lightweight Shell notification state check (exclusive D3D fullscreen / presentation / busy).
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
                // Verify foreground isn't our own UI or desktop shell before pausing on QUNS_BUSY.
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

    // 3. Foreground window geometry check for borderless fullscreen games and maximized windows.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid()
            || !IsWindowVisible(fg).as_bool()
            || IsIconic(fg).as_bool()
            || is_window_cloaked(fg)
            || is_ignored_window(fg, self_pid)
        {
            return ActivityDecision::active();
        }

        let proc_name = process_exe_name_for_hwnd(fg).unwrap_or_else(|| "App".to_string());

        if mode == PauseMode::Maximized && IsZoomed(fg).as_bool() {
            return ActivityDecision {
                should_pause: true,
                reason: format!("Maximized window ({proc_name})"),
            };
        }

        let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool()
            && let Some(win_rc) = window_bounds(fg)
        {
            let m = mi.rcMonitor;
            let covers_monitor = win_rc.left <= m.left + 2
                && win_rc.top <= m.top + 2
                && win_rc.right >= m.right - 2
                && win_rc.bottom >= m.bottom - 2;
            if covers_monitor {
                return ActivityDecision {
                    should_pause: true,
                    reason: format!("Borderless fullscreen ({proc_name})"),
                };
            }
        }
    }

    ActivityDecision::active()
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
            ) {
                return true;
            }
        }

        // Also ignore OurWallpaper's separate `--ui` Control Panel process so adjusting settings
        // doesn't immediately pause the wallpaper preview!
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

unsafe fn window_bounds(hwnd: HWND) -> Option<RECT> {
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

fn find_running_blocklisted_window(blocklist: &[String], self_pid: u32) -> Option<String> {
    struct Ctx<'a> {
        blocklist: &'a [String],
        self_pid: u32,
        matched: Option<String>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut Ctx<'_>);
            if !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || is_window_cloaked(hwnd)
            {
                return BOOL(1);
            }
            let mut pid = 0u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.self_pid {
                return BOOL(1);
            }
            if let Some(exe) = process_exe_name_for_pid(pid)
                && ctx
                    .blocklist
                    .iter()
                    .any(|b| !b.trim().is_empty() && exe.eq_ignore_ascii_case(b.trim()))
            {
                ctx.matched = Some(exe);
                return BOOL(0);
            }
            BOOL(1)
        }
    }

    let mut ctx = Ctx {
        blocklist,
        self_pid,
        matched: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut Ctx<'_> as isize));
    }
    ctx.matched
}
