use crate::config::PauseMode;
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Shell::{
    QUNS_NOT_PRESENT, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GWL_STYLE, GetClassNameW, GetForegroundWindow,
    GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, WS_CAPTION, WS_EX_LAYERED, WS_EX_TRANSPARENT,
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
    /// Per-monitor device names that currently have at least one visible non-desktop application
    /// window open (used by opt-in Smart Focus Blur / Dim).
    pub occupied_monitors: HashSet<String>,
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
            occupied_monitors: HashSet::new(),
            reason: "Desktop visible".to_string(),
            diagnostic: String::new(),
        }
    }
}

/// Pure wrapping-safe millisecond delta for Win32 32-bit `GetTickCount` vs `LASTINPUTINFO.dwTime`
/// (handles 49.7-day uptime rollover cleanly).
pub fn compute_idle_elapsed_ms(now_tick: u32, last_input_tick: u32) -> u32 {
    now_tick.wrapping_sub(last_input_tick)
}

/// Query Windows keyboard/mouse inactivity duration via `GetLastInputInfo`.
pub fn system_idle_duration() -> Duration {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    unsafe {
        if GetLastInputInfo(&mut info).as_bool() {
            let now = GetTickCount();
            return Duration::from_millis(u64::from(compute_idle_elapsed_ms(now, info.dwTime)));
        }
    }
    Duration::ZERO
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
            return ActivityDecision {
                occupied_monitors: raw.occupied_monitors,
                ..ActivityDecision::active()
            };
        }

        ActivityDecision {
            pause_all: confirmed_all,
            can_release_vram: confirmed_all && raw.can_release_vram,
            paused_monitors: confirmed_monitors,
            occupied_monitors: raw.occupied_monitors,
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
    hidden: Option<&'static str>,
    suppressed_auto_reason: Option<String>,
}

impl PauseStateMachine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_visibility(&mut self, (locked, off): (bool, bool)) {
        self.hidden = if locked { Some("Session locked") }
            else if off { Some("Display off") } else { None };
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
        if self.hidden.is_some() { return true; }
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

    /// Returns `true` when the user explicitly clicked Resume while an auto-pause rule was active.
    pub fn is_auto_suppressed(&self) -> bool {
        self.suppressed_auto_reason.is_some()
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
        if let Some(reason) = self.hidden {
            return (true, true, reason.to_owned());
        }
        if !auto_pause_all || self.suppressed_auto_reason.as_deref() != Some(auto_reason) {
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

    #[allow(clippy::too_many_arguments)]
    pub fn poll(
        &mut self,
        mode: PauseMode,
        keep_others_running: bool,
        pause_on_battery: bool,
        total_monitors: usize,
        pause_apps: &[String],
        never_pause_apps: &[String],
        track_focus_blur: bool,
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
            keep_others_running,
            pause_on_battery,
            total_monitors.max(1),
            self.self_pid,
            pause_apps,
            never_pause_apps,
            track_focus_blur,
        );
        self.last_decision = self.debouncer.filter(raw, now);
        &self.last_decision
    }

    /// Report confirmed physical coverage even when global pause has released the
    /// renderer resources, or Span All is still presenting one shared surface.
    pub(crate) fn covered_monitors(&self, suppressed: bool) -> Vec<String> {
        if suppressed { return Vec::new(); }
        let mut names: Vec<_> = self.last_decision.paused_monitors.iter().cloned().collect();
        names.sort();
        names
    }

    /// Sample new shell geometry immediately without restarting the confirmation
    /// timer for a still-covered display. The next scan drops uncovered IDs.
    pub fn refresh_shell(&mut self) {
        self.last_poll = None;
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
    // BatteryFlag is a bit mask. No-system-battery can coexist with other flags.
    let has_battery = battery_flag & 0x80 == 0;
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

fn matches_app_rule_entry(exe_lower: &str, title_lower: &str, rule: &str) -> bool {
    if let Some(title) = rule.strip_prefix("title:") {
        return title.chars().count() >= 3 && title_lower.contains(title);
    }
    let r = rule.trim().to_ascii_lowercase();
    if r.is_empty() {
        return false;
    }
    if !exe_lower.is_empty() {
        if exe_lower == r {
            return true;
        }
        if !r.ends_with(".exe") && exe_lower == format!("{r}.exe") {
            return true;
        }
    }
    // Window-title substring fallback (covers kernel anti-cheat games like Vanguard, EAC,
    // BattlEye where `OpenProcess` returns AccessDenied and exe_name cannot be queried).
    if !title_lower.is_empty() {
        let stem = r.strip_suffix(".exe").unwrap_or(&r).trim();
        if stem.chars().count() >= 3 && title_lower.contains(stem) {
            return true;
        }
    }
    false
}

/// Evaluate user per-app pause/exclude rules case-insensitively (`never_pause_apps` takes precedence).
#[cfg(test)]
pub fn evaluate_app_rule_match(
    exe_name: &str,
    pause_apps: &[String],
    never_pause_apps: &[String],
) -> AppRuleMatch {
    evaluate_app_rule_match_with_title(exe_name, "", pause_apps, never_pause_apps)
}

/// Evaluate user per-app pause/exclude rules against both process executable name and window title
/// (`never_pause_apps` takes precedence). Enables matching protected kernel anti-cheat games
/// (Vanguard, EAC, BattlEye) without elevation.
pub fn evaluate_app_rule_match_with_title(
    exe_name: &str,
    window_title: &str,
    pause_apps: &[String],
    never_pause_apps: &[String],
) -> AppRuleMatch {
    let exe_lower = exe_name.trim().to_ascii_lowercase();
    let title_lower = window_title.trim().to_lowercase();
    if exe_lower.is_empty() && title_lower.is_empty() {
        return AppRuleMatch::Normal;
    }
    if never_pause_apps
        .iter()
        .any(|r| matches_app_rule_entry(&exe_lower, &title_lower, r))
    {
        return AppRuleMatch::NeverPause;
    }
    if pause_apps
        .iter()
        .any(|r| matches_app_rule_entry(&exe_lower, &title_lower, r))
    {
        return AppRuleMatch::ForcePause;
    }
    AppRuleMatch::Normal
}

/// Classify pause behavior from per-monitor scan results:
/// - Any true fullscreen / borderless-fullscreen app or game triggers `pause_all = true` so
///   4K video decoding & disk reads drop to `0.0 MB/s` / `0% CPU` even on multi-monitor setups.
/// - `can_release_vram` is `true` ONLY when EVERY monitor is occluded by fullscreen windows;
///   when a secondary monitor remains visible, it stays cleanly frozen on its last presented
///   frame (zero native-wallpaper flash) while occluded monitors release their GPU textures
///   and all Media Foundation decoders unload cleanly.
/// - `keep_others_running` pauses only covered monitors until all of them are covered.
///   Otherwise one covered monitor, fullscreen or maximized, pauses them all.
pub fn classify_scan_pause_decision(
    covered_count: usize,
    fullscreen_count: usize,
    total_monitors: usize,
    keep_others_running: bool,
) -> (bool, bool) {
    let total = total_monitors.max(1);
    let pause_all = (covered_count > 0 && !keep_others_running) || covered_count >= total;
    let can_release_vram = pause_all && fullscreen_count >= total;
    (pause_all, can_release_vram)
}

/// Decide `(pause_all, can_release_vram)` for an exclusive D3D fullscreen session
/// (`QUNS_RUNNING_D3D_FULL_SCREEN`):
/// - Any active forced per-app pause rule (`pause_apps`) ALWAYS pauses all displays, even when
///   `keep_others_running` is enabled.
/// - Without a known covered display (`covered_count == 0`), pause everything rather than nothing.
/// - Only when `keep_others_running` is enabled, no forced per-app rule is active, and at least one
///   display remains uncovered (`0 < covered_count < total_monitors`) can uncovered displays keep playing.
pub fn classify_exclusive_d3d_pause_decision(
    covered_count: usize,
    fullscreen_count: usize,
    total_monitors: usize,
    keep_others_running: bool,
    forced_app_active: bool,
) -> (bool, bool) {
    let total = total_monitors.max(1);
    let all_occluded = total <= 1 || fullscreen_count >= total;
    let others_visible =
        !forced_app_active && keep_others_running && covered_count > 0 && covered_count < total;
    (!others_visible, all_occluded)
}

/// Pure geometry check determining whether window rect `rc` covers monitor `mon` in fullscreen /
/// borderless-windowed mode (using `±8px` border tolerance or `>= 98%` area coverage).
pub fn rect_covers_monitor_fullscreen(
    rc: RECT,
    mon: RECT,
    work: RECT,
    has_caption: bool,
    is_zoomed: bool,
) -> bool {
    let mw = i64::from(mon.right) - i64::from(mon.left);
    let mh = i64::from(mon.bottom) - i64::from(mon.top);
    if mw <= 0 || mh <= 0 {
        return false;
    }

    let covers_edges = i64::from(rc.left) <= i64::from(mon.left) + 8
        && i64::from(rc.top) <= i64::from(mon.top) + 8
        && i64::from(rc.right) >= i64::from(mon.right) - 8
        && i64::from(rc.bottom) >= i64::from(mon.bottom) - 8;
    let ix = (i64::from(rc.right.min(mon.right)) - i64::from(rc.left.max(mon.left))).max(0);
    let iy = (i64::from(rc.bottom.min(mon.bottom)) - i64::from(rc.top.max(mon.top))).max(0);
    let covers_area =
        ix.saturating_mul(iy).saturating_mul(100) >= mw.saturating_mul(mh).saturating_mul(98);

    if !(covers_edges || covers_area) {
        return false;
    }

    let monitor_has_taskbar = work.left != mon.left
        || work.top != mon.top
        || work.right != mon.right
        || work.bottom != mon.bottom;
    if monitor_has_taskbar {
        // A maximized window on a 4K desktop can fill over 98% without covering
        // the taskbar. Check the reserved edges separately, allowing for resize borders.
        let reaches = |inset: i64, gap: i64| inset <= 0 || gap <= 8.min(inset / 2);
        return reaches(i64::from(work.left) - i64::from(mon.left), i64::from(rc.left) - i64::from(mon.left))
            && reaches(i64::from(work.top) - i64::from(mon.top), i64::from(rc.top) - i64::from(mon.top))
            && reaches(i64::from(mon.right) - i64::from(work.right), i64::from(mon.right) - i64::from(rc.right))
            && reaches(i64::from(mon.bottom) - i64::from(work.bottom), i64::from(mon.bottom) - i64::from(rc.bottom));
    }

    // No taskbar on this monitor (`work == mon`):
    // - Borderless windows (`!has_caption`) or non-zoomed full-monitor windows are fullscreen.
    // - Many DX12/Vulkan/SDL/GLFW borderless games keep `WS_CAPTION | WS_MAXIMIZE` with
    //   `WM_NCCALCSIZE` and exact/oversized monitor bounds (`rc == mon` or larger without titlebar frame).
    if !has_caption || !is_zoomed {
        return true;
    }
    rc.left <= mon.left && rc.top <= mon.top && rc.right >= mon.right && rc.bottom >= mon.bottom
}

#[allow(clippy::too_many_arguments)]
fn evaluate_desktop_activity(
    mode: PauseMode,
    keep_others_running: bool,
    pause_on_battery: bool,
    total_monitors: usize,
    self_pid: u32,
    pause_apps: &[String],
    never_pause_apps: &[String],
    track_focus_blur: bool,
) -> ActivityDecision {
    // 0. Battery / Windows Power Saver check (honored even if PauseMode == AlwaysRun or UI is focused).
    // Desktop stays visible to the user -> `can_release_vram = false` (freeze last frame visibly!).
    if let Some(reason) = check_battery_or_power_saver(pause_on_battery) {
        return ActivityDecision {
            pause_all: true,
            can_release_vram: false,
            paused_monitors: HashSet::new(),
            occupied_monitors: HashSet::new(),
            reason: reason.to_string(),
            diagnostic: format!("power_state='{reason}', monitors=all (visible freeze)"),
        };
    }

    if mode == PauseMode::AlwaysRun && pause_apps.is_empty() && !track_focus_blur {
        return ActivityDecision::active();
    }

    let fg_is_ourwallpaper = unsafe {
        let fg = GetForegroundWindow();
        !fg.is_invalid() && is_ourwallpaper_process(fg, self_pid)
    };

    // 1. Reliable Shell notification states ONLY (exclusive D3D fullscreen, presentation mode, lock screen).
    // Intentionally excludes QUNS_BUSY (2) which fires falsely on Win11 Focus Assist / DND.
    if mode != PauseMode::AlwaysRun && !fg_is_ourwallpaper {
        unsafe {
            if let Ok(state) = SHQueryUserNotificationState() {
                let fg = GetForegroundWindow();
                let fg_title = if !fg.is_invalid() {
                    window_title_for_hwnd(fg).unwrap_or_default()
                } else {
                    String::new()
                };
                let fg_proc = if !fg.is_invalid() {
                    process_exe_name_for_hwnd(fg)
                        .or_else(|| compact_title_label(&fg_title))
                        .unwrap_or_else(|| "Unknown".to_string())
                } else {
                    "None".to_string()
                };
                let fg_class = if !fg.is_invalid() {
                    window_class_name(fg).unwrap_or_else(|| "Unknown".to_string())
                } else {
                    "None".to_string()
                };

                if state == QUNS_RUNNING_D3D_FULL_SCREEN {
                    // Do NOT discard genuine exclusive D3D fullscreen merely because an overlay
                    // (NVIDIA Overlay / GameBar / RTSS) briefly held focus; only skip if user
                    // explicitly whitelisted the foreground process or window title in `never_pause_apps`.
                    let fg_rule = evaluate_app_rule_match_with_title(
                        &fg_proc,
                        &fg_title,
                        pause_apps,
                        never_pause_apps,
                    );
                    if fg_rule != AppRuleMatch::NeverPause {
                        let scan = scan_covered_monitors(
                            mode,
                            self_pid,
                            pause_apps,
                            never_pause_apps,
                            track_focus_blur,
                        );
                        let forced_app = scan.forced_app_proc.or_else(|| {
                            (fg_rule == AppRuleMatch::ForcePause).then(|| fg_proc.clone())
                        });
                        let (pause_all, can_release_vram) = classify_exclusive_d3d_pause_decision(
                            scan.covered.len(),
                            scan.fullscreen.len(),
                            total_monitors,
                            keep_others_running,
                            forced_app.is_some(),
                        );
                        let reason = if let Some(ref app_proc) = forced_app {
                            format!("App pause rule ({app_proc})")
                        } else {
                            format!("Exclusive D3D fullscreen ({fg_proc})")
                        };
                        return ActivityDecision {
                            pause_all,
                            can_release_vram,
                            paused_monitors: scan.covered,
                            occupied_monitors: scan.occupied,
                            reason,
                            diagnostic: format!(
                                "quns=D3D_FULLSCREEN, fg_proc='{fg_proc}', fg_class='{fg_class}', forced_app={forced_app:?}, monitors={total_monitors}"
                            ),
                        };
                    }
                }
                if state == QUNS_PRESENTATION_MODE {
                    return ActivityDecision {
                        pause_all: true,
                        can_release_vram: true,
                        paused_monitors: HashSet::new(),
                        occupied_monitors: HashSet::new(),
                        reason: "Windows presentation mode".to_string(),
                        diagnostic: format!("quns=PRESENTATION_MODE, fg_proc='{fg_proc}', fg_class='{fg_class}'"),
                    };
                }
                if state == QUNS_NOT_PRESENT {
                    return ActivityDecision {
                        pause_all: true,
                        can_release_vram: true,
                        paused_monitors: HashSet::new(),
                        occupied_monitors: HashSet::new(),
                        reason: "Screen locked / away".to_string(),
                        diagnostic: "quns=NOT_PRESENT (locked/away)".to_string(),
                    };
                }
            }
        }
    }

    // 2. Scan visible non-minimized non-cloaked opaque top-level windows across ALL monitors
    //    (including multi-monitor spanning windows, windowed `pause_apps` rules, and Focus Blur occupancy).
    let scan = scan_covered_monitors(mode, self_pid, pause_apps, never_pause_apps, track_focus_blur);

    if let Some(app_proc) = scan.forced_app_proc {
        let all_fullscreen =
            !scan.covered.is_empty() && scan.fullscreen.len() >= total_monitors;
        return ActivityDecision {
            pause_all: true,
            // Windowed apps leave desktop visible -> visible freeze (0% GPU, zero native-wallpaper flash).
            can_release_vram: all_fullscreen,
            paused_monitors: scan.covered,
            occupied_monitors: scan.occupied,
            reason: format!("App pause rule ({app_proc})"),
            diagnostic: format!("pause_app='{app_proc}', visible_freeze={}", !all_fullscreen),
        };
    }

    if scan.covered.is_empty() {
        return ActivityDecision {
            occupied_monitors: scan.occupied,
            ..ActivityDecision::active()
        };
    }

    // When the user is actively interacting with OurWallpaper Control Panel on one screen,
    // still pause any OTHER monitor occluded by a fullscreen game, without pausing the active UI preview.
    if fg_is_ourwallpaper {
        return ActivityDecision {
            pause_all: false,
            can_release_vram: false,
            paused_monitors: scan.covered,
            occupied_monitors: scan.occupied,
            reason: scan
                .reason
                .unwrap_or_else(|| "Fullscreen app active".to_string()),
            diagnostic: scan.diagnostics.join(" | "),
        };
    }

    let (pause_all, can_release_vram) =
        classify_scan_pause_decision(
            scan.covered.len(), scan.fullscreen.len(), total_monitors, keep_others_running);
    ActivityDecision {
        pause_all,
        can_release_vram,
        paused_monitors: scan.covered,
        occupied_monitors: scan.occupied,
        reason: scan
            .reason
            .unwrap_or_else(|| "Fullscreen app active".to_string()),
        diagnostic: scan.diagnostics.join(" | "),
    }
}

struct MonitorRectInfo {
    name: String,
    mon: RECT,
    work: RECT,
}

fn enumerate_monitor_rects() -> Vec<MonitorRectInfo> {
    unsafe extern "system" fn mon_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        unsafe {
            let out = &mut *(lparam.0 as *mut Vec<MonitorRectInfo>);
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(hmon, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
                let nul = mi
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(mi.szDevice.len());
                let name = String::from_utf16_lossy(&mi.szDevice[..nul]);
                out.push(MonitorRectInfo {
                    name,
                    mon: mi.monitorInfo.rcMonitor,
                    work: mi.monitorInfo.rcWork,
                });
            }
            BOOL(1)
        }
    }
    let mut monitors = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(mon_cb),
            LPARAM(&mut monitors as *mut Vec<MonitorRectInfo> as isize),
        );
    }
    monitors
}

struct MonitorScanResult {
    covered: HashSet<String>,
    fullscreen: HashSet<String>,
    occupied: HashSet<String>,
    reason: Option<String>,
    diagnostics: Vec<String>,
    forced_app_proc: Option<String>,
}

fn rect_intersects_monitor(rc: RECT, mon: RECT) -> bool {
    let ix = (i64::from(rc.right.min(mon.right)) - i64::from(rc.left.max(mon.left))).max(0);
    let iy = (i64::from(rc.bottom.min(mon.bottom)) - i64::from(rc.top.max(mon.top))).max(0);
    ix >= 80 && iy >= 60
}

fn scan_covered_monitors(
    mode: PauseMode,
    self_pid: u32,
    pause_apps: &[String],
    never_pause_apps: &[String],
    track_focus_blur: bool,
) -> MonitorScanResult {
    let monitors = enumerate_monitor_rects();
    struct ScanCtx<'a> {
        mode: PauseMode,
        self_pid: u32,
        monitors: &'a [MonitorRectInfo],
        pause_apps: &'a [String],
        never_pause_apps: &'a [String],
        track_focus_blur: bool,
        covered: HashSet<String>,
        fullscreen: HashSet<String>,
        occupied: HashSet<String>,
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

            let Some(rc) = dwm_or_window_rect(hwnd) else {
                return BOOL(1);
            };
            let win_w = i64::from(rc.right) - i64::from(rc.left);
            let win_h = i64::from(rc.bottom) - i64::from(rc.top);
            if win_w < 120 || win_h < 80 {
                return BOOL(1);
            }

            // Evaluate cheap geometry across ALL monitors FIRST (handles multi-monitor spanning games too!).
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
            let is_zoomed = IsZoomed(hwnd).as_bool();

            let mut matched_monitors: Vec<(&str, bool)> = Vec::new();
            let mut intersected_monitors: Vec<&str> = Vec::new();
            for m in ctx.monitors {
                if ctx.mode != PauseMode::AlwaysRun {
                    let is_fs = rect_covers_monitor_fullscreen(
                        rc,
                        m.mon,
                        m.work,
                        has_caption,
                        is_zoomed,
                    );
                    let is_max = !is_fs
                        && ctx.mode == PauseMode::Maximized
                        && (rect_covers_work_area(rc, m.work)
                            || (is_zoomed && rect_mostly_covers_work_area(rc, m.work)));
                    if is_fs || is_max {
                        matched_monitors.push((m.name.as_str(), is_fs));
                    }
                }
                if ctx.track_focus_blur && rect_intersects_monitor(rc, m.mon) {
                    intersected_monitors.push(m.name.as_str());
                }
            }

            let check_windowed_rule =
                ctx.forced_app_proc.is_none() && !ctx.pause_apps.is_empty();

            if matched_monitors.is_empty() && intersected_monitors.is_empty() && !check_windowed_rule {
                return BOOL(1);
            }

            // Resolve class name & process name ONCE per candidate HWND (zero duplicate Win32 syscalls!).
            let mut pid = 0u32;
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == ctx.self_pid {
                return BOOL(1);
            }
            let cls_name = window_class_name(hwnd).unwrap_or_else(|| "Unknown".to_string());
            if is_ignored_window_class(&cls_name) {
                return BOOL(1);
            }
            let proc_opt = if pid != 0 {
                process_exe_name_for_pid(pid)
            } else {
                None
            };
            if let Some(ref exe) = proc_opt {
                if is_self_exe_name(exe) {
                    return BOOL(1);
                }
                let is_explorer_file_window =
                    exe.eq_ignore_ascii_case("explorer.exe") && cls_name == "CabinetWClass";
                if !is_explorer_file_window && is_ignored_process_name(exe) {
                    return BOOL(1);
                }
            }

            // Any genuine visible non-shell app window marks its intersecting monitor(s) as occupied
            // for Smart Focus Blur / Dim.
            for mon_name in intersected_monitors {
                ctx.occupied.insert(mon_name.to_string());
            }

            if matched_monitors.is_empty() && !check_windowed_rule {
                return BOOL(1);
            }

            let win_title = if proc_opt.is_none()
                || !ctx.pause_apps.is_empty()
                || !ctx.never_pause_apps.is_empty()
            {
                window_title_for_hwnd(hwnd).unwrap_or_default()
            } else {
                String::new()
            };
            let proc_name = proc_opt
                .or_else(|| compact_title_label(&win_title))
                .unwrap_or_else(|| "App".to_string());
            let rule = evaluate_app_rule_match_with_title(
                &proc_name,
                &win_title,
                ctx.pause_apps,
                ctx.never_pause_apps,
            );

            if rule == AppRuleMatch::ForcePause && ctx.forced_app_proc.is_none() {
                ctx.forced_app_proc = Some(proc_name.clone());
            }

            if matched_monitors.is_empty() || rule == AppRuleMatch::NeverPause {
                return BOOL(1);
            }

            for (mon_name, is_fullscreen) in matched_monitors {
                if ctx.reason.is_none() {
                    ctx.reason = Some(if is_fullscreen {
                        format!("Fullscreen active ({proc_name})")
                    } else {
                        format!("Maximized window ({proc_name})")
                    });
                }
                if is_fullscreen {
                    ctx.fullscreen.insert(mon_name.to_string());
                }
                if ctx.covered.insert(mon_name.to_string()) {
                    ctx.diagnostics.push(format!(
                        "monitor='{mon_name}' proc='{proc_name}' class='{cls_name}' kind={}",
                        if is_fullscreen { "fullscreen" } else { "maximized" }
                    ));
                }
            }

            BOOL(1)
        }
    }

    let mut ctx = ScanCtx {
        mode,
        self_pid,
        monitors: &monitors,
        pause_apps,
        never_pause_apps,
        track_focus_blur,
        covered: HashSet::new(),
        fullscreen: HashSet::new(),
        occupied: HashSet::new(),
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
        occupied: ctx.occupied,
        reason: ctx.reason,
        diagnostics: ctx.diagnostics,
        forced_app_proc: ctx.forced_app_proc,
    }
}

fn rect_covers_work_area(rc: RECT, work: RECT) -> bool {
    i64::from(rc.left) <= i64::from(work.left) + 4
        && i64::from(rc.top) <= i64::from(work.top) + 4
        && i64::from(rc.right) >= i64::from(work.right) - 4
        && i64::from(rc.bottom) >= i64::from(work.bottom) - 4
}

fn rect_mostly_covers_work_area(rc: RECT, work: RECT) -> bool {
    let work_w = (i64::from(work.right) - i64::from(work.left)).max(0);
    let work_h = (i64::from(work.bottom) - i64::from(work.top)).max(0);
    let work_area = work_w.saturating_mul(work_h);
    if work_area <= 0 {
        return false;
    }
    let ix = (i64::from(rc.right.min(work.right)) - i64::from(rc.left.max(work.left))).max(0);
    let iy = (i64::from(rc.bottom.min(work.bottom)) - i64::from(rc.top.max(work.top))).max(0);
    ix.saturating_mul(iy).saturating_mul(100) >= work_area.saturating_mul(85)
}

fn compact_title_label(title: &str) -> Option<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out: String = trimmed.chars().take(32).collect();
    if trimmed.chars().count() > 32 {
        out.push('…');
    }
    Some(out)
}

fn window_text(buf: &[u16], len: i32) -> Option<String> {
    let text = buf.get(..usize::try_from(len).ok()?)?;
    let text = text.split(|&c| c == 0).next()?;
    (!text.is_empty()).then(|| String::from_utf16_lossy(text))
}

unsafe fn window_title_for_hwnd(hwnd: HWND) -> Option<String> {
    if hwnd.0.is_null() {
        return None;
    }
    let mut buf = [0u16; 256];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if let Some(s) = window_text(&buf, len) {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn is_self_exe_name(exe: &str) -> bool {
    exe.eq_ignore_ascii_case("ourwallpaper.exe")
        || current_exe_filename().is_some_and(|self_exe| exe.eq_ignore_ascii_case(self_exe))
}

fn is_ignored_window_class(cls: &str) -> bool {
    matches!(
        cls,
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
    if hwnd.0.is_null() {
        return None;
    }
    let mut class_buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
    window_text(&class_buf, len)
}

        // Keep `is_ignored_window` helper cleanly retired since `enum_proc` checks class & exe once.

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
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        // SAFETY: OpenProcess returned an owned handle. The query only borrows it.
        let _owner = OwnedHandle::from_raw_handle(handle.0);
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        if !ok || len == 0 {
            return None;
        }
        let full = window_text(&buf, i32::try_from(len).ok()?)?;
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
    fn win32_text_respects_lengths_and_nul() {
        let text = [0x645, 0, 65];
        assert_eq!(window_text(&text, 3).as_deref(), Some("م"));
        for invalid in [-1, 0, 4] {
            assert!(window_text(&text, invalid).is_none());
        }
        assert_eq!(window_text(&[0xd800], 1).as_deref(), Some("�"));
    }

    #[test]
    fn ipc_coverage_survives_global_pause_and_partial_span_until_resume() {
        let mut monitor = ActivityMonitor::new();
        monitor.last_decision.pause_all = true;
        monitor.last_decision.paused_monitors = HashSet::from(["B".into(), "A".into()]);
        assert_eq!(monitor.covered_monitors(false), ["A", "B"]);
        assert!(monitor.covered_monitors(true).is_empty());
        monitor.last_decision.pause_all = false;
        monitor.last_decision.paused_monitors.remove("A");
        assert_eq!(monitor.covered_monitors(false), ["B"]);
        monitor.last_decision = ActivityDecision::active();
        assert!(monitor.covered_monitors(false).is_empty());
    }

    #[test]
    fn shell_refresh_keeps_confirmed_coverage_but_resumes_immediately_on_uncover() {
        let mut monitor = ActivityMonitor::new();
        let t = Instant::now();
        let covered = || ActivityDecision {
            pause_all: true, can_release_vram: true,
            paused_monitors: HashSet::from(["monitor".into()]),
            ..ActivityDecision::active()
        };
        assert!(!monitor.debouncer.filter(covered(), t).pause_all);
        let later = t + Duration::from_secs(1);
        assert!(monitor.debouncer.filter(covered(), later).pause_all);
        monitor.last_poll = Some(later);
        monitor.refresh_shell();
        assert!(monitor.last_poll.is_none());
        assert!(monitor.debouncer.filter(covered(), later).pause_all);
        assert!(!monitor.debouncer.filter(ActivityDecision::active(), later).pause_all);
        assert!(!monitor.debouncer.filter(covered(), later).pause_all);
    }

    #[test]
    fn power_pause_handles_battery_power_saver_ac_and_desktop_pc() {
        // Toggle disabled -> never pauses
        assert_eq!(evaluate_power_pause(false, 0, 1, 1), None);

        // Laptop on AC power, normal mode -> active
        assert_eq!(evaluate_power_pause(true, 1, 1, 0), None);

        // Desktop PC with no battery (battery_flag = 128) -> never falsely pauses
        assert_eq!(evaluate_power_pause(true, 0, 128, 0), None);
        assert_eq!(evaluate_power_pause(true, 0, 0x81, 0), None);
        assert_eq!(evaluate_power_pause(true, 0, 255, 0), None);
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
            occupied_monitors: HashSet::new(),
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

    #[test]
    fn maximized_4k_windows_leave_the_taskbar_visible() {
        let mon = RECT { left: -3840, top: 0, right: 0, bottom: 2160 };
        for work in [
            RECT { bottom: 2120, ..mon },
            RECT { top: 40, ..mon },
            RECT { left: -3800, ..mon },
            RECT { right: -40, ..mon },
        ] {
            assert!(!rect_covers_monitor_fullscreen(work, mon, work, true, true));
            assert!(rect_covers_monitor_fullscreen(mon, mon, work, false, false));
            assert!(rect_covers_work_area(work, work));
        }
    }

    #[test]
    fn borderless_and_multimonitor_gaming_pause_stops_decoding_without_flashing_desktop() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        let work = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1392,
        };
        // Normal maximized window stopping above taskbar -> NOT fullscreen
        assert!(!rect_covers_monitor_fullscreen(work, mon, work, true, true));
        // Borderless game covering full monitor with 4px offset -> IS fullscreen
        let borderless_offset = RECT {
            left: 4,
            top: 0,
            right: 2556,
            bottom: 1440,
        };
        assert!(rect_covers_monitor_fullscreen(
            borderless_offset,
            mon,
            work,
            true,
            false
        ));
        // Secondary monitor without taskbar (`work == mon`): borderless DX12 game with WS_CAPTION|WS_MAXIMIZE
        assert!(rect_covers_monitor_fullscreen(mon, mon, mon, true, true));

        // Dual-monitor gaming (1 of 2 monitors has fullscreen game):
        // pauses ALL decoding/disk reads (`pause_all = true`) while keeping secondary monitor visibly
        // frozen (`can_release_vram = false`) so native Windows wallpaper never flashes!
        assert_eq!(classify_scan_pause_decision(1, 1, 2, false), (true, false));
        // Both monitors occluded by fullscreen apps -> full VRAM release allowed
        assert_eq!(classify_scan_pause_decision(2, 2, 2, false), (true, true));
        // Single-monitor fullscreen game -> pause_all + full VRAM release
        assert_eq!(classify_scan_pause_decision(1, 1, 1, false), (true, true));
        // One maximized (non-fullscreen) window follows the same setting
        assert_eq!(classify_scan_pause_decision(1, 0, 2, false), (true, false));
        assert_eq!(classify_scan_pause_decision(1, 0, 2, true), (false, false));
        assert_eq!(classify_scan_pause_decision(0, 0, 2, false), (false, false));
        // Keep other displays running: only full coverage pauses the whole engine
        assert_eq!(classify_scan_pause_decision(1, 1, 2, true), (false, false));
        assert_eq!(classify_scan_pause_decision(2, 1, 2, true), (true, false));
        assert_eq!(classify_scan_pause_decision(2, 2, 2, true), (true, true));
        assert_eq!(classify_scan_pause_decision(1, 1, 1, true), (true, true));
    }

    #[test]
    fn exclusive_d3d_pause_decision_honors_forced_app_rule_and_keep_others() {
        // Dual monitor, exclusive D3D on 1 display, keep_others=true, no forced app -> keep other playing
        assert_eq!(
            classify_exclusive_d3d_pause_decision(1, 1, 2, true, false),
            (false, false)
        );
        // Same setup, but a forced per-app pause rule matched (either foreground or another visible app):
        // MUST pause all displays (`pause_all = true`) while keeping secondary display visibly frozen.
        assert_eq!(
            classify_exclusive_d3d_pause_decision(1, 1, 2, true, true),
            (true, false)
        );
        // Forced app rule + all displays occluded -> pause_all + VRAM release allowed.
        assert_eq!(
            classify_exclusive_d3d_pause_decision(2, 2, 2, true, true),
            (true, true)
        );
        // Exclusive D3D without an identified covered display -> safe fallback pauses everything.
        assert_eq!(
            classify_exclusive_d3d_pause_decision(0, 0, 2, true, false),
            (true, false)
        );
        // Default (keep_others=false) pauses all displays even without a forced app rule.
        assert_eq!(
            classify_exclusive_d3d_pause_decision(1, 1, 2, false, false),
            (true, false)
        );
    }

    #[test]
    fn resume_override_expires_when_the_blocking_app_changes() {
        let mut sm = PauseStateMachine::new();
        sm.set_manual(false, true, "Game A");
        assert!(!sm.evaluate(true, true, "Game A").0);
        assert!(sm.evaluate(true, true, "Game B").0);
        assert!(!sm.is_auto_suppressed());
        assert!(sm.evaluate(true, true, "Game A").0);
    }

    #[test]
    fn explicit_title_survives_config_and_matches_only_titles() {
        let mut cfg = crate::config::AppConfig::default();
        cfg.pause_apps.push("title:Résumé: Art/Design".into());
        cfg.sanitize_and_migrate();
        let text = toml::to_string(&cfg).unwrap();
        let mut saved: crate::config::AppConfig = toml::from_str(&text).unwrap();
        saved.sanitize_and_migrate();
        assert_eq!(saved.pause_apps, ["title:résumé: art/design"]);
        assert_eq!(
            evaluate_app_rule_match_with_title(
                "editor.exe",
                "RÉSUMÉ: Art/Design - Editor",
                &saved.pause_apps,
                &[]
            ),
            AppRuleMatch::ForcePause
        );
        assert_eq!(
            evaluate_app_rule_match_with_title(
                "editor.exe",
                "Résumé: Art/Design",
                &[],
                &saved.pause_apps
            ),
            AppRuleMatch::NeverPause
        );
        assert_eq!(
            evaluate_app_rule_match_with_title(
                "editor.exe",
                "Other",
                &["title:editor".into()],
                &[]
            ),
            AppRuleMatch::Normal
        );
        assert!(crate::config::normalize_app_rule_name("title:xy").is_none());
    }

    #[test]
    fn window_title_fallback_matches_kernel_anticheat_games_without_elevation() {
        let pause = vec![
            "valorant.exe".to_string(),
            "Fortnite".to_string(),
            "EscapeFromTarkov".to_string(),
            "a".to_string(), // <3 chars must not match arbitrary window titles
        ];
        let never = vec!["Apex Legends".to_string()];

        // Vanguard / EAC / BattlEye block OpenProcess -> exe_name falls back to "App"
        assert_eq!(
            evaluate_app_rule_match_with_title("App", "VALORANT  ", &pause, &never),
            AppRuleMatch::ForcePause
        );
        assert_eq!(
            evaluate_app_rule_match_with_title("App", "Fortnite  ", &pause, &never),
            AppRuleMatch::ForcePause
        );
        assert_eq!(
            evaluate_app_rule_match_with_title("App", "EscapeFromTarkov", &pause, &never),
            AppRuleMatch::ForcePause
        );
        // NeverPause takes precedence via window title too
        assert_eq!(
            evaluate_app_rule_match_with_title("App", "Apex Legends", &pause, &never),
            AppRuleMatch::NeverPause
        );
        // Short "<3 char" rule `"a"` must NOT trigger on unrelated windows like "Notepad"
        assert_eq!(
            evaluate_app_rule_match_with_title("notepad.exe", "Untitled - Notepad", &pause, &never),
            AppRuleMatch::Normal
        );
    }
}

#[test]
fn session_and_display_pause_are_independent_and_preserve_manual_pause() {
    let mut sm = PauseStateMachine::new();
    for pair in [(true, false), (true, true), (false, true)] {
        sm.set_visibility(pair);
        assert!(sm.toggle(false, ""));
        let (paused, unload, _) = sm.evaluate(false, false, "");
        assert!(paused && unload);
    }
    sm.set_visibility((false, false));
    assert!(!sm.evaluate(false, false, "").0);
    sm.set_manual(true, false, "");
    sm.set_visibility((true, false));
    assert!(sm.evaluate(false, false, "").1);
    sm.set_visibility((false, false));
    assert_eq!(sm.evaluate(false, false, ""), (true, false, "Manually paused".into()));
}

#[test]
fn idle_elapsed_ms_handles_32bit_tick_rollover_and_monitor_intersection() {
    assert_eq!(compute_idle_elapsed_ms(5_000, 2_000), 3_000);
    // 49.7-day GetTickCount 32-bit rollover wrap-around
    assert_eq!(compute_idle_elapsed_ms(1_500, u32::MAX - 999), 2_500);

    let mon = RECT { left: 0, top: 0, right: 2560, bottom: 1440 };
    assert!(rect_intersects_monitor(RECT { left: 200, top: 150, right: 900, bottom: 700 }, mon));
    // Window fully on second monitor (-1920..0) does not occupy primary monitor
    assert!(!rect_intersects_monitor(RECT { left: -1600, top: 100, right: -200, bottom: 900 }, mon));
}
