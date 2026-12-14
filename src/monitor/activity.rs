use crate::config::PauseMode;
use std::collections::HashSet;
use std::ffi::c_void;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{
    QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW,
    GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed, WS_CAPTION,
    WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, PWSTR};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityDecision {
    /// Pause the entire engine & release VRAM (true for exclusive D3D games, presentation mode,
    /// lock screen, or when EVERY display is covered by a fullscreen/maximized app).
    pub pause_all: bool,
    /// Per-monitor device names (e.g. `\\.\DISPLAY2`) currently covered by a fullscreen/maximized app
    /// while other monitors remain visible.
    pub paused_monitors: HashSet<String>,
    pub reason: String,
}

impl ActivityDecision {
    pub fn active() -> Self {
        Self {
            pause_all: false,
            paused_monitors: HashSet::new(),
            reason: "Desktop visible".to_string(),
        }
    }
}

/// Coordinates user manual `Pause / Resume` (from System Tray or IPC) with Smart Auto-Pause
/// (`Fullscreen`, `Maximized`, `Battery / Power Saver`) so manual Resume never fights auto-pause
/// and the tray label always reflects the true effective engine state.
#[derive(Debug, Default, Clone)]
pub struct PauseStateMachine {
    manual_paused: bool,
    suppressed_auto_reason: Option<String>,
}

impl PauseStateMachine {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear manual pause (e.g., when the user actively applies a new wallpaper).
    pub fn clear_manual_pause(&mut self) {
        self.manual_paused = false;
    }

    /// Toggle pause state from Tray or IPC:
    /// - If currently paused (manually OR by auto-pause), resume immediately (suppressing the
    ///   active auto-pause condition until it clears and triggers fresh).
    /// - If currently active, enter manual pause.
    pub fn toggle(&mut self, auto_pause_all: bool, auto_reason: &str) -> bool {
        let (currently_paused, _) = self.evaluate(auto_pause_all, auto_reason);
        if currently_paused {
            self.manual_paused = false;
            if auto_pause_all && !auto_reason.is_empty() {
                self.suppressed_auto_reason = Some(auto_reason.to_string());
            }
            false
        } else {
            self.manual_paused = true;
            self.suppressed_auto_reason = None;
            true
        }
    }

    /// Explicitly set manual pause state (used by `IpcRequest::SetPaused`).
    pub fn set_manual(&mut self, paused: bool, auto_pause_all: bool, auto_reason: &str) {
        self.manual_paused = paused;
        if paused {
            self.suppressed_auto_reason = None;
        } else if auto_pause_all && !auto_reason.is_empty() {
            self.suppressed_auto_reason = Some(auto_reason.to_string());
        } else {
            self.suppressed_auto_reason = None;
        }
    }

    /// Evaluate effective `(should_pause_all, reason)` for the current frame.
    /// Once a suppressed auto-pause condition clears, suppression resets automatically so future
    /// fullscreen/battery events pause as expected.
    pub fn evaluate(&mut self, auto_pause_all: bool, auto_reason: &str) -> (bool, String) {
        if !auto_pause_all {
            self.suppressed_auto_reason = None;
        }
        if self.manual_paused {
            return (true, "Manually paused".to_string());
        }
        if auto_pause_all {
            if self.suppressed_auto_reason.as_deref() == Some(auto_reason) {
                return (false, String::new());
            }
            return (true, auto_reason.to_string());
        }
        (false, String::new())
    }
}

/// Polls Windows shell notification state and per-monitor window geometry every 250ms.
///
/// Key Windows 11 reliability rules:
/// - NEVER pause on `QUNS_BUSY` (Windows 11 returns `QUNS_BUSY` for Focus Assist / Do Not Disturb
///   / overlays even when the desktop is completely empty!).
/// - NEVER auto-pause while OurWallpaper's own Control Panel is in the foreground so live
///   wallpaper switches are immediately visible.
/// - On multi-monitor setups, track covered monitors individually and only enter global VRAM-release
///   pause when ALL monitors are covered (or an exclusive D3D fullscreen game / lock screen is active).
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

    pub fn poll(
        &mut self,
        mode: PauseMode,
        pause_on_battery: bool,
        total_monitors: usize,
    ) -> &ActivityDecision {
        if self.last_poll.elapsed() < self.poll_interval {
            return &self.last_decision;
        }
        self.last_poll = Instant::now();
        self.last_decision =
            evaluate_desktop_activity(mode, pause_on_battery, total_monitors.max(1), self.self_pid);
        &self.last_decision
    }

    /// Force immediate re-evaluation on next poll (e.g., right after switching wallpapers via IPC).
    pub fn invalidate(&mut self) {
        self.last_poll = Instant::now() - Duration::from_secs(1);
    }
}

/// Pure power-rule helper interpreting `SYSTEM_POWER_STATUS`:
/// - `ac_line_status`: `0` = Offline (Battery), `1` = Online (AC), `255` = Unknown.
/// - `battery_flag`: `128` = No system battery (desktop PC), `255` = Unknown.
/// - `system_status_flag`: `1` = Windows Battery Saver / Power Saver active.
pub fn evaluate_power_pause(
    pause_on_battery: bool,
    ac_line_status: u8,
    battery_flag: u8,
    system_status_flag: u8,
) -> Option<&'static str> {
    if !pause_on_battery {
        return None;
    }
    if system_status_flag == 1 {
        return Some("Windows Power Saver active");
    }
    let has_battery = battery_flag != 128 && battery_flag != 255;
    if ac_line_status == 0 && has_battery {
        return Some("Running on Battery power");
    }
    None
}

fn check_battery_or_power_saver(pause_on_battery: bool) -> Option<&'static str> {
    if !pause_on_battery {
        return None;
    }
    let mut status = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut status) }.is_ok() {
        evaluate_power_pause(
            pause_on_battery,
            status.ACLineStatus,
            status.BatteryFlag,
            status.SystemStatusFlag,
        )
    } else {
        None
    }
}

fn evaluate_desktop_activity(
    mode: PauseMode,
    pause_on_battery: bool,
    total_monitors: usize,
    self_pid: u32,
) -> ActivityDecision {
    // Never auto-pause while the user is actively interacting with OurWallpaper Control Panel.
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.is_invalid() && is_ourwallpaper_process(fg, self_pid) {
            return ActivityDecision::active();
        }
    }

    // 0. Battery / Windows Power Saver check (honored even if PauseMode == AlwaysRun).
    if let Some(reason) = check_battery_or_power_saver(pause_on_battery) {
        return ActivityDecision {
            pause_all: true,
            paused_monitors: HashSet::new(),
            reason: reason.to_string(),
        };
    }

    if mode == PauseMode::AlwaysRun {
        return ActivityDecision::active();
    }

    // 1. Reliable Shell notification states ONLY (exclusive D3D fullscreen, presentation mode, lock screen).
    // Intentionally excludes QUNS_BUSY (2) which fires falsely on Win11 Focus Assist / DND.
    unsafe {
        if let Ok(state) = SHQueryUserNotificationState() {
            if state == QUNS_RUNNING_D3D_FULL_SCREEN {
                return ActivityDecision {
                    pause_all: true,
                    paused_monitors: HashSet::new(),
                    reason: "Exclusive D3D fullscreen game".to_string(),
                };
            }
            if state == QUNS_PRESENTATION_MODE {
                return ActivityDecision {
                    pause_all: true,
                    paused_monitors: HashSet::new(),
                    reason: "Windows presentation mode".to_string(),
                };
            }
            if state == QUNS_NOT_PRESENT {
                return ActivityDecision {
                    pause_all: true,
                    paused_monitors: HashSet::new(),
                    reason: "Screen locked / away".to_string(),
                };
            }
        }
    }

    // 2. Scan visible non-minimized non-cloaked top-level windows per monitor.
    let (covered_monitors, first_reason) = scan_covered_monitors(mode, self_pid);
    if covered_monitors.is_empty() {
        return ActivityDecision::active();
    }

    let pause_all = covered_monitors.len() >= total_monitors;
    ActivityDecision {
        pause_all,
        paused_monitors: covered_monitors,
        reason: first_reason.unwrap_or_else(|| "Fullscreen app active".to_string()),
    }
}

fn scan_covered_monitors(mode: PauseMode, self_pid: u32) -> (HashSet<String>, Option<String>) {
    struct ScanCtx {
        mode: PauseMode,
        self_pid: u32,
        covered: HashSet<String>,
        reason: Option<String>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut ScanCtx);
            if hwnd.is_invalid()
                || !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || is_window_cloaked(hwnd)
            {
                return BOOL(1);
            }

            // Ignore click-through transparent overlays (Discord/RTSS/f.lux/screen dimmers) before any expensive syscall.
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_TRANSPARENT.0) != 0 {
                return BOOL(1);
            }

            // Evaluate cheap monitor geometry FIRST so we only invoke `OpenProcess` on windows
            // that actually cover a monitor (cuts background syscalls by >95%).
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if !GetMonitorInfoW(hmon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
                return BOOL(1);
            }

            let is_fullscreen =
                is_hwnd_true_fullscreen(hwnd, mi.monitorInfo.rcMonitor, mi.monitorInfo.rcWork);
            let is_maximized = ctx.mode == PauseMode::Maximized
                && (IsZoomed(hwnd).as_bool()
                    || is_hwnd_covering_work_area(hwnd, mi.monitorInfo.rcWork));

            if !(is_fullscreen || is_maximized) {
                return BOOL(1);
            }

            if is_ignored_window(hwnd, ctx.self_pid) {
                return BOOL(1);
            }

            let nul = mi
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(mi.szDevice.len());
            let mon_name = String::from_utf16_lossy(&mi.szDevice[..nul]);

            if ctx.reason.is_none() {
                let proc_name =
                    process_exe_name_for_hwnd(hwnd).unwrap_or_else(|| "App".to_string());
                ctx.reason = Some(if is_fullscreen {
                    format!("Fullscreen active ({proc_name})")
                } else {
                    format!("Maximized window ({proc_name})")
                });
            }
            ctx.covered.insert(mon_name);

            BOOL(1)
        }
    }

    let mut ctx = ScanCtx {
        mode,
        self_pid,
        covered: HashSet::new(),
        reason: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut ScanCtx as isize));
    }
    (ctx.covered, ctx.reason)
}

/// Detect true borderless fullscreen games and fullscreen video players (Chrome/Edge/Firefox/VLC)
/// without falsely matching regular maximized windows that stay above the taskbar.
unsafe fn is_hwnd_true_fullscreen(hwnd: HWND, mon: RECT, work: RECT) -> bool {
    unsafe {
        let Some(rc) = dwm_or_window_rect(hwnd) else {
            return false;
        };

        let mw = mon.right - mon.left;
        let mh = mon.bottom - mon.top;
        if mw <= 0 || mh <= 0 {
            return false;
        }

        let covers_full_monitor = rc.left <= mon.left + 2
            && rc.top <= mon.top + 2
            && rc.right >= mon.right - 2
            && rc.bottom >= mon.bottom - 2;

        if !covers_full_monitor {
            return false;
        }

        // If a taskbar exists on this monitor (`work != mon`), covering the full `mon` rect
        // (including over the taskbar!) is a definitive fullscreen signal (games & YouTube/VLC F11).
        let monitor_has_taskbar =
            work.left != mon.left || work.top != mon.top || work.right != mon.right || work.bottom != mon.bottom;
        if monitor_has_taskbar {
            return true;
        }

        // If taskbar is auto-hidden (`work == mon`), require borderless style (no `WS_CAPTION`)
        // or non-zoomed full-monitor bounds so normal maximized desktop windows don't false-trigger.
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
        !has_caption || !IsZoomed(hwnd).as_bool()
    }
}

unsafe fn is_hwnd_covering_work_area(hwnd: HWND, work: RECT) -> bool {
    unsafe {
        let Some(rc) = dwm_or_window_rect(hwnd) else {
            return false;
        };
        rc.left <= work.left + 4
            && rc.top <= work.top + 4
            && rc.right >= work.right - 4
            && rc.bottom >= work.bottom - 4
    }
}

unsafe fn is_ourwallpaper_process(hwnd: HWND, self_pid: u32) -> bool {
    unsafe {
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == self_pid {
            return true;
        }
        process_exe_name_for_pid(pid)
            .is_some_and(|exe| exe.eq_ignore_ascii_case("ourwallpaper.exe"))
    }
}

unsafe fn is_ignored_window(hwnd: HWND, self_pid: u32) -> bool {
    unsafe {
        if hwnd.is_invalid() {
            return true;
        }
        if is_ourwallpaper_process(hwnd, self_pid) {
            return true;
        }

        let mut class_buf = [0u16; 128];
        let len = GetClassNameW(hwnd, &mut class_buf);
        if len > 0 {
            let safe_len = (len as usize).min(class_buf.len());
            let class_name = String::from_utf16_lossy(&class_buf[..safe_len]);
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
                    | "XamlExplorerHostIslandWindow"
                    | "Shell_InputSwitchTopLevelWindow"
                    | "ForegroundStaging"
            ) {
                return true;
            }
        }

        // Ignore transparent/invisible helper overlays (e.g. NVIDIA Share / GeForce Experience overlay)
        if let Some(exe) = process_exe_name_for_hwnd(hwnd)
            && matches!(
                exe.to_ascii_lowercase().as_str(),
                "explorer.exe"
                    | "searchhost.exe"
                    | "startmenuexperiencehost.exe"
                    | "shellexperiencehost.exe"
                    | "nvidia overlay.exe"
                    | "nvidia share.exe"
                    | "textinputhost.exe"
            )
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
        let safe_len = (len as usize).min(buf.len());
        let full = String::from_utf16_lossy(&buf[..safe_len]);
        std::path::Path::new(&full)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_pause_handles_battery_power_saver_ac_and_desktop_pc() {
        // Toggle disabled -> never pauses
        assert_eq!(evaluate_power_pause(false, 0, 1, 1), None);

        // Laptop on AC power, normal mode -> active
        assert_eq!(evaluate_power_pause(true, 1, 1, 0), None);

        // Desktop PC with no battery (battery_flag = 128) -> never falsely pauses
        assert_eq!(evaluate_power_pause(true, 0, 128, 0), None);
        assert_eq!(evaluate_power_pause(true, 1, 128, 0), None);

        // Laptop unplugged on battery -> pauses
        assert_eq!(
            evaluate_power_pause(true, 0, 1, 0),
            Some("Running on Battery power")
        );

        // Windows Power Saver active (even on AC or battery) -> pauses
        assert_eq!(
            evaluate_power_pause(true, 1, 1, 1),
            Some("Windows Power Saver active")
        );
    }

    #[test]
    fn pause_state_machine_handles_manual_override_and_auto_pause_transitions() {
        let mut sm = PauseStateMachine::new();

        // 1. Desktop active -> running
        assert_eq!(sm.evaluate(false, ""), (false, String::new()));

        // 2. Fullscreen game starts -> auto-paused
        assert_eq!(
            sm.evaluate(true, "Fullscreen active (game.exe)"),
            (true, "Fullscreen active (game.exe)".to_string())
        );

        // 3. User clicks Tray "Resume Wallpaper" while auto-paused -> overrides cleanly without fighting!
        assert!(!sm.toggle(true, "Fullscreen active (game.exe)"));
        assert_eq!(
            sm.evaluate(true, "Fullscreen active (game.exe)"),
            (false, String::new())
        );

        // 4. Game exits (auto-pause clears), then a NEW fullscreen app opens -> auto-pause re-arms!
        assert_eq!(sm.evaluate(false, ""), (false, String::new()));
        assert_eq!(
            sm.evaluate(true, "Fullscreen active (vlc.exe)"),
            (true, "Fullscreen active (vlc.exe)".to_string())
        );

        // 5. Desktop visible -> user manually pauses from Tray -> stays paused until toggled back
        assert_eq!(sm.evaluate(false, ""), (false, String::new()));
        assert!(sm.toggle(false, ""));
        assert_eq!(sm.evaluate(false, ""), (true, "Manually paused".to_string()));
        sm.clear_manual_pause();
        assert_eq!(sm.evaluate(false, ""), (false, String::new()));
    }
}
