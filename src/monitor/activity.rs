use crate::config::PauseMode;
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, CloseHandle, HWND, LPARAM, RECT};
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
    EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow,
    GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, IsZoomed, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, WS_CAPTION,
    WS_EX_LAYERED, WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, PWSTR};

/// Minimum continuous duration a fullscreen/maximized/auto-pause condition must persist
/// before Auto-Pause engages, eliminating 1-frame popup, Alt+Tab, and overlay flashes.
pub const AUTO_PAUSE_DEBOUNCE: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityDecision {
    /// Pause the entire engine (`0% GPU` ticks).
    pub pause_all: bool,
    /// `true` ONLY when every desktop surface is genuinely 100% occluded (opaque fullscreen on
    /// every monitor, single-monitor exclusive D3D game, presentation mode, or locked screen),
    /// making VRAM release / WebView2 hiding invisible to the user.
    /// `false` when the desktop remains visible (Battery/Power Saver, Manual Pause, or multi-monitor
    /// D3D where secondary displays are visible) so the last wallpaper frame stays visibly frozen.
    pub can_release_vram: bool,
    /// Per-monitor device names (e.g. `\\.\DISPLAY2`) currently covered by a fullscreen/maximized app
    /// while other monitors remain visible.
    pub paused_monitors: HashSet<String>,
    pub reason: String,
    /// Detailed forensic metadata (process name, window class, monitor(s)) logged on state transitions.
    pub diagnostic: String,
}

impl ActivityDecision {
    pub fn active() -> Self {
        Self {
            pause_all: false,
            can_release_vram: false,
            paused_monitors: HashSet::new(),
            reason: "Desktop visible".to_string(),
            diagnostic: String::new(),
        }
    }
}

/// Pure, time-injected confirmation debouncer for Auto-Pause:
/// - Engaging global `pause_all` or any individual monitor in `paused_monitors` requires the
///   condition to remain continuously active for at least `debounce` (`500 ms`).
/// - Releasing/resuming when the desktop becomes visible again is instantaneous (`0 ms` lag).
#[derive(Debug, Clone)]
pub struct AutoPauseDebouncer {
    debounce: Duration,
    pending_all_since: Option<Instant>,
    pending_monitors_since: std::collections::HashMap<String, Instant>,
}

impl AutoPauseDebouncer {
    pub fn new(debounce: Duration) -> Self {
        Self {
            debounce,
            pending_all_since: None,
            pending_monitors_since: std::collections::HashMap::new(),
        }
    }

    pub fn reset(&mut self) {
        self.pending_all_since = None;
        self.pending_monitors_since.clear();
    }

    pub fn filter(&mut self, raw: ActivityDecision, now: Instant) -> ActivityDecision {
        // 1. Debounce per-monitor occlusion independently
        self.pending_monitors_since
            .retain(|mon, _| raw.paused_monitors.contains(mon));
        let mut confirmed_monitors = HashSet::new();
        for mon in &raw.paused_monitors {
            let started = *self
                .pending_monitors_since
                .entry(mon.clone())
                .or_insert(now);
            if now.saturating_duration_since(started) >= self.debounce {
                confirmed_monitors.insert(mon.clone());
            }
        }

        // 2. Debounce global pause_all
        let confirmed_all = if raw.pause_all {
            let started = *self.pending_all_since.get_or_insert(now);
            now.saturating_duration_since(started) >= self.debounce
        } else {
            self.pending_all_since = None;
            false
        };

        if !confirmed_all && confirmed_monitors.is_empty() {
            return ActivityDecision::active();
        }

        ActivityDecision {
            pause_all: confirmed_all,
            can_release_vram: confirmed_all && raw.can_release_vram,
            paused_monitors: confirmed_monitors,
            reason: raw.reason,
            diagnostic: raw.diagnostic,
        }
    }
}

/// Coordinates user manual `Pause / Resume` (from System Tray, Sidebar, Space, or IPC) with Smart
/// Auto-Pause (`Fullscreen`, `Maximized`, `Battery / Power Saver`) so manual Resume never fights
/// auto-pause and Manual/Battery pauses ALWAYS keep the last wallpaper frame visibly frozen.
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

    /// Toggle pause state from Tray, Sidebar, Space shortcut, or IPC:
    /// - If currently paused (manually OR by auto-pause), resume immediately (suppressing the
    ///   active auto-pause condition until it clears and triggers fresh).
    /// - If currently active, enter manual pause.
    pub fn toggle(&mut self, auto_pause_all: bool, auto_reason: &str) -> bool {
        let (currently_paused, _, _) = self.evaluate(auto_pause_all, false, auto_reason);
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

    /// Evaluate effective `(should_pause_all, can_release_vram, reason)` for the current frame.
    /// Manual pause ALWAYS returns `can_release_vram = false` so the frozen wallpaper remains
    /// cleanly visible on desktop without ever flashing the native Windows static wallpaper.
    pub fn evaluate(
        &mut self,
        auto_pause_all: bool,
        auto_can_release_vram: bool,
        auto_reason: &str,
    ) -> (bool, bool, String) {
        if !auto_pause_all {
            self.suppressed_auto_reason = None;
        }
        if self.manual_paused {
            return (true, false, "Manually paused".to_string());
        }
        if auto_pause_all {
            if self.suppressed_auto_reason.as_deref() == Some(auto_reason) {
                return (false, false, String::new());
            }
            return (true, auto_can_release_vram, auto_reason.to_string());
        }
        (false, false, String::new())
    }
}

/// Polls Windows shell notification state and per-monitor window geometry every 250ms,
/// applying a 500ms confirmation debounce so transient overlays/popups never flash the desktop.
pub struct ActivityMonitor {
    poll_interval: Duration,
    last_poll: Option<Instant>,
    debouncer: AutoPauseDebouncer,
    last_decision: ActivityDecision,
    self_pid: u32,
}

impl ActivityMonitor {
    pub fn new() -> Self {
        Self {
            poll_interval: Duration::from_millis(250),
            last_poll: None,
            debouncer: AutoPauseDebouncer::new(AUTO_PAUSE_DEBOUNCE),
            last_decision: ActivityDecision::active(),
            self_pid: std::process::id(),
        }
    }

    pub fn poll(
        &mut self,
        mode: PauseMode,
        pause_on_battery: bool,
        total_monitors: usize,
        pause_apps: &[String],
        never_pause_apps: &[String],
    ) -> &ActivityDecision {
        if let Some(prev) = self.last_poll
            && prev.elapsed() < self.poll_interval
        {
            return &self.last_decision;
        }
        let now = Instant::now();
        self.last_poll = Some(now);
        let raw = evaluate_desktop_activity(
            mode,
            pause_on_battery,
            total_monitors.max(1),
            self.self_pid,
            pause_apps,
            never_pause_apps,
        );
        self.last_decision = self.debouncer.filter(raw, now);
        &self.last_decision
    }

    /// Force immediate re-evaluation on next poll (e.g., right after switching wallpapers via IPC).
    pub fn invalidate(&mut self) {
        self.last_poll = None;
        self.debouncer.reset();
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

/// Result of checking a running executable name against user-configured per-app rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppRuleMatch {
    /// Explicitly whitelisted in `never_pause_apps` (excluded from fullscreen/maximized auto-pause).
    NeverPause,
    /// Explicitly listed in `pause_apps` (pauses wallpaper even in windowed mode).
    ForcePause,
    /// No custom rule matched; follow standard fullscreen/maximized behavior.
    Normal,
}

fn matches_app_rule_entry(exe_lower: &str, rule: &str) -> bool {
    let r = rule.trim().to_ascii_lowercase();
    if r.is_empty() {
        return false;
    }
    if exe_lower == r {
        return true;
    }
    if !r.ends_with(".exe") && exe_lower == format!("{r}.exe") {
        return true;
    }
    false
}

/// Evaluate user per-app pause/exclude rules case-insensitively (`never_pause_apps` takes precedence).
pub fn evaluate_app_rule_match(
    exe_name: &str,
    pause_apps: &[String],
    never_pause_apps: &[String],
) -> AppRuleMatch {
    let exe_lower = exe_name.trim().to_ascii_lowercase();
    if exe_lower.is_empty() {
        return AppRuleMatch::Normal;
    }
    if never_pause_apps
        .iter()
        .any(|r| matches_app_rule_entry(&exe_lower, r))
    {
        return AppRuleMatch::NeverPause;
    }
    if pause_apps
        .iter()
        .any(|r| matches_app_rule_entry(&exe_lower, r))
    {
        return AppRuleMatch::ForcePause;
    }
    AppRuleMatch::Normal
}

fn evaluate_desktop_activity(
    mode: PauseMode,
    pause_on_battery: bool,
    total_monitors: usize,
    self_pid: u32,
    pause_apps: &[String],
    never_pause_apps: &[String],
) -> ActivityDecision {
    // Never auto-pause while the user is actively interacting with OurWallpaper Control Panel.
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.is_invalid() && is_ourwallpaper_process(fg, self_pid) {
            return ActivityDecision::active();
        }
    }

    // 0. Battery / Windows Power Saver check (honored even if PauseMode == AlwaysRun).
    // Desktop stays visible to the user -> `can_release_vram = false` (freeze last frame visibly!).
    if let Some(reason) = check_battery_or_power_saver(pause_on_battery) {
        return ActivityDecision {
            pause_all: true,
            can_release_vram: false,
            paused_monitors: HashSet::new(),
            reason: reason.to_string(),
            diagnostic: format!("power_state='{reason}', monitors=all (visible freeze)"),
        };
    }

    if mode == PauseMode::AlwaysRun && pause_apps.is_empty() {
        return ActivityDecision::active();
    }

    // 1. Reliable Shell notification states ONLY (exclusive D3D fullscreen, presentation mode, lock screen).
    // Intentionally excludes QUNS_BUSY (2) which fires falsely on Win11 Focus Assist / DND.
    if mode != PauseMode::AlwaysRun {
        unsafe {
            if let Ok(state) = SHQueryUserNotificationState() {
                let fg = GetForegroundWindow();
                let fg_proc = if !fg.is_invalid() {
                    process_exe_name_for_hwnd(fg).unwrap_or_else(|| "Unknown".to_string())
                } else {
                    "None".to_string()
                };
                let fg_class = if !fg.is_invalid() {
                    window_class_name(fg).unwrap_or_else(|| "Unknown".to_string())
                } else {
                    "None".to_string()
                };

                if state == QUNS_RUNNING_D3D_FULL_SCREEN {
                    // Ignore transient capture/overlay processes and user-whitelisted `never_pause_apps`.
                    if !is_ignored_process_name(&fg_proc)
                        && evaluate_app_rule_match(&fg_proc, pause_apps, never_pause_apps)
                            != AppRuleMatch::NeverPause
                    {
                        return ActivityDecision {
                            pause_all: true,
                            // Only release VRAM on single-monitor exclusive D3D; on multi-monitor keep
                            // other visible desktop monitors showing the frozen frame cleanly (0% GPU).
                            can_release_vram: total_monitors <= 1,
                            paused_monitors: HashSet::new(),
                            reason: format!("Exclusive D3D fullscreen ({fg_proc})"),
                            diagnostic: format!(
                                "quns=D3D_FULLSCREEN, fg_proc='{fg_proc}', fg_class='{fg_class}', monitors={total_monitors}"
                            ),
                        };
                    }
                }
                if state == QUNS_PRESENTATION_MODE {
                    return ActivityDecision {
                        pause_all: true,
                        can_release_vram: true,
                        paused_monitors: HashSet::new(),
                        reason: "Windows presentation mode".to_string(),
                        diagnostic: format!("quns=PRESENTATION_MODE, fg_proc='{fg_proc}', fg_class='{fg_class}'"),
                    };
                }
                if state == QUNS_NOT_PRESENT {
                    return ActivityDecision {
                        pause_all: true,
                        can_release_vram: true,
                        paused_monitors: HashSet::new(),
                        reason: "Screen locked / away".to_string(),
                        diagnostic: "quns=NOT_PRESENT (locked/away)".to_string(),
                    };
                }
            }
        }
    }

    // 2. Scan visible non-minimized non-cloaked opaque top-level windows per monitor
    //    (plus windowed `pause_apps` rules with zero extra syscalls when `pause_apps` is empty).
    let scan = scan_covered_monitors(mode, self_pid, pause_apps, never_pause_apps);

    if let Some(app_proc) = scan.forced_app_proc {
        let all_fullscreen =
            !scan.covered.is_empty() && scan.fullscreen.len() >= total_monitors;
        return ActivityDecision {
            pause_all: true,
            // Windowed apps leave desktop visible -> visible freeze (0% GPU, zero native-wallpaper flash).
            can_release_vram: all_fullscreen,
            paused_monitors: scan.covered,
            reason: format!("App pause rule ({app_proc})"),
            diagnostic: format!("pause_app='{app_proc}', visible_freeze={}", !all_fullscreen),
        };
    }

    if scan.covered.is_empty() {
        return ActivityDecision::active();
    }

    let pause_all = scan.covered.len() >= total_monitors;
    // Only release VRAM / hide WebView2 surfaces when EVERY monitor is truly occluded by a
    // fullscreen window (not merely maximized above a translucent Windows 11 taskbar).
    let can_release_vram = pause_all && scan.fullscreen.len() >= total_monitors;
    ActivityDecision {
        pause_all,
        can_release_vram,
        paused_monitors: scan.covered,
        reason: scan
            .reason
            .unwrap_or_else(|| "Fullscreen app active".to_string()),
        diagnostic: scan.diagnostics.join(" | "),
    }
}

struct MonitorScanResult {
    covered: HashSet<String>,
    fullscreen: HashSet<String>,
    reason: Option<String>,
    diagnostics: Vec<String>,
    forced_app_proc: Option<String>,
}

fn scan_covered_monitors(
    mode: PauseMode,
    self_pid: u32,
    pause_apps: &[String],
    never_pause_apps: &[String],
) -> MonitorScanResult {
    struct ScanCtx<'a> {
        mode: PauseMode,
        self_pid: u32,
        pause_apps: &'a [String],
        never_pause_apps: &'a [String],
        covered: HashSet<String>,
        fullscreen: HashSet<String>,
        reason: Option<String>,
        diagnostics: Vec<String>,
        forced_app_proc: Option<String>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut ScanCtx<'_>);
            if hwnd.is_invalid()
                || !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || is_window_cloaked(hwnd)
            {
                return BOOL(1);
            }

            // Ignore click-through transparent overlays AND zero-opacity / translucent layered windows
            // (Snipping Tool / Discord / RTSS / f.lux / screen dimmers) before any expensive syscall.
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if is_transparent_or_translucent_overlay(hwnd, ex_style) {
                return BOOL(1);
            }

            // Evaluate cheap monitor geometry FIRST so we only invoke `OpenProcess` on windows
            // that actually cover a monitor — UNLESS user explicitly configured windowed `pause_apps`.
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if !GetMonitorInfoW(hmon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
                return BOOL(1);
            }

            let is_fullscreen = ctx.mode != PauseMode::AlwaysRun
                && is_hwnd_true_fullscreen(hwnd, mi.monitorInfo.rcMonitor, mi.monitorInfo.rcWork);
            let is_maximized = ctx.mode == PauseMode::Maximized
                && (is_hwnd_covering_work_area(hwnd, mi.monitorInfo.rcWork)
                    || (IsZoomed(hwnd).as_bool()
                        && is_hwnd_mostly_covering_rect(hwnd, mi.monitorInfo.rcWork)));

            let check_windowed_rule =
                ctx.forced_app_proc.is_none() && !ctx.pause_apps.is_empty();

            if !(is_fullscreen || is_maximized || check_windowed_rule) {
                return BOOL(1);
            }

            if is_ignored_window(hwnd, ctx.self_pid) {
                return BOOL(1);
            }

            let proc_name =
                process_exe_name_for_hwnd(hwnd).unwrap_or_else(|| "App".to_string());
            let rule = evaluate_app_rule_match(&proc_name, ctx.pause_apps, ctx.never_pause_apps);

            if rule == AppRuleMatch::ForcePause && ctx.forced_app_proc.is_none() {
                // Ensure the window actually has visible area on screen (avoid 0x0 helper windows).
                if let Some(rc) = dwm_or_window_rect(hwnd)
                    && (rc.right - rc.left) >= 120
                    && (rc.bottom - rc.top) >= 80
                {
                    ctx.forced_app_proc = Some(proc_name.clone());
                }
            }

            if !(is_fullscreen || is_maximized) || rule == AppRuleMatch::NeverPause {
                return BOOL(1);
            }

            let nul = mi
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(mi.szDevice.len());
            let mon_name = String::from_utf16_lossy(&mi.szDevice[..nul]);

            let cls_name = window_class_name(hwnd).unwrap_or_else(|| "Unknown".to_string());
            if ctx.reason.is_none() {
                ctx.reason = Some(if is_fullscreen {
                    format!("Fullscreen active ({proc_name})")
                } else {
                    format!("Maximized window ({proc_name})")
                });
            }
            if is_fullscreen {
                ctx.fullscreen.insert(mon_name.clone());
            }
            if ctx.covered.insert(mon_name.clone()) {
                ctx.diagnostics.push(format!(
                    "monitor='{mon_name}' proc='{proc_name}' class='{cls_name}' kind={}",
                    if is_fullscreen { "fullscreen" } else { "maximized" }
                ));
            }

            BOOL(1)
        }
    }

    let mut ctx = ScanCtx {
        mode,
        self_pid,
        pause_apps,
        never_pause_apps,
        covered: HashSet::new(),
        fullscreen: HashSet::new(),
        reason: None,
        diagnostics: Vec::new(),
        forced_app_proc: None,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut ScanCtx<'_> as isize));
    }
    MonitorScanResult {
        covered: ctx.covered,
        fullscreen: ctx.fullscreen,
        reason: ctx.reason,
        diagnostics: ctx.diagnostics,
        forced_app_proc: ctx.forced_app_proc,
    }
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

unsafe fn is_hwnd_mostly_covering_rect(hwnd: HWND, work: RECT) -> bool {
    unsafe {
        let Some(rc) = dwm_or_window_rect(hwnd) else {
            return false;
        };
        let work_w = (work.right - work.left).max(0) as i64;
        let work_h = (work.bottom - work.top).max(0) as i64;
        let work_area = work_w * work_h;
        if work_area <= 0 {
            return false;
        }
        let ix = (rc.right.min(work.right) - rc.left.max(work.left)).max(0) as i64;
        let iy = (rc.bottom.min(work.bottom) - rc.top.max(work.top)).max(0) as i64;
        (ix * iy) * 100 >= work_area * 85
    }
}

fn current_exe_filename() -> Option<&'static str> {
    static SELF_EXE: OnceLock<Option<String>> = OnceLock::new();
    SELF_EXE
        .get_or_init(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        })
        .as_deref()
}

unsafe fn is_ourwallpaper_process(hwnd: HWND, self_pid: u32) -> bool {
    unsafe {
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == self_pid {
            return true;
        }
        process_exe_name_for_pid(pid).is_some_and(|exe| {
            exe.eq_ignore_ascii_case("ourwallpaper.exe")
                || current_exe_filename().is_some_and(|self_exe| exe.eq_ignore_ascii_case(self_exe))
        })
    }
}

/// Pure allow-list of transient Windows Shell, screen-capture, and overlay processes
/// that must NEVER trigger fullscreen Auto-Pause or hide the live wallpaper.
pub fn is_ignored_process_name(exe: &str) -> bool {
    matches!(
        exe.trim().to_ascii_lowercase().as_str(),
        "ourwallpaper.exe"
            | "explorer.exe"
            | "screenclippinghost.exe"
            | "snippingtool.exe"
            | "shellexperiencehost.exe"
            | "startmenuexperiencehost.exe"
            | "searchhost.exe"
            | "searchapp.exe"
            | "textinputhost.exe"
            | "lockapp.exe"
            | "gamebar.exe"
            | "nvidia overlay.exe"
            | "nvidia share.exe"
            | "rtss.exe"
            | "sharex.exe"
    )
}

unsafe fn is_transparent_or_translucent_overlay(hwnd: HWND, ex_style: u32) -> bool {
    if (ex_style & WS_EX_TRANSPARENT.0) != 0 {
        return true;
    }
    if (ex_style & WS_EX_LAYERED.0) != 0 {
        let mut color_key = COLORREF(0);
        let mut alpha: u8 = 255;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        let ok = unsafe {
            GetLayeredWindowAttributes(
                hwnd,
                Some(&mut color_key),
                Some(&mut alpha),
                Some(&mut flags),
            )
            .is_ok()
        };
        // Zero-opacity or semi-transparent layered capture/dimmer overlays must never pause desktop.
        if ok && (flags.0 & LWA_ALPHA.0) != 0 && alpha < 220 {
            return true;
        }
    }
    false
}

unsafe fn window_class_name(hwnd: HWND) -> Option<String> {
    let mut class_buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
    if len <= 0 {
        return None;
    }
    let safe_len = (len as usize).min(class_buf.len());
    Some(String::from_utf16_lossy(&class_buf[..safe_len]))
}

unsafe fn is_ignored_window(hwnd: HWND, self_pid: u32) -> bool {
    unsafe {
        if hwnd.is_invalid() {
            return true;
        }
        if is_ourwallpaper_process(hwnd, self_pid) {
            return true;
        }

        let class_name = window_class_name(hwnd);
        if let Some(ref cls) = class_name
            && matches!(
                cls.as_str(),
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
                    | "ScreenClippingHost"
            )
        {
            return true;
        }

        // Ignore Windows Shell, screenshot capture, and HUD/GPU overlay processes —
        // but still allow real File Explorer windows (`CabinetWClass`) to trigger pause when maximized/fullscreen.
        if let Some(exe) = process_exe_name_for_hwnd(hwnd) {
            if exe.eq_ignore_ascii_case("explorer.exe")
                && class_name.as_deref() == Some("CabinetWClass")
            {
                return false;
            }
            if is_ignored_process_name(&exe) {
                return true;
            }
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
        assert_eq!(sm.evaluate(false, false, ""), (false, false, String::new()));

        // 2. Occluded fullscreen game starts -> auto-paused with VRAM release allowed
        assert_eq!(
            sm.evaluate(true, true, "Fullscreen active (game.exe)"),
            (true, true, "Fullscreen active (game.exe)".to_string())
        );

        // 3. User clicks Tray "Resume Wallpaper" while auto-paused -> overrides cleanly without fighting!
        assert!(!sm.toggle(true, "Fullscreen active (game.exe)"));
        assert_eq!(
            sm.evaluate(true, true, "Fullscreen active (game.exe)"),
            (false, false, String::new())
        );

        // 4. Game exits (auto-pause clears), then Battery Pause starts -> paused WITHOUT releasing/hiding visible wallpaper!
        assert_eq!(sm.evaluate(false, false, ""), (false, false, String::new()));
        assert_eq!(
            sm.evaluate(true, false, "Running on Battery power"),
            (true, false, "Running on Battery power".to_string())
        );

        // 5. Desktop visible -> user manually pauses -> paused with can_release_vram = false (visible frozen frame!)
        assert_eq!(sm.evaluate(false, false, ""), (false, false, String::new()));
        assert!(sm.toggle(false, ""));
        assert_eq!(
            sm.evaluate(false, false, ""),
            (true, false, "Manually paused".to_string())
        );
        sm.clear_manual_pause();
        assert_eq!(sm.evaluate(false, false, ""), (false, false, String::new()));
    }

    #[test]
    fn auto_pause_debounces_500ms_ignores_overlays_and_tracks_monitors_independently() {
        // Ignored shell/capture/overlay processes must NEVER trigger Auto-Pause
        for proc in [
            "SnippingTool.exe",
            "ScreenClippingHost.exe",
            "ShellExperienceHost.exe",
            "StartMenuExperienceHost.exe",
            "SearchHost.exe",
            "SearchApp.exe",
            "TextInputHost.exe",
            "LockApp.exe",
            "GameBar.exe",
            "NVIDIA Overlay.exe",
            "NVIDIA Share.exe",
            "RTSS.exe",
            "ShareX.exe",
            "ourwallpaper.exe",
        ] {
            assert!(
                is_ignored_process_name(proc),
                "Expected overlay/capture process '{proc}' to be ignored"
            );
        }
        assert!(!is_ignored_process_name("Cyberpunk2077.exe"));
        assert!(!is_ignored_process_name("vlc.exe"));

        // 500ms debounce rejects transient popups and only pauses the covered monitor on dual-monitor setups
        let mut debouncer = AutoPauseDebouncer::new(AUTO_PAUSE_DEBOUNCE);
        let t0 = Instant::now();
        let mon2_only = ActivityDecision {
            pause_all: false,
            can_release_vram: false,
            paused_monitors: HashSet::from([r"\\.\DISPLAY2".to_string()]),
            reason: "Fullscreen active (chrome.exe)".to_string(),
            diagnostic: "monitor='\\\\.\\DISPLAY2' proc='chrome.exe'".to_string(),
        };

        // At t=0ms and t=350ms -> still active (not yet confirmed for 500ms)
        let d0 = debouncer.filter(mon2_only.clone(), t0);
        assert!(!d0.pause_all && d0.paused_monitors.is_empty());
        let d1 = debouncer.filter(mon2_only.clone(), t0 + Duration::from_millis(350));
        assert!(!d1.pause_all && d1.paused_monitors.is_empty());

        // Transient popup vanishes at t=400ms -> resets debounce timer completely!
        let cleared = debouncer.filter(ActivityDecision::active(), t0 + Duration::from_millis(400));
        assert!(!cleared.pause_all && cleared.paused_monitors.is_empty());
        let restart = debouncer.filter(mon2_only.clone(), t0 + Duration::from_millis(550));
        assert!(!restart.pause_all && restart.paused_monitors.is_empty());

        // Sustained for >= 500ms on Monitor 2 ONLY -> pauses ONLY Monitor 2; Monitor 1 stays active & rendering!
        let confirmed = debouncer.filter(mon2_only, t0 + Duration::from_millis(1100));
        assert!(!confirmed.pause_all);
        assert!(!confirmed.can_release_vram);
        assert!(confirmed.paused_monitors.contains(r"\\.\DISPLAY2"));
        assert!(!confirmed.paused_monitors.contains(r"\\.\DISPLAY1"));

        // Uncovering resumes instantaneously (0 ms delay)
        let resumed = debouncer.filter(ActivityDecision::active(), t0 + Duration::from_millis(1110));
        assert!(!resumed.pause_all && resumed.paused_monitors.is_empty());
    }

    #[test]
    fn per_app_pause_and_never_pause_rules_match_case_insensitively() {
        let pause = vec![
            "blender.exe".to_string(),
            "obs64.exe".to_string(),
            "Adobe Premiere Pro.exe".to_string(),
        ];
        let never = vec!["discord.exe".to_string(), "obs64.exe".to_string()];

        assert_eq!(
            evaluate_app_rule_match("BLENDER.EXE", &pause, &never),
            AppRuleMatch::ForcePause
        );
        assert_eq!(
            evaluate_app_rule_match("adobe premiere pro.exe", &pause, &never),
            AppRuleMatch::ForcePause
        );
        assert_eq!(
            evaluate_app_rule_match("Discord.exe", &pause, &never),
            AppRuleMatch::NeverPause
        );
        // If present in both lists, `never_pause_apps` takes deterministic precedence
        assert_eq!(
            evaluate_app_rule_match("OBS64.EXE", &pause, &never),
            AppRuleMatch::NeverPause
        );
        assert_eq!(
            evaluate_app_rule_match("chrome.exe", &pause, &never),
            AppRuleMatch::Normal
        );
    }
}
