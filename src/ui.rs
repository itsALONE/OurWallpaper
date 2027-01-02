mod ambient;
mod chrome;
mod clock_card;
mod controls;
mod crop;
mod live_preview;

use crate::config::{
    AppConfig, CustomCatalogSource, CustomWallpaper, CustomWallpaperKind, DEFAULT_WALLPAPER_ID,
    LoopCrossfade, MAX_APP_RULES, MAX_BLUR, MAX_BRIGHTNESS, MAX_CONTRAST, MAX_CUSTOM_CATALOGS,
    MAX_FPS_CAP, MAX_PLAYBACK_SPEED, MAX_PLAYLISTS, MAX_SATURATION, MAX_SHARPENING, MAX_TRIM_END,
    MAX_TRIM_START, MIN_BLUR, MIN_BRIGHTNESS, MIN_CONTRAST, MIN_FPS_CAP, MIN_PLAYBACK_SPEED,
    MIN_SATURATION, MIN_SHARPENING, MIN_TRIM_END, MIN_TRIM_START, MonitorLayout, NamedPlaylist,
    OledIdleAction, PauseMode, PlaylistSource, StillMotionFx, VideoScaling, WallpaperTuning,
    deterministic_file_wallpaper_id, infer_wallpaper_kind_from_path, normalize_path_key,
    sanitize_fps_cap, sanitize_trim_bounds,
};
use crate::engine::discover::{
    DiscoverCategory, DiscoverItem, DiscoverPage, DiscoverQuality, DiscoverResolution,
    DiscoverSizeRange, DiscoverSortMode, download_discover_wallpaper,
    fetch_discover_page_with_catalogs, filter_items_for_resolution, filter_items_for_size_range,
    load_or_fetch_discover_thumbnail_rgba, search_url, sort_discover_items,
    validate_custom_catalog_url,
};
use crate::engine::hover_preview::{HoverPreviewController, HoverPreviewTarget};
use crate::engine::net_accel::{
    BandwidthProbeResult, format_bytes_compact, format_speed_limit_kbps, probe_auto_bandwidth_cap,
};
use crate::engine::shaders::{BUILTIN_SHADERS, BuiltinShader, find_builtin};
use crate::engine::steam_workshop::{
    LocalSteamWorkshopItem, WorkshopItemType, download_steam_workshop_wallpaper,
    import_local_steam_workshop_item, is_steam_workshop_url, scan_local_steam_workshop_items,
};
use crate::engine::thumbnail::{
    BUILTIN_THUMB_COUNT, THUMB_HEIGHT, THUMB_WIDTH, extract_video_thumbnail_rgba,
    extract_web3d_thumbnail_rgba, render_3d_model_thumbnail_headless,
    render_3d_model_thumbnail_rgba, render_builtin_shader_thumbnails_headless,
    render_builtin_shader_thumbnails_streaming, render_parallax_thumbnail_headless,
    render_parallax_thumbnail_rgba,
};
use crate::engine::updater::{
    CURRENT_VERSION, DeferredUiRelaunch, ReleaseInfo, StagedUpdate, UpdateCheckResult,
    UpdateInstallEvent, apply_staged_update, check_for_updates, download_and_install_update,
    download_and_stage_update, find_pending_staged_update, launch_deferred_ui_relaunch,
};
use crate::engine::youtube::{
    ClipRange, DownloadUpdate, DownloadedVideo, ProbeUpdate, QualityTier, VideoProbeInfo,
    download_direct_web_stream, download_youtube_wallpaper_with_options, format_duration_hms,
    format_timestamp_input, probe_video_qualities, sanitize_video_title,
    set_active_youtube_cookies_browser, validate_clip_range,
};
use crate::ipc::{
    DaemonTelemetry, EngineRunState, IpcRequest, IpcResponse, send_request,
    send_request_with_timeout,
};
use crate::platform::win32_desktop::{
    MonitorDesc, apply_dark_titlebar_to_window, request_studio_activation, enumerate_monitors,
    inspect_window_by_title, primary_work_area, virtual_desktop_rect,
};
use crate::tray::load_app_icon_rgba;
use crate::ui_studio::{
    STUDIO_AMBER, StudioIcon, ToastKind, ToastQueue, classify_dropped_wallpaper_paths,
    compute_monitor_topology_rects, font_semibold, font_tabular, fuzzy_score_command,
    load_windows_studio_fonts, paint_dashed_rounded_rect, paint_dnd_overlay,
    paint_preview_breathing_dot, paint_rounded_image, paint_smooth_bottom_scrim,
    paint_studio_icon, paint_top_glass_highlight, should_trigger_space_pause, studio_slider,
    vector_icon_button,
};
use anyhow::{Result, bail};
use eframe::egui::{
    self, Align, Align2, Color32, ColorImage, CornerRadius, CursorIcon, FontId, Frame, IconData,
    Layout, Margin, Rect, RichText, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2,
    ViewportBuilder, ViewportCommand, pos2,
};
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Stage width at which `Updates` + `System & Startup` render side-by-side. At the default
/// 1180x740 window the stage is ~630px, which is too narrow for two readable columns.
const SETTINGS_BENTO_MIN_STAGE_W: f32 = 860.0;
/// Minimum width reserved for a settings toggle's title/description column.
const TOGGLE_TEXT_MIN_W: f32 = 120.0;
/// Narrowest acceptable toggle text column in the UI stress test (anything smaller means
/// descriptions are wrapping a few characters per line).
const STRESS_MIN_TOGGLE_TEXT_W: f32 = 160.0;
/// Tallest acceptable `Updates` / `System & Startup` card in the UI stress test.
const STRESS_MAX_TOP_CARD_H: f32 = 420.0;

thread_local! {
    /// Narrowest toggle text column laid out this frame (reset every frame; read by the stress test).
    static MIN_TOGGLE_TEXT_W: std::cell::Cell<f32> = const { std::cell::Cell::new(f32::INFINITY) };
}

pub const CONTROL_PANEL_TITLE: &str = "OurWallpaper Control Panel";

const DEFAULT_WIN_W: f32 = 1180.0;
const DEFAULT_WIN_H: f32 = 740.0;
const LEFT_RAIL_W: f32 = 210.0;
const RIGHT_INSPECTOR_W: f32 = 300.0;

fn inspector_width(window_width: f32) -> f32 {
    // Keep the library usable at minimum width. Grow the inspector gradually.
    (RIGHT_INSPECTOR_W + ((window_width - 980.0) * 0.1).clamp(0.0, 60.0)).round()
}

// Wallpaper Engine-inspired Deep Obsidian Studio Palette
const BG_LEFT_RAIL: Color32 = Color32::from_rgb(14, 14, 17);
const BG_INSPECTOR: Color32 = Color32::from_rgb(14, 14, 17);
const BG_STAGE: Color32 = Color32::from_rgb(9, 9, 11);
const BG_CARD: Color32 = Color32::from_rgb(20, 20, 24);
const BG_CARD_HOVER: Color32 = Color32::from_rgb(28, 28, 34);
const BG_INPUT: Color32 = Color32::from_rgb(18, 18, 22);
const BORDER_SUBTLE: Color32 = Color32::from_rgba_premultiplied(15, 15, 15, 15);
const BORDER_HOVER: Color32 = Color32::from_rgba_premultiplied(31, 31, 31, 31);
const BORDER_PANEL: Color32 = BORDER_SUBTLE;
const ACCENT_CYAN: Color32 = Color32::from_rgb(160, 183, 255);
const ACCENT_INDIGO: Color32 = Color32::from_rgb(174, 164, 255);
const ACCENT_VIOLET: Color32 = Color32::from_rgb(167, 139, 250); // #A78BFA (3D accent)
const ACCENT_EMERALD: Color32 = Color32::from_rgb(70, 208, 166);
const ACCENT_ROSE: Color32 = Color32::from_rgb(244, 63, 94); // #F43F5E
const TEXT_PRIMARY: Color32 = Color32::from_rgb(244, 244, 245);
const TEXT_SECONDARY: Color32 = Color32::from_rgb(199, 199, 207);
const TEXT_MUTED: Color32 = Color32::from_rgb(161, 161, 170);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ActiveView {
    Library,
    Discover,
    AddWallpaper,
    Clock,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    General,
    Performance,
    Schedule,
    Hotkeys,
    PauseRules,
    DownloadsStorage,
}

/// Format a crisp, user-friendly auto-pause sub-line for the Left Sidebar engine status pill.
fn compact_pause_badge_line(reason: &str) -> String {
    let trimmed = reason.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.is_empty() || lower.contains("manual") {
        return "Manual pause · 0% GPU".to_string();
    }
    if lower.contains("battery") {
        return "On Battery · 0% GPU".to_string();
    }
    if lower.contains("power saver") {
        return "Power Saver · 0% GPU".to_string();
    }
    if lower.contains("presentation") {
        return "Presentation · 0% GPU".to_string();
    }
    if lower.contains("locked") || lower.contains("away") {
        return "Screen locked · 0% GPU".to_string();
    }
    // Extract "(app.exe)" if present
    let app = trimmed
        .rsplit_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown") && !s.eq_ignore_ascii_case("app"));
    if lower.contains("fullscreen") {
        if let Some(name) = app {
            let short: String = name.chars().take(16).collect();
            return format!("Fullscreen · {short}");
        }
        return "Fullscreen game · 0% GPU".to_string();
    }
    if lower.contains("maximized") {
        if let Some(name) = app {
            let short: String = name.chars().take(16).collect();
            return format!("Maximized · {short}");
        }
        return "Maximized app · 0% GPU".to_string();
    }
    if lower.contains("app pause") {
        if let Some(name) = app {
            let short: String = name.chars().take(16).collect();
            return format!("Rule · {short}");
        }
        return "Paused app · 0% GPU".to_string();
    }
    let short: String = trimmed.chars().take(24).collect();
    format!("{short} · 0% GPU")
}

// The Discover card already shows the selected resolution in a separate badge.
fn discover_specs(full: &str, width: f32) -> &str {
    if width < 185.0
        && let Some((_, rest)) = full.split_once(" · ")
        && let Some((specs, _)) = rest.rsplit_once(" · ")
        && !specs.is_empty()
    {
        return specs;
    }
    full
}

fn removal_prompt(managed: bool) -> (&'static str, &'static str) {
    if managed {
        ("Move to Recycle Bin?", "Recycle")
    } else {
        ("Remove and keep file?", "Remove")
    }
}

fn card_delete_context(cw: &CustomWallpaper, active: bool) -> String {
    if !active {
        return format_delete_confirm_context(cw, None);
    }
    match cw.file_size_bytes.filter(|&b| b > 0) {
        Some(bytes) => format!(
            "Active · {} · Reverts to Starfield Nebula",
            format_storage_bytes(bytes)
        ),
        None => "Active · Reverts to Starfield Nebula".to_string(),
    }
}

/// Format file size + active-display fallback context for delete confirmations.
fn format_delete_confirm_context(cw: &CustomWallpaper, active_display_note: Option<&str>) -> String {
    let size_part = cw
        .file_size_bytes
        .filter(|&b| b > 0)
        .map(format_storage_bytes);
    match (active_display_note, size_part) {
        (Some(disp), Some(sz)) => format!("Active on {disp} · {sz} — switches to Starfield Nebula"),
        (Some(disp), None) => format!("Active on {disp} — switches to Starfield Nebula"),
        (None, Some(sz)) => format!("{sz} · Remove from library"),
        (None, None) => "Remove from library".to_string(),
    }
}

/// Pick the recommended download tier for Step 2 URL import (`4K` if available, else `1080p`, else default).
fn recommended_quality_tier(info: &VideoProbeInfo) -> QualityTier {
    if info.tier_info(QualityTier::P2160).available {
        QualityTier::P2160
    } else if info.tier_info(QualityTier::P1080).available {
        QualityTier::P1080
    } else {
        info.default_tier
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LibraryFilter {
    All,
    Favorites,
    MyVideos,
    Scenes3D,
    Shaders,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiTestMode {
    Normal,
    Smoke,
    Stress,
}

#[derive(Debug, Clone)]
struct UiSmokeVerification {
    verified: bool,
    hwnd: isize,
    rect: (i32, i32, i32, i32),
    width: i32,
    height: i32,
    left_rect: Rect,
    center_rect: Rect,
    right_rect: Rect,
    thumbs_loaded: usize,
    init_ms: f64,
    stress_checks: Vec<String>,
    stress_failures: Vec<String>,
    error: Option<String>,
}

pub fn run_control_panel() -> Result<()> {
    run_control_panel_inner(UiTestMode::Normal)
}

/// Automated UI visibility smoke test (`ourwallpaper.exe --ui-smoke-test`):
/// Opens the real `eframe` 3-pane Studio window (`1180×740`) for ~2 seconds, verifies instant
/// non-blocking startup, Win32 visibility/bounds, 3-pane geometry (left rail, center grid,
/// right inspector with zero clipping/overlap), and 1/1 crisp 640×360 async GPU preview.
pub fn run_ui_smoke_test() -> Result<()> {
    println!("============================================================");
    println!("  OurWallpaper 3-Pane Studio UI Visibility Smoke Test");
    println!("============================================================");
    run_control_panel_inner(UiTestMode::Smoke)
}

/// Automated multi-size UI geometry stress test (`ourwallpaper.exe --ui-stress-test`):
/// Cycles through ALL 5 tabs (`Library`, `Discover`, `Add Wallpaper`, `Clock`, `Settings`) at
/// `960×640` (narrow min), `1180×740` (default Studio), and `Maximized` (`2560×1440`),
/// asserting zero pane overlap and zero horizontal widget clipping/overflow on every view.
pub fn run_ui_stress_test() -> Result<()> {
    println!("============================================================");
    println!("  OurWallpaper Multi-Size 5-Tab UI Geometry Stress Test");
    println!("============================================================");
    run_control_panel_inner(UiTestMode::Stress)
}

fn panel_title(mode: UiTestMode) -> &'static str {
    match mode {
        UiTestMode::Normal => CONTROL_PANEL_TITLE,
        UiTestMode::Smoke => "OurWallpaper UI Smoke Test",
        UiTestMode::Stress => "OurWallpaper UI Stress Test",
    }
}

fn adapter_rank(pref: crate::config::GpuPreference, kind: wgpu::DeviceType) -> u8 {
    use crate::config::GpuPreference::*;
    use wgpu::DeviceType::*;
    match (pref, kind) {
        (_, Cpu) => 3,
        (LowPower, IntegratedGpu) | (HighPerformance, DiscreteGpu) => 0,
        (_, IntegratedGpu | DiscreteGpu) => 1,
        _ => 2,
    }
}

fn studio_gpu(pref: crate::config::GpuPreference) -> Result<eframe::egui_wgpu::WgpuSetup> {
    // Choose a working device before entering the single-use native event loop.
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::DX12 | wgpu::Backends::VULKAN;
    desc.flags = wgpu::InstanceFlags::empty();
    desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
    let backends = desc.backends;
    let instance = wgpu::Instance::new(desc);
    let mut adapters = pollster::block_on(instance.enumerate_adapters(backends));
    adapters.sort_by_key(|a| {
        let info = a.get_info();
        (adapter_rank(pref, info.device_type), info.backend != wgpu::Backend::Dx12)
    });
    for adapter in adapters {
        let info = adapter.get_info();
        let limits = wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits());
        log::info!("Studio GPU attempt: {pref:?}, {} {:?}, max 2D {}",
            info.name, info.backend, limits.max_texture_dimension_2d);
        let request = wgpu::DeviceDescriptor {
            label: Some("OurWallpaper Studio"),
            required_limits: limits,
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            ..Default::default()
        };
        match pollster::block_on(adapter.request_device(&request)) {
            Ok((device, queue)) => {
                return Ok(eframe::egui_wgpu::WgpuSetupExisting {
                    instance, adapter, device, queue,
                }.into());
            }
            Err(err) => log::warn!("Studio GPU {} {:?} failed: {err:#}", info.name, info.backend),
        }
    }
    bail!("Studio could not acquire a DX12 or Vulkan device (preference {pref:?})")
}

fn studio_bounds(work: [i32; 4], dpi: u32, desired: [f32; 2]) -> ([f32; 2], [f32; 2]) {
    let scale = dpi.max(1) as f32 / 96.0;
    let mut size = desired;
    let mut pos = [0.0; 2];
    for i in 0..2 {
        let available = ((work[i + 2] - work[i]) as f32 / scale).max(1.0);
        size[i] = desired[i].min(available);
        pos[i] = work[i] as f32 / scale + (available - size[i]) * 0.5;
    }
    (pos, size)
}

fn build_native_options(test_mode: UiTestMode) -> eframe::NativeOptions {
    let (icon_rgba, icon_w, icon_h) = load_app_icon_rgba();
    let icon = IconData {
        rgba: icon_rgba,
        width: icon_w,
        height: icon_h,
    };

    let (work, dpi) = primary_work_area();
    let desired = if test_mode == UiTestMode::Stress {
        [960.0, 640.0]
    } else {
        [DEFAULT_WIN_W, DEFAULT_WIN_H]
    };
    let (position, size) = studio_bounds(work, dpi, desired);

    eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title(panel_title(test_mode))
            .with_decorations(false)
            .with_resizable(true)
            .with_inner_size(size)
            .with_min_inner_size([960.0_f32.min(size[0]), 580.0_f32.min(size[1])])
            .with_position(position)
            .with_active(true)
            .with_visible(true)
            .with_icon(Arc::new(icon)),
        centered: false,
        ..Default::default()
    }
}

fn new_smoke_state() -> Arc<std::sync::Mutex<UiSmokeVerification>> {
    Arc::new(std::sync::Mutex::new(UiSmokeVerification {
        verified: false,
        hwnd: 0,
        rect: (0, 0, 0, 0),
        width: 0,
        height: 0,
        left_rect: Rect::NOTHING,
        center_rect: Rect::NOTHING,
        right_rect: Rect::NOTHING,
        thumbs_loaded: 0,
        init_ms: 0.0,
        stress_checks: Vec::new(),
        stress_failures: Vec::new(),
        error: None,
    }))
}

fn run_control_panel_inner(test_mode: UiTestMode) -> Result<()> {
    // Enforce single Control Panel UI window in normal mode so rapid double-clicks or tray bursts
    // never open duplicate windows.
    let _ui_instance_guard = if test_mode == UiTestMode::Normal {
        match crate::platform::single_instance::SingleInstanceGuard::acquire_ui()? {
            crate::platform::single_instance::InstanceCheck::Primary(guard) => Some(guard),
            crate::platform::single_instance::InstanceCheck::AlreadyRunning => {
                let deadline = Instant::now() + Duration::from_secs(2);
                let mut recovered_guard = None;
                while Instant::now() < deadline {
                    if request_studio_activation(CONTROL_PANEL_TITLE) {
                        return Ok(());
                    }
                    // If the previous Studio process was shutting down (e.g., self-update relaunch),
                    // acquire the mutex as soon as it exits rather than failing prematurely.
                    if let Ok(crate::platform::single_instance::InstanceCheck::Primary(guard)) =
                        crate::platform::single_instance::SingleInstanceGuard::acquire_ui()
                    {
                        recovered_guard = Some(guard);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(80));
                }
                match recovered_guard {
                    Some(guard) => Some(guard),
                    None => bail!("Studio mutex held but no responsive Studio window was found"),
                }
            }
        }
    } else {
        None
    };

    let smoke_test = test_mode != UiTestMode::Normal;
    log::info!("Launching OurWallpaper 3-Pane Studio UI (mode={test_mode:?})...");

    let smoke_state = new_smoke_state();
    let smoke_done = Arc::new(AtomicBool::new(false));
    let smoke_state_app = Arc::clone(&smoke_state);
    let smoke_done_app = Arc::clone(&smoke_done);
    let pending_ui_relaunch: Arc<std::sync::Mutex<Option<DeferredUiRelaunch>>> =
        Arc::new(std::sync::Mutex::new(None));
    let pending_ui_relaunch_app = Arc::clone(&pending_ui_relaunch);

    let local_config = if test_mode == UiTestMode::Stress {
        AppConfig::default()
    } else {
        AppConfig::load()
    };
    if test_mode == UiTestMode::Normal {
        crate::engine::youtube::cleanup_stale_download_staging_dirs(
            &local_config.resolved_wallpapers_dir(),
        );
    }
    let mut options = build_native_options(test_mode);
    options.wgpu_options.wgpu_setup = studio_gpu(local_config.gpu_preference)?;

    let run_res = eframe::run_native(
        panel_title(test_mode),
        options,
        Box::new(move |cc| {
            apply_studio_theme(&cc.egui_ctx);
            Ok(Box::new(ControlPanelApp::with_config(
                local_config,
                cc,
                test_mode,
                smoke_state_app,
                smoke_done_app,
                pending_ui_relaunch_app,
            )))
        }),
    );

    // Release the Studio single-instance mutex BEFORE launching the updated `--ui` process so
    // the new build immediately acquires the mutex instead of racing our dying window.
    drop(_ui_instance_guard);
    if let Some(plan) = pending_ui_relaunch
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        && let Err(err) = launch_deferred_ui_relaunch(&plan)
    {
        log::error!("Failed to relaunch updated Studio UI after exit: {err:#}");
    }

    if let Err(err) = run_res {
        log::error!("eframe Studio UI failed to start: {err}");
        bail!("OurWallpaper Control Panel UI failed: {err}");
    }

    if test_mode == UiTestMode::Smoke {
        let report = smoke_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(err) = report.error {
            bail!("UI smoke test failed: {err}");
        }
        if !report.verified {
            bail!("UI smoke test exited before Win32 window visibility was confirmed");
        }
        println!(
            "[1/3] Win32 Window Verified   : HWND=0x{:x}, visible=true, rect=({},{})..({},{}), size={}x{} (app init {:.1} ms)",
            report.hwnd,
            report.rect.0,
            report.rect.1,
            report.rect.2,
            report.rect.3,
            report.width,
            report.height,
            report.init_ms
        );
        println!(
            "[2/3] 3-Pane Studio Bounds    : left={:.0}px | center={:.0}px | right={:.0}px (zero overlap/clipping)",
            report.left_rect.width(),
            report.center_rect.width(),
            report.right_rect.width()
        );
        println!(
            "[3/3] Async GPU Thumbnails    : {}/{} crisp {}x{} built-in preview loaded smoothly (zero UI freeze)",
            report.thumbs_loaded, BUILTIN_THUMB_COUNT, THUMB_WIDTH, THUMB_HEIGHT
        );
        println!("============================================================");
        println!("  3-PANE STUDIO UI SMOKE TEST PASSED (Exit Code 0)");
        println!("============================================================");
    } else if test_mode == UiTestMode::Stress {
        let report = smoke_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for line in &report.stress_checks {
            println!("  {line}");
        }
        if !report.stress_failures.is_empty() {
            println!("  UI STRESS FAILURES ({}):", report.stress_failures.len());
            for f in &report.stress_failures {
                println!("    [FAIL] {f}");
            }
            bail!(
                "UI geometry stress test found {} layout issue(s)",
                report.stress_failures.len()
            );
        }
        if !report.verified {
            bail!("UI stress test exited before completing all 16 size×tab/modal checks");
        }
        println!("============================================================");
        println!(
            "  UI MULTI-SIZE GEOMETRY STRESS TEST PASSED ({} checks, 0 overflows)",
            report.stress_checks.len()
        );
        println!("============================================================");
    }

    let _ = smoke_test;
    Ok(())
}

fn apply_studio_theme(ctx: &egui::Context) {
    let (fonts, report) = load_windows_studio_fonts();
    ctx.set_fonts(fonts);
    log::info!(
        "Loaded studio fonts: primary={:?}, semibold={:?}, tabular={:?}, fallbacks={:?}",
        report.primary_ui,
        report.semibold_ui,
        report.tabular_mono,
        report.unicode_fallbacks
    );

    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_CARD;
    visuals.override_text_color = None;
    visuals.weak_text_color = Some(TEXT_MUTED);
    visuals.widgets.inactive.weak_bg_fill = BG_CARD_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_CARD_HOVER;
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(48, 48, 57);
    visuals.window_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.menu_corner_radius = CornerRadius::same(9);
    visuals.panel_fill = BG_STAGE;
    visuals.faint_bg_color = BG_CARD;
    visuals.extreme_bg_color = Color32::from_rgb(8, 8, 10);

    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = Color32::from_rgb(23, 23, 26);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(32, 32, 37);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HOVER);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = Color32::from_rgb(48, 48, 57);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(56, 189, 248, 44);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.interact_cursor = Some(CursorIcon::PointingHand);

    ctx.set_visuals(visuals);
    ctx.global_style_mut(|style| {
        let scroll = &mut style.spacing.scroll;
        scroll.floating = false;
        scroll.bar_width = 10.0;
        scroll.bar_inner_margin = 8.0;
        scroll.bar_outer_margin = 2.0;
        scroll.handle_min_length = 40.0;
        scroll.foreground_color = false;
    });
}

/// Vertical ScrollArea rendered in a dedicated non-overlapping gutter (`floating = false`) with
/// a subtle recessed track and clearly visible grab handle that brightens on hover/drag.
/// Restores the regular Studio style inside the viewport so cards, sliders, and inputs stay crisp.
fn studio_vertical_scroll<R>(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    max_height: Option<f32>,
    bar_inner_margin: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    let inner_style = ui.style().clone();
    ui.scope(|ui| {
        let style = ui.style_mut();
        style.spacing.scroll.floating = false;
        style.spacing.scroll.bar_width = 10.0;
        style.spacing.scroll.bar_inner_margin = bar_inner_margin;
        style.spacing.scroll.bar_outer_margin = 2.0;
        style.spacing.scroll.handle_min_length = 40.0;
        style.spacing.scroll.foreground_color = false;
        style.visuals.extreme_bg_color = Color32::from_rgb(20, 21, 27);
        style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(84, 88, 106);
        style.visuals.widgets.inactive.corner_radius = CornerRadius::same(5);
        style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(122, 130, 156);
        style.visuals.widgets.hovered.corner_radius = CornerRadius::same(5);
        style.visuals.widgets.active.bg_fill = ACCENT_CYAN;
        style.visuals.widgets.active.corner_radius = CornerRadius::same(5);

        let mut area = egui::ScrollArea::vertical()
            .id_salt(id_salt)
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, false]);
        if let Some(h) = max_height {
            area = area.max_height(h);
        }
        area.show(ui, |ui| {
            ui.set_style(inner_style);
            add_contents(ui)
        })
    })
    .inner
}

fn selected_surface(accent: Color32) -> Color32 {
    lerp_color(BG_CARD_HOVER, accent, 0.105)
}

fn control_edge(accent: Color32) -> Color32 {
    lerp_color(BORDER_SUBTLE, accent, 0.115)
}

fn field_focus(ui: &egui::Ui, resp: &egui::Response) {
    if resp.has_focus() {
        let line = resp.rect.expand2(Vec2::new(1., 3.));
        ui.painter().hline(line.x_range(), line.bottom(), Stroke::new(1., ACCENT_CYAN));
    }
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    // Color32 stores premultiplied components. Preserve alpha during transitions.
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgba_premultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        mix(a.a(), b.a()),
    )
}

fn format_storage_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else if bytes == 0 {
        "0 MB".to_string()
    } else {
        "< 1 KB".to_string()
    }
}

enum VideoUrlFlowState {
    Idle,
    Probing {
        cancel: Arc<AtomicBool>,
        rx: Receiver<ProbeUpdate>,
        status: String,
        progress: Option<f32>,
    },
    Selecting {
        info: VideoProbeInfo,
        custom_name: String,
        selected_tier: QualityTier,
        selected_fps: u32,
        use_clip: bool,
        clip_start_input: String,
        clip_end_input: String,
    },
    Downloading {
        info: VideoProbeInfo,
        custom_name: String,
        selected_tier: QualityTier,
        selected_fps: u32,
        use_clip: bool,
        clip_start_input: String,
        clip_end_input: String,
        target_monitor: Option<String>,
        cancel: Arc<AtomicBool>,
        rx: Receiver<DownloadUpdate>,
        status: String,
        progress: f32,
    },
}

/// Commands dispatched off the GUI thread to the background IPC + folder-sync worker so
/// the Studio UI NEVER freezes or shows `(Not Responding)` on startup or clicks.
enum UiIpcCmd {
    Flush(Sender<()>),
    PollStatus {
        seq: u64,
        sync_folder: bool,
    },
    SetWallpaper {
        seq: u64,
        monitor: Option<String>,
        wallpaper_id: String,
        confirmation: String,
    },
    PreviewFraming {
        wallpaper_id: String,
        framing: crate::config::Framing,
        busy: Arc<AtomicBool>,
    },
    UpdateConfig {
        seq: u64,
        config: Box<AppConfig>,
        pause_rules: crate::ipc::PauseRulesMask,
    },
    ImportVideo {
        seq: u64,
        name: String,
        path: String,
        from_youtube: bool,
        source_label: Option<String>,
        kind: Option<CustomWallpaperKind>,
        apply: bool,
        monitor: Option<String>,
    },
    RenameWallpaper {
        seq: u64,
        id: String,
        new_name: String,
    },
    ToggleFavorite {
        seq: u64,
        wallpaper_id: String,
        name: String,
        now_fav: bool,
    },
    TogglePause {
        seq: u64,
    },
    ToggleWidgets { seq: u64 },
    NextWallpaper {
        seq: u64,
    },
    SetStartWithWindows {
        seq: u64,
        enabled: bool,
    },
    SyncStaticFrame {
        wallpaper_id: Option<String>,
        label: String,
    },
}

enum UiIpcEvent {
    Telemetry {
        seq: u64,
        telemetry: Box<DaemonTelemetry>,
        folder_stats: (usize, u64),
    },
    OfflineConfig {
        seq: u64,
        config: Box<AppConfig>,
        folder_stats: (usize, u64),
    },
    StartupState {
        seq: u64,
        enabled: bool,
    },
    StaticSyncFinished,
    Toast {
        kind: ToastKind,
        message: String,
    },
    Error(String),
    PollFinished,
}

fn engine_still_running() -> bool {
    crate::ipc::read_running_endpoint()
        .is_some_and(|ep| crate::platform::win32_desktop::is_process_alive(ep.pid))
}

fn spawn_ipc_worker(egui_ctx: egui::Context) -> (Sender<UiIpcCmd>, Receiver<UiIpcEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<UiIpcCmd>();
    let (ev_tx, ev_rx) = mpsc::channel::<UiIpcEvent>();

    if let Err(err) = std::thread::Builder::new()
        .name("ourwallpaper-ui-ipc".to_string())
        .spawn(move || {
            let emit = |ev: UiIpcEvent| {
                let _ = ev_tx.send(ev);
                egui_ctx.request_repaint();
            };

            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    UiIpcCmd::Flush(done) => {
                        let _ = done.send(());
                    }
                    UiIpcCmd::PollStatus { seq, sync_folder } => {
                        match send_request(IpcRequest::GetStatus) {
                            Ok(IpcResponse::Status { telemetry }) => {
                                let stats = telemetry.config.wallpapers_folder_stats();
                                emit(UiIpcEvent::Telemetry {
                                    seq,
                                    telemetry,
                                    folder_stats: stats,
                                });
                            }
                            Ok(_) => {}
                            Err(_) => {
                                if engine_still_running() {
                                    emit(UiIpcEvent::PollFinished);
                                    continue;
                                }
                                let mut cfg = AppConfig::load();
                                let mut dirty = false;
                                if sync_folder && cfg.sync_wallpapers_folder() {
                                    dirty = true;
                                }
                                if sync_folder && cfg.enrich_missing_video_specs(2) {
                                    dirty = true;
                                }
                                if dirty && let Err(err) = cfg.save() {
                                    emit(UiIpcEvent::Error(format!("Failed to save library scan: {err}")));
                                }
                                let stats = cfg.wallpapers_folder_stats();
                                emit(UiIpcEvent::OfflineConfig {
                                    seq,
                                    config: Box::new(cfg),
                                    folder_stats: stats,
                                });
                            }
                        }
                        emit(UiIpcEvent::PollFinished);
                    }
                    UiIpcCmd::SetWallpaper {
                        seq,
                        monitor,
                        wallpaper_id,
                        confirmation,
                    } => {
                        match send_or_autostart_daemon(IpcRequest::SetWallpaper {
                            monitor,
                            wallpaper_id,
                        }) {
                            Ok(IpcResponse::Ok) => {
                                emit(UiIpcEvent::Toast { kind: ToastKind::Success, message: confirmation });
                                if let Ok(IpcResponse::Status { telemetry }) =
                                    send_request(IpcRequest::GetStatus)
                                {
                                    let stats = telemetry.config.wallpapers_folder_stats();
                                    emit(UiIpcEvent::Telemetry {
                                        seq,
                                        telemetry,
                                        folder_stats: stats,
                                    });
                                }
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Error(message));
                            }
                            Err(err) => {
                                emit(UiIpcEvent::Error(format!(
                                    "Could not start or reach wallpaper engine: {err}"
                                )));
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::PreviewFraming { wallpaper_id, framing, busy } => {
                        let _ = send_request(IpcRequest::PreviewFraming { wallpaper_id, framing });
                        busy.store(false, Ordering::Release);
                    }
                    UiIpcCmd::UpdateConfig {
                        seq,
                        mut config,
                        pause_rules,
                    } => {
                        config.sanitize_and_migrate();
                        // Only the daemon has the current library and monitor assignments.
                        // Never persist a potentially stale UI snapshot before the merge.
                        match send_or_autostart_daemon(IpcRequest::UpdateConfig {
                            config: config.clone(),
                            pause_rules,
                        }) {
                            Ok(IpcResponse::Ok) => {
                                if let Ok(IpcResponse::Status { telemetry }) =
                                    send_request(IpcRequest::GetStatus)
                                {
                                    let stats = telemetry.config.wallpapers_folder_stats();
                                    emit(UiIpcEvent::Telemetry {
                                        seq,
                                        telemetry,
                                        folder_stats: stats,
                                    });
                                }
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Error(message));
                            }
                            Err(err) => {
                                if engine_still_running() {
                                    emit(UiIpcEvent::Error(format!("Could not confirm settings with the engine: {err}")));
                                    continue;
                                }
                                config.sync_wallpapers_folder();
                                if let Err(err) = config.save() {
                                    emit(UiIpcEvent::Error(format!(
                                        "Failed to save settings: {err}"
                                    )));
                                    continue;
                                }
                                let folder_stats = config.wallpapers_folder_stats();
                                emit(UiIpcEvent::OfflineConfig {
                                    seq,
                                    config,
                                    folder_stats,
                                });
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::ImportVideo {
                        seq,
                        name,
                        path,
                        from_youtube,
                        source_label,
                        kind,
                        apply,
                        monitor,
                    } => {
                        match send_or_autostart_daemon(IpcRequest::ImportVideo {
                            name,
                            path,
                            from_youtube,
                            source_label,
                            kind,
                            apply,
                            monitor,
                        }) {
                            Ok(IpcResponse::Imported { message, .. }) => {
                                emit(UiIpcEvent::Toast {
                                    kind: ToastKind::Success,
                                    message,
                                });
                                if let Ok(IpcResponse::Status { telemetry }) =
                                    send_request(IpcRequest::GetStatus)
                                {
                                    let stats = telemetry.config.wallpapers_folder_stats();
                                    emit(UiIpcEvent::Telemetry {
                                        seq,
                                        telemetry,
                                        folder_stats: stats,
                                    });
                                }
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Toast {
                                    kind: ToastKind::Error,
                                    message: message.clone(),
                                });
                                emit(UiIpcEvent::Error(message));
                                if let Ok(IpcResponse::Status { telemetry }) =
                                    send_request(IpcRequest::GetStatus)
                                {
                                    let stats = telemetry.config.wallpapers_folder_stats();
                                    emit(UiIpcEvent::Telemetry {
                                        seq,
                                        telemetry,
                                        folder_stats: stats,
                                    });
                                }
                            }
                            Err(err) => {
                                emit(UiIpcEvent::Error(format!(
                                    "Video saved, but wallpaper engine could not be reached: {err}"
                                )));
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::RenameWallpaper { seq, id, new_name } => {
                        match send_request(IpcRequest::RenameCustomWallpaper {
                            id: id.clone(),
                            new_name: new_name.clone(),
                        }) {
                            Ok(IpcResponse::Ok) => {
                                emit(UiIpcEvent::Toast {
                                    kind: ToastKind::Success,
                                    message: format!("Renamed to '{}'", new_name.trim()),
                                });
                                if let Ok(IpcResponse::Status { telemetry }) =
                                    send_request(IpcRequest::GetStatus)
                                {
                                    let stats = telemetry.config.wallpapers_folder_stats();
                                    emit(UiIpcEvent::Telemetry {
                                        seq,
                                        telemetry,
                                        folder_stats: stats,
                                    });
                                }
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Toast {
                                    kind: ToastKind::Error,
                                    message: message.clone(),
                                });
                                emit(UiIpcEvent::Error(message));
                            }
                            Err(err) if engine_still_running() => {
                                emit(UiIpcEvent::Error(format!("Could not confirm library change: {err}")));
                            }
                            Err(_) => {
                                let mut cfg = AppConfig::load();
                                match cfg.rename_custom_wallpaper(&id, &new_name) {
                                    Ok(clean) => {
                                        if let Err(err) = cfg.save() {
                                            emit(UiIpcEvent::Error(format!("Failed to save library changes: {err}")));
                                            continue;
                                        }
                                        let stats = cfg.wallpapers_folder_stats();
                                        emit(UiIpcEvent::Toast {
                                            kind: ToastKind::Success,
                                            message: format!("Renamed to '{clean}'"),
                                        });
                                        emit(UiIpcEvent::OfflineConfig {
                                            seq,
                                            config: Box::new(cfg),
                                            folder_stats: stats,
                                        });
                                    }
                                    Err(message) => {
                                        emit(UiIpcEvent::Toast {
                                            kind: ToastKind::Error,
                                            message: message.clone(),
                                        });
                                        emit(UiIpcEvent::Error(message));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::ToggleFavorite {
                        seq,
                        wallpaper_id,
                        name,
                        now_fav,
                    } => {
                        let toast_msg = if now_fav {
                            format!("Added '{name}' to Favorites")
                        } else {
                            format!("Removed '{name}' from Favorites")
                        };
                        match send_request(IpcRequest::ToggleFavorite {
                            wallpaper_id: wallpaper_id.clone(),
                        }) {
                            Ok(IpcResponse::Ok) => {
                                emit(UiIpcEvent::Toast {
                                    kind: ToastKind::Success,
                                    message: toast_msg,
                                });
                                if let Ok(IpcResponse::Status { telemetry }) =
                                    send_request(IpcRequest::GetStatus)
                                {
                                    let stats = telemetry.config.wallpapers_folder_stats();
                                    emit(UiIpcEvent::Telemetry {
                                        seq,
                                        telemetry,
                                        folder_stats: stats,
                                    });
                                }
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Error(message));
                            }
                            Err(err) if engine_still_running() => {
                                emit(UiIpcEvent::Error(format!("Could not confirm library change: {err}")));
                            }
                            Err(_) => {
                                let mut cfg = AppConfig::load();
                                let cur_fav = cfg.is_favorite(&wallpaper_id);
                                if cur_fav != now_fav {
                                    cfg.toggle_favorite(&wallpaper_id);
                                    if let Err(err) = cfg.save() {
                                        emit(UiIpcEvent::Error(format!("Failed to save library changes: {err}")));
                                        continue;
                                    }
                                }
                                let stats = cfg.wallpapers_folder_stats();
                                emit(UiIpcEvent::Toast {
                                    kind: ToastKind::Success,
                                    message: toast_msg,
                                });
                                emit(UiIpcEvent::OfflineConfig {
                                    seq,
                                    config: Box::new(cfg),
                                    folder_stats: stats,
                                });
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::TogglePause { seq } | UiIpcCmd::ToggleWidgets { seq } => {
                        let widgets = matches!(cmd, UiIpcCmd::ToggleWidgets { .. });
                        match send_or_autostart_daemon(if widgets { IpcRequest::ToggleWidgets } else { IpcRequest::TogglePause }) {
                            Ok(IpcResponse::Ok) => {
                                if let Ok(IpcResponse::Status { telemetry }) =
                                    send_request(IpcRequest::GetStatus)
                                {
                                    let paused_now = telemetry.state == EngineRunState::Paused;
                                    emit(UiIpcEvent::Toast {
                                        kind: ToastKind::Info,
                                        message: if widgets {
                                            if telemetry.widgets_hidden { "Widgets hidden" } else { "Widgets visible" }.into()
                                        } else if paused_now {
                                            "Wallpaper engine paused".to_string()
                                        } else {
                                            "Wallpaper engine resumed".to_string()
                                        },
                                    });
                                    let stats = telemetry.config.wallpapers_folder_stats();
                                    emit(UiIpcEvent::Telemetry {
                                        seq,
                                        telemetry,
                                        folder_stats: stats,
                                    });
                                }
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Error(message));
                            }
                            Err(err) => {
                                emit(UiIpcEvent::Error(format!(
                                    "Could not reach wallpaper engine: {err}"
                                )));
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::NextWallpaper { seq } => {
                        let prev_active = match send_request(IpcRequest::GetStatus) {
                            Ok(IpcResponse::Status { telemetry }) => {
                                Some(telemetry.active_wallpaper)
                            }
                            _ => None,
                        };
                        match send_or_autostart_daemon(IpcRequest::NextWallpaper) {
                            Ok(IpcResponse::Ok) => {
                                if let Ok(IpcResponse::Status { telemetry }) =
                                    send_request(IpcRequest::GetStatus)
                                {
                                    let changed = prev_active
                                        .as_deref()
                                        .is_none_or(|p| p != telemetry.active_wallpaper);
                                    let (kind, msg) = if changed {
                                        let active_name = telemetry
                                            .config
                                            .custom_wallpapers
                                            .iter()
                                            .find(|w| w.id == telemetry.active_wallpaper)
                                            .map(|w| w.name.clone())
                                            .or_else(|| {
                                                find_builtin(&telemetry.active_wallpaper)
                                                    .map(|b| b.name.to_string())
                                            })
                                            .unwrap_or_else(|| "next wallpaper".to_string());
                                        (ToastKind::Success, format!("Switched to '{active_name}'"))
                                    } else {
                                        (
                                            ToastKind::Info,
                                            "Add more wallpapers to cycle through them".to_string(),
                                        )
                                    };
                                    emit(UiIpcEvent::Toast { kind, message: msg });
                                    let stats = telemetry.config.wallpapers_folder_stats();
                                    emit(UiIpcEvent::Telemetry {
                                        seq,
                                        telemetry,
                                        folder_stats: stats,
                                    });
                                }
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Error(message));
                            }
                            Err(err) => {
                                emit(UiIpcEvent::Error(format!(
                                    "Could not reach wallpaper engine: {err}"
                                )));
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::SetStartWithWindows { seq, enabled } => {
                        match send_request(IpcRequest::SetStartWithWindows { enabled }) {
                            Ok(IpcResponse::Ok) => {
                                emit(UiIpcEvent::StartupState { seq, enabled });
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Error(message));
                                emit(UiIpcEvent::StartupState {
                                    seq,
                                    enabled: crate::platform::startup::is_start_with_windows_enabled(),
                                });
                            }
                            Err(_) => {
                                if let Err(err) =
                                    crate::platform::startup::set_start_with_windows(enabled)
                                {
                                    emit(UiIpcEvent::Error(err.to_string()));
                                }
                                emit(UiIpcEvent::StartupState {
                                    seq,
                                    enabled: crate::platform::startup::is_start_with_windows_enabled(),
                                });
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::SyncStaticFrame {
                        wallpaper_id,
                        label,
                    } => {
                        let outcome = match send_request(IpcRequest::SyncStaticFrame {
                            wallpaper_id: wallpaper_id.clone(),
                        }) {
                            Ok(IpcResponse::Ok) => Ok(()),
                            Ok(IpcResponse::Error { message }) => Err(message),
                            Err(err) if engine_still_running() => {
                                Err(format!("Could not confirm static sync with the engine: {err}"))
                            }
                            Err(_) => {
                                // Daemon offline: render & apply directly in the IPC worker thread.
                                let cfg = AppConfig::load();
                                let target_id = wallpaper_id
                                    .filter(|id| !id.trim().is_empty())
                                    .unwrap_or_else(|| cfg.active_wallpaper.clone());
                                let out_path = crate::config::static_sync_frame_path();
                                crate::engine::thumbnail::render_static_sync_frame_png(
                                    &cfg,
                                    &target_id,
                                    &out_path,
                                    None,
                                )
                                .and_then(|()| {
                                    crate::platform::win32_desktop::set_static_desktop_wallpaper(
                                        &out_path,
                                    )
                                })
                                .map_err(|e| format!("Static frame sync failed: {e}"))
                            }
                            _ => Ok(()),
                        };
                        match outcome {
                            Ok(()) => emit(UiIpcEvent::Toast {
                                kind: ToastKind::Success,
                                message: format!("Synced static boot frame for '{label}'"),
                            }),
                            Err(msg) => emit(UiIpcEvent::Toast {
                                kind: ToastKind::Error,
                                message: msg,
                            }),
                        }
                        emit(UiIpcEvent::StaticSyncFinished);
                    }
                }
            }
        })
    {
        // Dropping the closure disconnects both endpoints. The UI retries below.
        log::error!("Could not spawn Studio IPC worker: {err}");
    }

    (cmd_tx, ev_rx)
}

/// Clear stale errors and dismiss previously inspected Step 2 metadata whenever the user edits
/// or clears the always-visible URL box.
fn apply_url_input_edit(flow: &mut VideoUrlFlowState, url_error: &mut Option<String>) {
    *url_error = None;
    if matches!(flow, VideoUrlFlowState::Selecting { .. }) {
        *flow = VideoUrlFlowState::Idle;
    }
}

/// Completely reset the URL input box, inspected metadata, and error state after a download finishes.
fn reset_url_flow_after_download(
    input: &mut String,
    flow: &mut VideoUrlFlowState,
    url_error: &mut Option<String>,
) {
    input.clear();
    *flow = VideoUrlFlowState::Idle;
    *url_error = None;
}

struct DiscoverDownloadTask {
    item_title: String,
    cancel: Arc<AtomicBool>,
    rx: Receiver<DownloadUpdate>,
    status: String,
    progress: f32,
    target_monitor: Option<String>,
}

enum UpdaterUiState {
    Idle {
        status: String,
        is_error: bool,
    },
    Checking {
        rx: Receiver<Result<UpdateCheckResult, String>>,
        silent: bool,
    },
    UpdateAvailable {
        release: ReleaseInfo,
        error: Option<String>,
    },
    Staging {
        release: ReleaseInfo,
        fraction: f32,
        status: String,
        rx: Receiver<UpdateInstallEvent>,
    },
    Staged {
        staged: StagedUpdate,
        error: Option<String>,
    },
    ApplyingStaged {
        staged: StagedUpdate,
        rx: Receiver<Result<Option<DeferredUiRelaunch>, String>>,
    },
    Installing {
        release: ReleaseInfo,
        fraction: f32,
        status: String,
        rx: Receiver<UpdateInstallEvent>,
    },
}

impl UpdaterUiState {
    fn default_idle() -> Self {
        Self::Idle {
            status: String::new(),
            is_error: false,
        }
    }

    fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Checking { .. }
                | Self::Staging { .. }
                | Self::ApplyingStaged { .. }
                | Self::Installing { .. }
        )
    }

    fn staged_update(&self) -> Option<&StagedUpdate> {
        match self {
            Self::Staged { staged, .. } => Some(staged),
            _ => None,
        }
    }
}

type DiscoverPageResult = (u64, bool, Result<DiscoverPage, String>);
type DiscoverThumbJob = (u64, String, String);
type DiscoverThumbChannels = (Sender<DiscoverThumbJob>, Receiver<(String, Option<Vec<u8>>)>);
const THUMB_LIMIT: usize = 64;
const THUMB_UPLOADS: usize = 3;
const THUMB_JOBS: usize = 8;
type Stamp = Option<(u64, Option<std::time::SystemTime>)>;
type CustomThumbJob = (String, String, CustomWallpaperKind, u64, Option<Stamp>);
type ThumbResult = (String, Option<Vec<u8>>, Option<(u64, Stamp)>);

fn thumb_stamp(path: &str) -> Stamp {
    std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()))
}

#[derive(Default)]
struct PosterCache {
    video_thumb_in_flight: HashMap<String, u64>,
    failed: HashMap<String, (Stamp, Instant)>,
    touched: HashMap<String, u64>,
    hovered: Option<String>,
    sequence: u64,
}

impl PosterCache {
    fn touch(&mut self, id: &str) {
        self.sequence = self.sequence.wrapping_add(1);
        if let Some(age) = self.touched.get_mut(id) {
            *age = self.sequence;
        } else {
            self.touched.insert(id.to_owned(), self.sequence);
        }
    }

    fn forget(&mut self, id: &str) {
        self.video_thumb_in_flight.remove(id);
        self.failed.remove(id);
        self.touched.remove(id);
    }

    fn request(&mut self, cw: &CustomWallpaper, textures: &HashMap<String, TextureHandle>,
               sender: &Sender<CustomThumbJob>) {
        if textures.contains_key(&cw.id) {
            self.touch(&cw.id);
            return;
        }
        if self.video_thumb_in_flight.len() >= THUMB_JOBS || self.video_thumb_in_flight.contains_key(&cw.id) {
            return;
        }
        let previous = self.failed.get(&cw.id);
        if previous.is_some_and(|(_, time)| time.elapsed() < Duration::from_secs(2)) {
            return;
        }
        self.sequence = self.sequence.wrapping_add(1);
        let job = (cw.id.clone(), cw.path.clone(), cw.kind.clone(), self.sequence, previous.map(|v| v.0));
        if sender.send(job).is_ok() {
            self.video_thumb_in_flight.insert(cw.id.clone(), self.sequence);
        } else {
            self.failed.insert(cw.id.clone(), (None, Instant::now()));
        }
    }

    fn complete(&mut self, id: &str, generation: u64, stamp: Stamp, ok: bool) -> bool {
        if self.video_thumb_in_flight.get(id) != Some(&generation) { return false; }
        self.video_thumb_in_flight.remove(id);
        if ok {
            self.failed.remove(id);
        } else {
            self.failed.insert(id.to_owned(), (stamp, Instant::now()));
        }
        ok
    }

    fn insert(&mut self, id: String, texture: TextureHandle, textures: &mut HashMap<String, TextureHandle>, config: &AppConfig) {
        self.touch(&id);
        textures.insert(id, texture);
        if textures.len() > THUMB_LIMIT {
            // Built-in shader previews stream once and cannot be requested again.
            let victim = textures.keys().filter(|id| find_builtin(id).is_none()
                && self.hovered.as_ref() != Some(id) && **id != config.active_wallpaper
                && !config.per_monitor_wallpapers.values().any(|active| active == *id))
                .min_by_key(|id| self.touched.get(*id).copied().unwrap_or(0))
                .or_else(|| textures.keys().find(|id| find_builtin(id).is_none())).cloned();
            if let Some(id) = victim {
                textures.remove(&id);
                self.touched.remove(&id);
            }
        }
    }
}

#[derive(Default)]
struct Gallery {
    key: Option<(LibraryFilter, String)>,
    ids: Vec<String>,
    indices: HashMap<String, usize>,
}

impl Gallery {
    fn refresh(&mut self, config: &AppConfig) {
        self.key = None;
        self.indices.clear();
        self.indices.extend(config.custom_wallpapers.iter().enumerate().map(|(i, w)| (w.id.clone(), i)));
    }

    fn filter(&mut self, config: &AppConfig, filter: LibraryFilter, query: &str) {
        if self.key.as_ref().is_some_and(|(f, q)| *f == filter && q == query) { return; }
        self.key = Some((filter, query.to_owned()));
        self.ids.clear();
        self.ids.extend(config.custom_wallpapers.iter().filter(|cw| match filter {
            LibraryFilter::All => true,
            LibraryFilter::Favorites => config.is_favorite(&cw.id),
            LibraryFilter::MyVideos => cw.kind.is_video(),
            LibraryFilter::Scenes3D => cw.kind.is_3d(),
            LibraryFilter::Shaders => false,
        }).filter(|cw| matches_library_query(query, &cw.name, &cw.description)).map(|cw| cw.id.clone()));
    }
}

fn visible_rows(clip: Rect, top: f32, stride: f32, rows: usize) -> std::ops::Range<usize> {
    let start = (((clip.top() - top) / stride).floor() as usize).min(rows);
    let end = (((clip.bottom() - top) / stride).ceil() as usize).min(rows);
    start..end.max(start)
}


struct UiDeleteOutcome {
    seq: u64,
    id: String,
    toast_kind: Option<ToastKind>,
    toast_msg: Option<String>,
    error: Option<String>,
    telemetry: Option<Box<DaemonTelemetry>>,
    offline_config: Option<Box<AppConfig>>,
    folder_stats: Option<(usize, u64)>,
}

struct AsyncFolderSwitchOutcome {
    config: Box<AppConfig>,
    folder_stats: (usize, u64),
}

/// Bounded 3-thread background pool for extracting crisp 640×360 thumbnails of user videos,
/// `.glb`/`.gltf` 3D models, Parallax scenes, and Web3D folders (prevents thread storms when
/// dropping dozens of files into the Wallpapers folder at once).
fn spawn_custom_thumb_pool(
    egui_ctx: egui::Context,
    shared_wgpu: Option<(wgpu::Device, wgpu::Queue)>,
    res_tx: Sender<ThumbResult>,
) -> Sender<CustomThumbJob> {
    let (job_tx, job_rx) = mpsc::channel::<CustomThumbJob>();
    let shared_rx = Arc::new(Mutex::new(job_rx));

    for worker_idx in 0..3 {
        let rx_clone = Arc::clone(&shared_rx);
        let tx_clone = res_tx.clone();
        let ctx_clone = egui_ctx.clone();
        let wgpu_clone = shared_wgpu.clone();
        let _ = std::thread::Builder::new()
            .name(format!("ourwallpaper-custom-thumb-{worker_idx}"))
            .spawn(move || {
                loop {
                    let job = {
                        let guard = match rx_clone.lock() {
                            Ok(g) => g,
                            Err(_) => break,
                        };
                        guard.recv().ok()
                    };
                    let Some((id, path, kind, generation, previous)) = job else {
                        break;
                    };
                    // Recheck failed sources on workers. An unchanged file never re-enters the decoder.
                    let stamp = thumb_stamp(&path);
                    let pixels = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        if previous == Some(stamp) { return None; }
                        match kind {
                            CustomWallpaperKind::Image => {
                                crate::engine::thumbnail::load_still(Path::new(&path)).ok().map(|img| {
                                    crate::engine::thumbnail::resize_rgba_cover(
                                        &img, img.width(), img.height(), 640, 360,
                                    )
                                })
                            }
                            CustomWallpaperKind::Video | CustomWallpaperKind::YouTubeVideo => {
                                extract_video_thumbnail_rgba(&path).ok()
                            }
                            CustomWallpaperKind::Scene3D => {
                                let p = Path::new(&path);
                                if let Some((ref dev, ref queue)) = wgpu_clone {
                                    render_3d_model_thumbnail_rgba(dev, queue, p).ok()
                                } else {
                                    render_3d_model_thumbnail_headless(p).ok()
                                }
                            }
                            CustomWallpaperKind::Parallax3D => {
                                let p = Path::new(&path);
                                if let Some((ref dev, ref queue)) = wgpu_clone {
                                    render_parallax_thumbnail_rgba(dev, queue, p).ok()
                                } else {
                                    render_parallax_thumbnail_headless(p).ok()
                                }
                            }
                            CustomWallpaperKind::Web3D => {
                                extract_web3d_thumbnail_rgba(Path::new(&path)).ok()
                            }
                        }
                    }))
                    .ok()
                    .flatten();
                    if tx_clone.send((id, pixels, Some((generation, stamp)))).is_err() {
                        break;
                    }
                    ctx_clone.request_repaint();
                }
            });
    }

    job_tx
}

fn spawn_discover_thumb_pool(
    egui_ctx: egui::Context,
    active_gen: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
) -> DiscoverThumbChannels {
    let (job_tx, job_rx) = mpsc::channel::<DiscoverThumbJob>();
    let (res_tx, res_rx) = mpsc::channel::<(String, Option<Vec<u8>>)>();
    let shared_rx = Arc::new(Mutex::new(job_rx));

    for worker_idx in 0..4 {
        let rx_clone = Arc::clone(&shared_rx);
        let tx_clone = res_tx.clone();
        let ctx_clone = egui_ctx.clone();
        let gen_clone = Arc::clone(&active_gen);
        let shutdown_clone = Arc::clone(&shutdown);
        let _ = std::thread::Builder::new()
            .name(format!("ourwallpaper-discover-thumb-{worker_idx}"))
            .spawn(move || {
                loop {
                    if shutdown_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    let job = {
                        let guard = match rx_clone.lock() {
                            Ok(g) => g,
                            Err(_) => break,
                        };
                        guard.recv().ok()
                    };
                    let Some((job_gen, id, url)) = job else {
                        break;
                    };
                    if shutdown_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    // Immediately skip stale thumbnail jobs from previous categories/searches!
                    if job_gen != gen_clone.load(Ordering::Relaxed) {
                        continue;
                    }
                    let rgba = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        load_or_fetch_discover_thumbnail_rgba(&id, &url).ok()
                    }))
                    .ok()
                    .flatten();
                    if shutdown_clone.load(Ordering::Relaxed) {
                        break;
                    }
                    if tx_clone.send((id, rgba)).is_err() {
                        break;
                    }
                    ctx_clone.request_repaint();
                }
            });
    }

    (job_tx, res_rx)
}

struct ControlPanelApp {
    view: ActiveView,
    telemetry: Option<DaemonTelemetry>,
    local_config: AppConfig,
    known_monitors: Vec<MonitorDesc>,
    folder_stats: (usize, u64),
    start_with_windows: bool,
    selected_monitor: Option<String>,
    library_filter: LibraryFilter,
    search_query: String,
    error_banner: Option<String>,
    confirm_delete_id: Option<String>,
    inspector_confirm_delete_id: Option<String>,
    discover_confirm_delete_id: Option<String>,
    deleting_wallpapers: HashSet<String>,
    delete_outcome_tx: Sender<UiDeleteOutcome>,
    delete_outcome_rx: Receiver<UiDeleteOutcome>,
    pending_file_pick_rx: Option<Receiver<Option<std::path::PathBuf>>>,
    pending_folder_pick_rx: Option<Receiver<Option<AsyncFolderSwitchOutcome>>>,
    renaming_wallpaper: Option<(String, String)>,
    rename_focus_requested: bool,
    toasts: ToastQueue,
    focused_once: bool,

    // Live Hover Motion Previews (strictly 1 active worker, >350ms hover, 0 idle CPU)
    hover_preview: HoverPreviewController,
    live_previews: live_preview::LivePreviews,
    frame_hovered_preview: Option<HoverPreviewTarget>,

    // `Ctrl+K` Raycast/Linear-style Command Palette & `Ctrl+F` search focus
    command_palette_open: bool,
    command_palette_query: String,
    command_palette_selected: usize,
    command_palette_focus_requested: bool,
    focus_search_requested: bool,

    // Smooth debounced live-tuning IPC push (for Brightness / Speed drags)
    pending_config_push: bool,
    dirty_pause_mode: bool,
    dirty_keep_other_displays: bool,
    crop_preview: crop::Preview,
    last_config_push: Instant,

    // Async background IPC & folder-sync worker (zero GUI thread blocking!)
    ipc_tx: Sender<UiIpcCmd>,
    ipc_rx: Receiver<UiIpcEvent>,
    mutation_seq: u64,
    ipc_restarts: u8,
    ipc_retry_after: Instant,
    poll_in_flight: bool,
    last_poll: Instant,

    // Unified flagship brand icon texture rendered in Left Sidebar (matches .exe, taskbar & tray)
    brand_icon_tex: Option<TextureHandle>,
    chrome: chrome::Chrome,
    ambient: ambient::Ambient,

    // Crisp 640x360 GPU shader, 3D model & first-frame video thumbnails loaded asynchronously
    thumbnails: HashMap<String, TextureHandle>,
    gallery: Gallery,
    posters: PosterCache,
    thumb_rx: Receiver<ThumbResult>,
    custom_thumb_job_tx: Sender<CustomThumbJob>,

    // Built-In Online 4K Wallpaper Browser (`Discover` tab)
    discover_category: DiscoverCategory,
    discover_quality: DiscoverQuality,
    discover_sort_mode: DiscoverSortMode,
    discover_size_min_input: String,
    discover_size_max_input: String,
    discover_size_range: DiscoverSizeRange,
    discover_search_input: String,
    discover_active_query: String,
    discover_items: Vec<DiscoverItem>,
    discover_next_page: Option<String>,
    discover_failed_next_page: Option<String>,
    discover_loading: bool,
    discover_loading_more: bool,
    discover_error: Option<String>,
    discover_loaded_once: bool,
    discover_req_seq: u64,
    discover_page_tx: Sender<DiscoverPageResult>,
    discover_page_rx: Receiver<DiscoverPageResult>,
    discover_thumb_gen: Arc<AtomicU64>,
    discover_pool_shutdown: Arc<AtomicBool>,
    discover_thumb_job_tx: Sender<DiscoverThumbJob>,
    discover_thumb_rx: Receiver<(String, Option<Vec<u8>>)>,
    discover_thumbs: HashMap<String, TextureHandle>,
    discover_thumbs_last_used: HashMap<String, u64>,
    discover_thumb_touch_seq: u64,
    discover_thumbs_queued: HashSet<String>,
    discover_thumbs_failed: HashSet<String>,
    discover_downloads: HashMap<String, DiscoverDownloadTask>,

    // Two-step Multi-Platform Video URL Quality & FPS picker state (always-visible URL input)
    video_url_input: String,
    url_flow: VideoUrlFlowState,
    url_error: Option<String>,
    cached_free_disk_bytes: Option<(std::path::PathBuf, Instant, Option<u64>)>,
    clock_preview: Option<clock_card::Preview>,
    clock_hex: clock_card::HexDraft,
    stats_tab: bool,
    widget_targets: [Option<String>; 2],
    settings_jump_target: Option<SettingsSection>,
    /// Kept separate from the one-shot scroll request.
    settings_jump_highlight: SettingsSection,
    /// Natural inner height of the tallest top Settings card (equalizes the 2-column row).
    settings_bento_inner_h: f32,
    /// `(card name, rect, intended outer width)` of every Settings card laid out last frame.
    last_settings_card_rects: Vec<(&'static str, Rect, f32)>,
    /// Narrowest settings toggle text column laid out last frame.
    last_min_toggle_text_w: f32,
    /// Draft entry for the Per-App Rules input in Settings.
    app_rule_input: String,
    app_rule_title: bool,
    /// Draft inputs for Smart Playlists & Custom Catalog URLs (v1.3.0).
    playlist_name_input: String,
    custom_catalog_name_input: String,
    custom_catalog_url_input: String,

    // 1-Click Local Steam Workshop Library Scanner (`Add Wallpaper` card)
    steam_scan_loading: bool,
    steam_scan_done: bool,
    steam_local_items: Vec<LocalSteamWorkshopItem>,
    steam_scan_rx: Option<Receiver<Vec<LocalSteamWorkshopItem>>>,
    steam_importing_id: Option<String>,
    steam_import_rx: Option<Receiver<(String, Result<DownloadedVideo, String>)>>,
    steam_notice: Option<String>,

    // Built-In GitHub Releases Auto-Updater (`Settings` top card + hands-free staging banner)
    updater_state: UpdaterUiState,
    updater_startup_checked: bool,
    updater_banner_dismissed: bool,
    updater_relaunching: bool,
    pending_ui_relaunch: Arc<std::sync::Mutex<Option<DeferredUiRelaunch>>>,

    // v1.0.10 Auto 80% bandwidth probe & Static Boot Frame sync state
    bandwidth_probe_rx: Option<Receiver<Result<BandwidthProbeResult, String>>>,
    bandwidth_probe_cancel: Option<Arc<AtomicBool>>,
    bandwidth_probe_error: Option<String>,
    static_sync_in_flight: bool,

    // Automated `--ui-smoke-test` & `--ui-stress-test` 3-pane geometry verification state
    test_mode: UiTestMode,
    smoke_started: Instant,
    stress_step: usize,
    stress_step_inited: bool,
    stress_step_started: Instant,
    last_seen_view: ActiveView,
    init_ms: f64,
    last_left_rect: Rect,
    last_center_rect: Rect,
    last_right_rect: Rect,
    last_stage_content_right: f32,
    last_stage_viewport_right: f32,
    smoke_state: Arc<std::sync::Mutex<UiSmokeVerification>>,
    smoke_done: Arc<AtomicBool>,
}

impl ControlPanelApp {
    #[cfg(test)]
    fn new(
        cc: &eframe::CreationContext<'_>,
        test_mode: UiTestMode,
        smoke_state: Arc<std::sync::Mutex<UiSmokeVerification>>,
        smoke_done: Arc<AtomicBool>,
    ) -> Self {
        Self::with_config(
            AppConfig::default(),
            cc,
            test_mode,
            smoke_state,
            smoke_done,
            Arc::new(std::sync::Mutex::new(None)),
        )
    }

    fn with_config(
        local_config: AppConfig,
        cc: &eframe::CreationContext<'_>,
        test_mode: UiTestMode,
        smoke_state: Arc<std::sync::Mutex<UiSmokeVerification>>,
        smoke_done: Arc<AtomicBool>,
        pending_ui_relaunch: Arc<std::sync::Mutex<Option<DeferredUiRelaunch>>>,
    ) -> Self {
        let init_t0 = Instant::now();
        let (thumb_tx, thumb_rx) = mpsc::channel();
        let (ipc_tx, ipc_rx) = spawn_ipc_worker(cc.egui_ctx.clone());
        let (delete_outcome_tx, delete_outcome_rx) = mpsc::channel();
        let (discover_page_tx, discover_page_rx) = mpsc::channel();
        let discover_thumb_gen = Arc::new(AtomicU64::new(1));
        let discover_pool_shutdown = Arc::new(AtomicBool::new(false));
        let (discover_thumb_job_tx, discover_thumb_rx) = spawn_discover_thumb_pool(
            cc.egui_ctx.clone(),
            Arc::clone(&discover_thumb_gen),
            Arc::clone(&discover_pool_shutdown),
        );

        let shared_wgpu = cc
            .wgpu_render_state
            .as_ref()
            .map(|rs| (rs.device.clone(), rs.queue.clone()));
        let custom_thumb_job_tx =
            spawn_custom_thumb_pool(cc.egui_ctx.clone(), shared_wgpu.clone(), thumb_tx.clone());
        let shared_wgpu_bg = shared_wgpu;
        let bg_tx = thumb_tx;
        let bg_ctx = cc.egui_ctx.clone();
        let _ = std::thread::Builder::new()
            .name("ourwallpaper-shader-thumbs".to_string())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Some((device, queue)) = shared_wgpu_bg {
                        render_builtin_shader_thumbnails_streaming(&device, &queue, |id, rgba| {
                            let _ = bg_tx.send((id, Some(rgba), None));
                            bg_ctx.request_repaint();
                        })
                    } else {
                        let map = render_builtin_shader_thumbnails_headless()?;
                        for (id, rgba) in map {
                            let _ = bg_tx.send((id, Some(rgba), None));
                            bg_ctx.request_repaint();
                        }
                        Ok(())
                    }
                }));

                match outcome {
                    Ok(Ok(())) => {
                        log::info!("Async GPU shader preview thumbnails finished loading");
                    }
                    Ok(Err(err)) => {
                        log::warn!("Async GPU shader preview generation failed gracefully: {err}");
                    }
                    Err(_) => {
                        log::warn!(
                            "Async GPU shader preview thread caught panic; using fallback gradients"
                        );
                    }
                }
            });

        set_active_youtube_cookies_browser(&local_config.youtube_cookies_browser);
        let known_monitors = enumerate_monitors();
        // Start on the only enabled screen for a split setup or legacy primary-only scope.
        let widget_targets = [false, true].map(|stats| {
            let mut on = known_monitors.iter().filter(|m| {
                let (c, s) = local_config.widgets_for(m.widget_id(), m.is_primary);
                if stats { s.enabled } else { c.enabled }
            });
            let first = on.next()?;
            (known_monitors.len() > 1 && on.next().is_none()).then(|| first.widget_id().to_owned())
        });
        let start_with_windows = crate::platform::startup::is_start_with_windows_enabled();

        let mut app = Self {
            view: ActiveView::Library,
            telemetry: None,
            local_config,
            known_monitors,
            folder_stats: (0, 0),
            start_with_windows,
            selected_monitor: None,
            library_filter: LibraryFilter::All,
            search_query: String::new(),
            error_banner: None,
            confirm_delete_id: None,
            inspector_confirm_delete_id: None,
            discover_confirm_delete_id: None,
            deleting_wallpapers: HashSet::new(),
            delete_outcome_tx,
            delete_outcome_rx,
            pending_file_pick_rx: None,
            pending_folder_pick_rx: None,
            renaming_wallpaper: None,
            rename_focus_requested: false,
            toasts: ToastQueue::new(),
            focused_once: false,
            hover_preview: HoverPreviewController::new(),
            live_previews: Default::default(),
            frame_hovered_preview: None,
            command_palette_open: false,
            command_palette_query: String::new(),
            command_palette_selected: 0,
            command_palette_focus_requested: false,
            focus_search_requested: false,
            pending_config_push: false,
            dirty_pause_mode: false,
            dirty_keep_other_displays: false,
            crop_preview: crop::Preview::default(),
            last_config_push: Instant::now() - Duration::from_secs(1),
            ipc_tx,
            ipc_rx,
            mutation_seq: 0,
            ipc_restarts: 0,
            ipc_retry_after: Instant::now(),
            poll_in_flight: false,
            last_poll: Instant::now() - Duration::from_secs(5),
            brand_icon_tex: None,
            chrome: chrome::Chrome::default(),
            ambient: ambient::Ambient::default(),
            thumbnails: HashMap::new(),
            gallery: Gallery::default(),
            posters: PosterCache::default(),
            thumb_rx,
            custom_thumb_job_tx,
            discover_category: DiscoverCategory::All,
            discover_quality: DiscoverQuality::default(),
            discover_sort_mode: DiscoverSortMode::Default,
            discover_size_min_input: String::new(),
            discover_size_max_input: String::new(),
            discover_size_range: DiscoverSizeRange::default(),
            discover_search_input: String::new(),
            discover_active_query: String::new(),
            discover_items: Vec::new(),
            discover_next_page: None,
            discover_failed_next_page: None,
            discover_loading: false,
            discover_loading_more: false,
            discover_error: None,
            discover_loaded_once: false,
            discover_req_seq: 0,
            discover_page_tx,
            discover_page_rx,
            discover_thumb_gen,
            discover_pool_shutdown,
            discover_thumb_job_tx,
            discover_thumb_rx,
            discover_thumbs: HashMap::new(),
            discover_thumbs_last_used: HashMap::new(),
            discover_thumb_touch_seq: 0,
            discover_thumbs_queued: HashSet::new(),
            discover_thumbs_failed: HashSet::new(),
            discover_downloads: HashMap::new(),
            video_url_input: String::new(),
            url_flow: VideoUrlFlowState::Idle,
            url_error: None,
            cached_free_disk_bytes: None,
            clock_preview: None,
            clock_hex: Default::default(),
            stats_tab: false,
            widget_targets,
            settings_jump_target: None,
            settings_jump_highlight: SettingsSection::General,
            settings_bento_inner_h: 0.0,
            last_settings_card_rects: Vec::new(),
            last_min_toggle_text_w: f32::INFINITY,
            app_rule_input: String::new(),
            app_rule_title: false,
            playlist_name_input: String::new(),
            custom_catalog_name_input: String::new(),
            custom_catalog_url_input: String::new(),
            steam_scan_loading: false,
            steam_scan_done: false,
            steam_local_items: Vec::new(),
            steam_scan_rx: None,
            steam_importing_id: None,
            steam_import_rx: None,
            steam_notice: None,
            updater_state: UpdaterUiState::default_idle(),
            updater_startup_checked: false,
            updater_banner_dismissed: false,
            updater_relaunching: false,
            pending_ui_relaunch,
            bandwidth_probe_rx: None,
            bandwidth_probe_cancel: None,
            bandwidth_probe_error: None,
            static_sync_in_flight: false,
            test_mode,
            smoke_started: Instant::now(),
            stress_step: 0,
            stress_step_inited: false,
            stress_step_started: Instant::now(),
            last_seen_view: ActiveView::Library,
            init_ms: 0.0,
            last_left_rect: Rect::NOTHING,
            last_center_rect: Rect::NOTHING,
            last_right_rect: Rect::NOTHING,
            last_stage_content_right: 0.0,
            last_stage_viewport_right: 0.0,
            smoke_state,
            smoke_done,
        };

        if test_mode == UiTestMode::Stress {
            // Seed synthetic cards + Step 2 URL state so stress checks inspect real populated widgets
            // without touching disk or hitting live network during layout checks.
            app.discover_loaded_once = true;
            for i in 1..=6 {
                app.discover_items.push(DiscoverItem {
                    id: format!("stress_{i}"),
                    title: format!("Northern Lights Alpine Horizon Wallpaper #{i} 4K Ultra HD"),
                    category: "Space & Sci-Fi".to_string(),
                    quality_badge: "4K".to_string(),
                    has_4k: true,
                    has_2k: false,
                    has_1080p: true,
                    fps: 30,
                    duration_sec: 12,
                    size_4k_mb: 42.5,
                    size_1080p_mb: 24.0,
                    page_url: "https://github.com/itsALONE/OurWallpaper".to_string(),
                    thumb_url: String::new(),
                    preview_url: None,
                    download_url_4k: None,
                    download_url_4k_light: None,
                    download_url_hd: String::new(),
                    download_url_hd_light: None,
                });
                app.discover_thumbs_failed.insert(format!("stress_{i}"));
            }
            app.local_config.custom_wallpapers.insert(
                0,
                CustomWallpaper {
                    id: "stress_custom_1".to_string(),
                    name: "شفق星空🌌".repeat(20),
                    kind: CustomWallpaperKind::YouTubeVideo,
                    path: "C:\\stress_dummy.mp4".to_string(),
                    description: "TRUE 4K · 3840×2160 · 60 FPS".to_string(),
                    video_width: Some(3840),
                    video_height: Some(2160),
                    video_fps: Some(60),
                    file_size_bytes: Some(52_000_000),
                },
            );
            app.video_url_input = "https://www.youtube.com/watch?v=7fmW9faGDDI".to_string();
            app.url_flow = VideoUrlFlowState::Selecting {
                info: VideoProbeInfo {
                    url: app.video_url_input.clone(),
                    title: "Stress Test 4K Video".to_string(),
                    tiers: [
                        crate::engine::youtube::TierAvailability {
                            tier: QualityTier::P480,
                            available: true,
                            has_60fps: false,
                            size_30fps_bytes: 42 * 1024 * 1024,
                            size_30fps_estimated: false,
                            size_60fps_bytes: 0,
                            size_60fps_estimated: false,
                        },
                        crate::engine::youtube::TierAvailability {
                            tier: QualityTier::P720,
                            available: true,
                            has_60fps: true,
                            size_30fps_bytes: 85 * 1024 * 1024,
                            size_30fps_estimated: false,
                            size_60fps_bytes: 120 * 1024 * 1024,
                            size_60fps_estimated: false,
                        },
                        crate::engine::youtube::TierAvailability {
                            tier: QualityTier::P1080,
                            available: true,
                            has_60fps: true,
                            size_30fps_bytes: 180 * 1024 * 1024,
                            size_30fps_estimated: false,
                            size_60fps_bytes: 260 * 1024 * 1024,
                            size_60fps_estimated: false,
                        },
                        crate::engine::youtube::TierAvailability {
                            tier: QualityTier::P1440,
                            available: true,
                            has_60fps: true,
                            size_30fps_bytes: 340 * 1024 * 1024,
                            size_30fps_estimated: true,
                            size_60fps_bytes: 480 * 1024 * 1024,
                            size_60fps_estimated: true,
                        },
                        crate::engine::youtube::TierAvailability {
                            tier: QualityTier::P2160,
                            available: true,
                            has_60fps: true,
                            size_30fps_bytes: 680 * 1024 * 1024,
                            size_30fps_estimated: true,
                            size_60fps_bytes: 1_240 * 1024 * 1024,
                            size_60fps_estimated: true,
                        },
                    ],
                    default_tier: QualityTier::P2160,
                    default_fps: 60,
                    duration_secs: Some(3600.0),
                    steam_workshop: None,
                    direct_streams: HashMap::new(),
                    yt_streams: HashMap::new(),
                },
                custom_name: "Stress Test 4K Video".to_string(),
                selected_tier: QualityTier::P2160,
                selected_fps: 60,
                use_clip: true,
                clip_start_input: "00:00".to_string(),
                clip_end_input: "00:30".to_string(),
            };
        } else {
            app.request_async_poll(true);
        }
        app.refresh_gallery();
        app.init_ms = init_t0.elapsed().as_secs_f64() * 1000.0;
        app
    }

    fn current_active_wallpaper_id(&self) -> String {
        let live = self.telemetry.as_ref().map(|t| (&t.config, t.displayed_wallpapers.as_slice()));
        inspector_wallpaper(&self.local_config, self.selected_monitor.as_deref(), live).to_owned()
    }

    fn request_async_poll(&mut self, sync_folder: bool) {
        if self.poll_in_flight {
            return;
        }
        self.last_poll = Instant::now();
        self.poll_in_flight = self.ipc_tx.send(UiIpcCmd::PollStatus {
            seq: self.mutation_seq,
            sync_folder,
        }).is_ok();
    }

    fn trigger_static_sync_ipc(&mut self, wallpaper_id: Option<String>, label: String) {
        if self.static_sync_in_flight {
            return;
        }
        self.static_sync_in_flight = self.ipc_tx
            .send(UiIpcCmd::SyncStaticFrame { wallpaper_id, label }).is_ok();
    }

    fn poll_ipc_events(&mut self, ctx: &egui::Context) {
        let mut config_updated = false;
        loop {
            let ev = match self.ipc_rx.try_recv() {
                Ok(ev) => ev,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.poll_in_flight = false;
                    self.static_sync_in_flight = false;
                    self.telemetry = None;
                    if self.ipc_restarts >= 3 {
                        self.error_banner = Some("Studio IPC worker stopped. Reopen Studio to retry.".into());
                        break;
                    }
                    let now = Instant::now();
                    if now < self.ipc_retry_after {
                        ctx.request_repaint_after(self.ipc_retry_after - now);
                        break;
                    }
                    self.ipc_restarts += 1;
                    self.ipc_retry_after = now + Duration::from_secs(self.ipc_restarts.into());
                    log::warn!("Studio IPC disconnected, restart {}/3", self.ipc_restarts);
                    (self.ipc_tx, self.ipc_rx) = spawn_ipc_worker(ctx.clone());
                    // Resync state only. Never replay a potentially committed mutation.
                    self.request_async_poll(false);
                    ctx.request_repaint_after(Duration::from_secs(1));
                    break;
                }
            };
            match ev {
                UiIpcEvent::Telemetry {
                    seq,
                    telemetry,
                    folder_stats,
                } => {
                    if seq < self.mutation_seq {
                        continue;
                    }
                    self.folder_stats = folder_stats;
                    if !telemetry.monitors.is_empty() {
                        self.known_monitors = telemetry.monitors.clone();
                        prune_stale_selected_monitor(&mut self.selected_monitor, &self.known_monitors);
                    }
                    self.start_with_windows = telemetry.start_with_windows;
                    if !self.pending_config_push {
                        self.local_config = telemetry.config.clone();
                        config_updated = true;
                    } else {
                        // Keep tray-toggled auto-pause rules synced even during unrelated slider drags.
                        if !self.dirty_pause_mode {
                            self.local_config.pause_mode = telemetry.config.pause_mode;
                        }
                        if !self.dirty_keep_other_displays {
                            self.local_config.keep_other_displays_running =
                                telemetry.config.keep_other_displays_running;
                        }
                    }
                    self.telemetry = Some(*telemetry);
                }
                UiIpcEvent::OfflineConfig {
                    seq,
                    config,
                    folder_stats,
                } => {
                    if seq < self.mutation_seq {
                        continue;
                    }
                    self.telemetry = None;
                    self.folder_stats = folder_stats;
                    if !self.pending_config_push {
                        self.local_config = *config;
                        config_updated = true;
                    }
                }
                UiIpcEvent::StartupState { seq, enabled } => {
                    if seq >= self.mutation_seq {
                        self.start_with_windows = enabled;
                    }
                }
                UiIpcEvent::StaticSyncFinished => {
                    self.static_sync_in_flight = false;
                }
                UiIpcEvent::Toast { kind, message } => {
                    self.toasts.push(kind, message);
                }
                UiIpcEvent::Error(msg) => {
                    self.error_banner = Some(msg);
                }
                UiIpcEvent::PollFinished => {
                    self.poll_in_flight = false;
                }
            }
        }

        if config_updated {
            set_active_youtube_cookies_browser(&self.local_config.youtube_cookies_browser);
            let valid_ids: HashSet<&str> = BUILTIN_SHADERS
                .iter()
                .map(|s| s.id)
                .chain(
                    self.local_config
                        .custom_wallpapers
                        .iter()
                        .map(|c| c.id.as_str()),
                )
                .collect();
            self.thumbnails.retain(|k, _| valid_ids.contains(k.as_str()));
            self.posters.video_thumb_in_flight.retain(|k, _| valid_ids.contains(k.as_str()));
            self.posters.failed.retain(|k, _| valid_ids.contains(k.as_str()));
            self.posters.touched.retain(|k, _| valid_ids.contains(k.as_str()));
            if let Some(ref cid) = self.confirm_delete_id
                && !valid_ids.contains(cid.as_str())
            {
                self.confirm_delete_id = None;
            }
            if let Some(ref cid) = self.inspector_confirm_delete_id
                && !valid_ids.contains(cid.as_str())
            {
                self.inspector_confirm_delete_id = None;
            }
            if let Some(ref cid) = self.discover_confirm_delete_id
                && !valid_ids.contains(cid.as_str())
            {
                self.discover_confirm_delete_id = None;
            }
            self.refresh_gallery();
        }
    }

    fn refresh_gallery(&mut self) {
        self.gallery.refresh(&self.local_config);
        if self.test_mode == UiTestMode::Stress { return; }
        for id in std::iter::once(&self.local_config.active_wallpaper)
            .chain(self.local_config.per_monitor_wallpapers.values()) {
            if let Some(&i) = self.gallery.indices.get(id) {
                self.posters.request(&self.local_config.custom_wallpapers[i], &self.thumbnails, &self.custom_thumb_job_tx);
            }
        }
    }

    fn poll_thumbnails(&mut self, ctx: &egui::Context) {
        for _ in 0..THUMB_UPLOADS {
            let Ok((id, pixels, source)) = self.thumb_rx.try_recv() else { return };
            let pixels = pixels.filter(|p| p.len() == (THUMB_WIDTH * THUMB_HEIGHT * 4) as usize);
            if let Some((generation, stamp)) = source
                && !self.posters.complete(&id, generation, stamp, pixels.is_some()) {
                continue;
            }
            if let Some(rgba) = pixels {
                let img = ColorImage::from_rgba_unmultiplied(
                    [THUMB_WIDTH as usize, THUMB_HEIGHT as usize], &rgba,
                );
                let handle = ctx.load_texture(format!("thumb_{id}"), img, TextureOptions::LINEAR);
                self.ambient.record(&handle, &rgba, &self.thumbnails, &self.discover_thumbs);
                self.posters.insert(id, handle, &mut self.thumbnails, &self.local_config);
            }
        }
        ctx.request_repaint();
    }

    fn is_url_busy(&self) -> bool {
        matches!(
            self.url_flow,
            VideoUrlFlowState::Probing { .. } | VideoUrlFlowState::Downloading { .. }
        )
    }

    fn poll_video_url_flow(&mut self) {
        let mut next_state: Option<VideoUrlFlowState> = None;
        let mut completed_video = None;
        let mut completed_custom_name: Option<String> = None;
        let mut completed_target_monitor: Option<String> = None;

        match &mut self.url_flow {
            VideoUrlFlowState::Probing {
                rx,
                status,
                progress,
                ..
            } => loop {
                match rx.try_recv() {
                    Ok(ProbeUpdate::Status(msg)) => {
                        *status = msg;
                        *progress = None;
                    }
                    Ok(ProbeUpdate::Progress { fraction, message }) => {
                        *status = message;
                        *progress = Some(fraction);
                    }
                    Ok(ProbeUpdate::Ready(info)) => {
                        let info = *info;
                        let tier = info.default_tier;
                        let fps = info.default_fps;
                        let custom_name = sanitize_video_title(&info.title);
                        let use_clip = info.supports_clip_range();
                        self.url_error = None;
                        next_state = Some(VideoUrlFlowState::Selecting {
                            info,
                            custom_name,
                            selected_tier: tier,
                            selected_fps: fps,
                            use_clip,
                            clip_start_input: "00:00".to_string(),
                            clip_end_input: "00:30".to_string(),
                        });
                        break;
                    }
                    Ok(ProbeUpdate::Cancelled) => {
                        self.url_error = None;
                        next_state = Some(VideoUrlFlowState::Idle);
                        break;
                    }
                    Ok(ProbeUpdate::Failed(err)) => {
                        self.url_error = Some(err);
                        next_state = Some(VideoUrlFlowState::Idle);
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.url_error = Some(
                            "Quality check ended unexpectedly. Please try again.".to_string(),
                        );
                        next_state = Some(VideoUrlFlowState::Idle);
                        break;
                    }
                }
            },
            VideoUrlFlowState::Downloading {
                info,
                custom_name,
                selected_tier,
                selected_fps,
                use_clip,
                clip_start_input,
                clip_end_input,
                target_monitor,
                rx,
                status,
                progress,
                ..
            } => loop {
                match rx.try_recv() {
                    Ok(DownloadUpdate::Status(msg)) => {
                        *status = msg;
                    }
                    Ok(DownloadUpdate::Progress { fraction, message }) => {
                        *progress = fraction;
                        *status = message;
                    }
                    Ok(DownloadUpdate::Completed(video)) => {
                        *progress = 1.0;
                        *status = "Applying wallpaper...".to_string();
                        completed_custom_name = Some(custom_name.clone());
                        completed_target_monitor = target_monitor.clone();
                        completed_video = Some(video);
                        next_state = Some(VideoUrlFlowState::Idle);
                        break;
                    }
                    Ok(DownloadUpdate::Cancelled) => {
                        self.url_error = None;
                        next_state = Some(VideoUrlFlowState::Selecting {
                            info: info.clone(),
                            custom_name: custom_name.clone(),
                            selected_tier: *selected_tier,
                            selected_fps: *selected_fps,
                            use_clip: *use_clip,
                            clip_start_input: clip_start_input.clone(),
                            clip_end_input: clip_end_input.clone(),
                        });
                        break;
                    }
                    Ok(DownloadUpdate::Failed(err)) => {
                        self.url_error = Some(err);
                        next_state = Some(VideoUrlFlowState::Selecting {
                            info: info.clone(),
                            custom_name: custom_name.clone(),
                            selected_tier: *selected_tier,
                            selected_fps: *selected_fps,
                            use_clip: *use_clip,
                            clip_start_input: clip_start_input.clone(),
                            clip_end_input: clip_end_input.clone(),
                        });
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        self.url_error =
                            Some("Download ended unexpectedly. Please try again.".to_string());
                        next_state = Some(VideoUrlFlowState::Selecting {
                            info: info.clone(),
                            custom_name: custom_name.clone(),
                            selected_tier: *selected_tier,
                            selected_fps: *selected_fps,
                            use_clip: *use_clip,
                            clip_start_input: clip_start_input.clone(),
                            clip_end_input: clip_end_input.clone(),
                        });
                        break;
                    }
                }
            },
            _ => {}
        }

        if let Some(st) = next_state {
            self.url_flow = st;
        }

        if let Some(video) = completed_video {
            let final_name = completed_custom_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(sanitize_video_title)
                .unwrap_or_else(|| sanitize_video_title(&video.title));

            let path_str = video.path.to_string_lossy().to_string();
            let source_label = video.source_label.clone();
            let kind = video.kind.clone();
            let target_monitor = completed_target_monitor;

            self.insert_local_custom_wallpaper(
                final_name.clone(),
                path_str.clone(),
                kind.clone(),
                source_label.clone(),
                true,
                target_monitor.as_deref(),
            );
            self.refresh_gallery();
            reset_url_flow_after_download(
                &mut self.video_url_input,
                &mut self.url_flow,
                &mut self.url_error,
            );
            self.error_banner = None;
            self.toasts
                .push(ToastKind::Success, format!("Saved and applied '{final_name}'"));
            if self.view == ActiveView::AddWallpaper {
                self.library_filter = LibraryFilter::All;
                self.search_query.clear();
                self.view = ActiveView::Library;
            }

            self.mutation_seq = self.mutation_seq.wrapping_add(1);
            let _ = self.ipc_tx.send(UiIpcCmd::ImportVideo {
                seq: self.mutation_seq,
                name: final_name,
                path: path_str,
                from_youtube: true,
                source_label: Some(source_label),
                kind: Some(kind),
                apply: true,
                monitor: target_monitor,
            });
        }
    }

    fn insert_local_custom_wallpaper(
        &mut self,
        name: String,
        path: String,
        kind: CustomWallpaperKind,
        description: String,
        make_active: bool,
        target_monitor: Option<&str>,
    ) -> String {
        let key = normalize_path_key(&path);
        let id = if let Some(pos) = self
            .local_config
            .custom_wallpapers
            .iter()
            .position(|w| normalize_path_key(&w.path) == key)
        {
            let mut existing = self.local_config.custom_wallpapers.remove(pos);
            existing.name = name;
            existing.description = description;
            existing.kind = kind;
            let id = existing.id.clone();
            self.local_config.custom_wallpapers.insert(0, existing);
            id
        } else {
            let new_id = deterministic_file_wallpaper_id(&path);
            let file_size_bytes = std::fs::metadata(&path).ok().map(|m| m.len());
            self.local_config.custom_wallpapers.insert(
                0,
                CustomWallpaper {
                    id: new_id.clone(),
                    name,
                    kind,
                    path,
                    description,
                    video_width: None,
                    video_height: None,
                    video_fps: None,
                    file_size_bytes,
                },
            );
            new_id
        };

        self.thumbnails.remove(&id);
        self.posters.forget(&id);
        self.refresh_gallery();

        if make_active {
            if let Some(mon) = target_monitor {
                self.local_config
                    .per_monitor_wallpapers
                    .insert(mon.to_string(), id.clone());
            } else {
                self.local_config.active_wallpaper = id.clone();
                self.local_config.per_monitor_wallpapers.clear();
            }
        }
        id
    }

    fn find_installed_discover_wallpaper(&self, item: &DiscoverItem) -> Option<CustomWallpaper> {
        let tag = item.file_id_tag().to_lowercase();
        self.local_config
            .custom_wallpapers
            .iter()
            .find(|cw| cw.path.to_lowercase().contains(&tag))
            .cloned()
    }

    fn find_installed_steam_wallpaper_id(&self, item: &LocalSteamWorkshopItem) -> Option<String> {
        let tag = format!("[steam_{}]", item.item_id).to_lowercase();
        let norm_title = item.title.trim().to_lowercase();
        self.local_config
            .custom_wallpapers
            .iter()
            .find(|cw| {
                cw.path.to_lowercase().contains(&tag)
                    || (cw.description.to_lowercase().contains("steam workshop")
                        && cw.name.trim().to_lowercase() == norm_title)
            })
            .map(|cw| cw.id.clone())
    }

    fn request_discover_page(&mut self, ctx: &egui::Context, url: String, append: bool) {
        self.discover_loaded_once = true;
        self.discover_req_seq = self.discover_req_seq.wrapping_add(1);
        let req_seq = self.discover_req_seq;
        self.discover_error = None;
        if append {
            self.discover_loading_more = true;
            self.discover_failed_next_page = Some(url.clone());
        } else {
            // Cancel any queued stale thumbnail jobs from the previous category/search immediately.
            self.discover_thumb_gen.fetch_add(1, Ordering::Relaxed);
            self.discover_loading = true;
            self.discover_loading_more = false;
            self.discover_items.clear();
            self.discover_next_page = None;
            self.discover_failed_next_page = None;
            self.discover_thumbs_queued.clear();
            self.discover_thumbs_failed.clear();
        }

        let tx = self.discover_page_tx.clone();
        let bg_ctx = ctx.clone();
        let custom_catalogs = self.local_config.custom_catalog_urls.clone();
        let _ = std::thread::Builder::new()
            .name("ourwallpaper-discover-fetch".to_string())
            .spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    fetch_discover_page_with_catalogs(&url, &custom_catalogs)
                        .map_err(|e| e.to_string())
                }))
                .unwrap_or_else(|_| Err("Unexpected error loading Discover catalog.".to_string()));
                let _ = tx.send((req_seq, append, res));
                bg_ctx.request_repaint();
            });
    }

    fn touch_discover_thumb(&mut self, id: &str) {
        self.discover_thumb_touch_seq = self.discover_thumb_touch_seq.saturating_add(1);
        self.discover_thumbs_last_used
            .insert(id.to_string(), self.discover_thumb_touch_seq);
    }

    fn ensure_discover_thumb_queued(&mut self, id: &str, thumb_url: &str) {
        if self.discover_thumbs.contains_key(id)
            || self.discover_thumbs_queued.contains(id)
            || self.discover_thumbs_failed.contains(id)
        {
            return;
        }
        let cur_gen = self.discover_thumb_gen.load(Ordering::Relaxed);
        self.discover_thumbs_queued.insert(id.to_string());
        let _ = self
            .discover_thumb_job_tx
            .send((cur_gen, id.to_string(), thumb_url.to_string()));
    }

    fn queue_discover_thumbnails(&mut self) {
        // Prefetch only the leading viewport batch; cards further down queue on demand as they scroll near view.
        let batch: Vec<(String, String)> = self
            .discover_items
            .iter()
            .take(DISCOVER_THUMB_PREFETCH_BATCH)
            .filter(|item| {
                !self.discover_thumbs.contains_key(&item.id)
                    && !self.discover_thumbs_queued.contains(&item.id)
                    && !self.discover_thumbs_failed.contains(&item.id)
            })
            .map(|item| (item.id.clone(), item.thumb_url.clone()))
            .collect();
        for (id, url) in batch {
            self.ensure_discover_thumb_queued(&id, &url);
        }
    }

    fn start_discover_download(&mut self, ctx: &egui::Context, item: DiscoverItem) {
        if self.discover_downloads.contains_key(&item.id) {
            return;
        }

        let item_id = item.id.clone();
        let item_title = item.title.clone();
        let out_dir = self.local_config.resolved_wallpapers_dir();
        let target_monitor = self.selected_monitor.clone();
        let quality = self.discover_quality;
        let max_size_mb = self.local_config.max_download_size_mb;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let bg_ctx = ctx.clone();

        self.discover_downloads.insert(
            item_id,
            DiscoverDownloadTask {
                item_title,
                cancel,
                rx,
                status: "Connecting...".to_string(),
                progress: 0.0,
                target_monitor,
            },
        );

        let speed_limit_kbps = self.local_config.download_speed_limit_kbps;
        let _ = std::thread::Builder::new()
            .name("ourwallpaper-discover-dl".to_string())
            .spawn(move || {
                let tx_u = tx.clone();
                let ctx_u = bg_ctx.clone();
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    download_discover_wallpaper(
                        &item,
                        &out_dir,
                        quality,
                        max_size_mb,
                        speed_limit_kbps,
                        cancel_bg,
                        move |u| {
                            let _ = tx_u.send(u);
                            ctx_u.request_repaint();
                        },
                    )
                }));
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        let _ = tx.send(DownloadUpdate::Failed(err.to_string()));
                        bg_ctx.request_repaint();
                    }
                    Err(_) => {
                        let _ = tx.send(DownloadUpdate::Failed(
                            "Unexpected error while downloading wallpaper.".to_string(),
                        ));
                        bg_ctx.request_repaint();
                    }
                }
            });
    }

    fn poll_discover_events(&mut self, ctx: &egui::Context) {
        // 1. Page results
        while let Ok((seq, append, res)) = self.discover_page_rx.try_recv() {
            if seq != self.discover_req_seq {
                continue;
            }
            self.discover_loading = false;
            self.discover_loading_more = false;
            match res {
                Ok(page) => {
                    self.discover_error = None;
                    self.discover_failed_next_page = None;
                    if append {
                        let mut existing: HashSet<String> =
                            self.discover_items.iter().map(|i| i.id.clone()).collect();
                        for it in page.items {
                            if existing.insert(it.id.clone()) {
                                self.discover_items.push(it);
                            }
                        }
                    } else {
                        self.discover_items = page.items;
                    }
                    self.discover_next_page = page.next_page_url;
                    self.queue_discover_thumbnails();
                }
                Err(err) => {
                    self.discover_error = Some(err);
                    if !append {
                        self.discover_failed_next_page = None;
                    }
                }
            }
        }

        // 2. Async cached thumbnails
        while let Ok((id, maybe_rgba)) = self.discover_thumb_rx.try_recv() {
            self.discover_thumbs_queued.remove(&id);
            if let Some(rgba) = maybe_rgba {
                let img = ColorImage::from_rgba_unmultiplied(
                    [THUMB_WIDTH as usize, THUMB_HEIGHT as usize],
                    &rgba,
                );
                let handle =
                    ctx.load_texture(format!("discover_thumb_{id}"), img, TextureOptions::LINEAR);
                self.discover_thumbs_failed.remove(&id);
                self.ambient.record(&handle, &rgba, &self.thumbnails, &self.discover_thumbs);
                self.touch_discover_thumb(&id);
                self.discover_thumbs.insert(id, handle);
            } else {
                self.discover_thumbs_failed.insert(id);
            }
        }

        // Keep GPU thumbnail cache strictly bounded (<= 220 textures) using LRU eviction,
        // without rebuilding active-ID HashSets on every idle frame.
        if self.discover_thumbs.len() > MAX_DISCOVER_THUMBS
            || self.discover_thumbs_failed.len() > MAX_DISCOVER_THUMBS
        {
            let active_ids: HashSet<&str> = self
                .discover_items
                .iter()
                .map(|i| i.id.as_str())
                .collect();
            evict_discover_thumbs_lru(
                &mut self.discover_thumbs,
                &mut self.discover_thumbs_last_used,
                &mut self.discover_thumbs_queued,
                &mut self.discover_thumbs_failed,
                &active_ids,
                MAX_DISCOVER_THUMBS,
            );
        }

        // 3. Per-card active Discover downloads
        let mut finished_ids: Vec<String> = Vec::new();
        let mut completed_imports: Vec<(String, DownloadedVideo, Option<String>)> = Vec::new();
        let mut failed_msgs: Vec<String> = Vec::new();

        for (id, task) in &mut self.discover_downloads {
            loop {
                match task.rx.try_recv() {
                    Ok(DownloadUpdate::Status(msg)) => {
                        task.status = msg;
                    }
                    Ok(DownloadUpdate::Progress { fraction, message }) => {
                        task.progress = fraction;
                        task.status = message;
                    }
                    Ok(DownloadUpdate::Completed(video)) => {
                        task.progress = 1.0;
                        task.status = "Applying wallpaper...".to_string();
                        completed_imports.push((
                            id.clone(),
                            video,
                            task.target_monitor.clone(),
                        ));
                        finished_ids.push(id.clone());
                        break;
                    }
                    Ok(DownloadUpdate::Cancelled) => {
                        finished_ids.push(id.clone());
                        break;
                    }
                    Ok(DownloadUpdate::Failed(err)) => {
                        failed_msgs.push(format!("{}: {err}", task.item_title));
                        finished_ids.push(id.clone());
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        finished_ids.push(id.clone());
                        break;
                    }
                }
            }
        }

        for id in finished_ids {
            self.discover_downloads.remove(&id);
        }
        if let Some(msg) = failed_msgs.into_iter().last() {
            // Single clean dismissible alert banner (never duplicate with a simultaneous red toast)
            self.error_banner = Some(msg);
        }

        for (discover_id, video, target_monitor) in completed_imports {
            let final_name = sanitize_video_title(&video.title);
            let path_str = video.path.to_string_lossy().to_string();
            let source_label = video.source_label.clone();
            let kind = video.kind.clone();

            let wp_id = self.insert_local_custom_wallpaper(
                final_name.clone(),
                path_str.clone(),
                kind.clone(),
                source_label.clone(),
                true,
                target_monitor.as_deref(),
            );
            // Instantly seed the Right Inspector preview with the cached Discover thumbnail
            if let Some(tex) = self.discover_thumbs.get(&discover_id).cloned() {
                self.posters.insert(wp_id, tex, &mut self.thumbnails, &self.local_config);
            } else {
                self.refresh_gallery();
            }
            self.error_banner = None;

            self.mutation_seq = self.mutation_seq.wrapping_add(1);
            let _ = self.ipc_tx.send(UiIpcCmd::ImportVideo {
                seq: self.mutation_seq,
                name: final_name,
                path: path_str,
                from_youtube: true,
                source_label: Some(source_label),
                kind: Some(kind),
                apply: true,
                monitor: target_monitor,
            });
        }
    }

    fn start_local_steam_scan(&mut self, ctx: &egui::Context) {
        if self.steam_scan_loading {
            return;
        }
        self.steam_scan_loading = true;
        self.steam_notice = None;
        let (tx, rx) = mpsc::channel();
        self.steam_scan_rx = Some(rx);
        let bg_ctx = ctx.clone();

        let _ = std::thread::Builder::new()
            .name("ourwallpaper-steam-scan".to_string())
            .spawn(move || {
                let items = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    scan_local_steam_workshop_items,
                ))
                .unwrap_or_default();
                let _ = tx.send(items);
                bg_ctx.request_repaint();
            });
    }

    fn start_local_steam_import(
        &mut self,
        ctx: &egui::Context,
        item: LocalSteamWorkshopItem,
    ) {
        if self.steam_importing_id.is_some() {
            return;
        }
        let item_id = item.item_id.clone();
        let out_dir = self.local_config.resolved_wallpapers_dir();
        let (tx, rx) = mpsc::channel();
        self.steam_importing_id = Some(item_id.clone());
        self.steam_import_rx = Some(rx);
        self.steam_notice = None;
        let bg_ctx = ctx.clone();

        let _ = std::thread::Builder::new()
            .name("ourwallpaper-steam-import".to_string())
            .spawn(move || {
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    import_local_steam_workshop_item(&item, &out_dir).map_err(|e| e.to_string())
                }))
                .unwrap_or_else(|_| Err("Unexpected error importing local Steam item.".to_string()));
                let _ = tx.send((item_id, res));
                bg_ctx.request_repaint();
            });
    }

    fn poll_local_steam_events(&mut self) {
        if let Some(ref rx) = self.steam_scan_rx {
            match rx.try_recv() {
                Ok(items) => {
                    self.steam_local_items = items;
                    self.steam_scan_loading = false;
                    self.steam_scan_done = true;
                    self.steam_scan_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.steam_scan_loading = false;
                    self.steam_scan_done = true;
                    self.steam_scan_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        let mut finished_import: Option<(String, Result<DownloadedVideo, String>)> = None;
        let mut clear_import_rx = false;
        if let Some(ref rx) = self.steam_import_rx {
            match rx.try_recv() {
                Ok(res) => {
                    finished_import = Some(res);
                    clear_import_rx = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.steam_importing_id = None;
                    clear_import_rx = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if clear_import_rx {
            self.steam_import_rx = None;
            self.steam_importing_id = None;
        }

        if let Some((_item_id, outcome)) = finished_import {
            match outcome {
                Ok(video) => {
                    let final_name = sanitize_video_title(&video.title);
                    let path_str = video.path.to_string_lossy().to_string();
                    let source_label = video.source_label.clone();
                    let kind = video.kind.clone();
                    let target_monitor = self.selected_monitor.clone();

                    self.insert_local_custom_wallpaper(
                        final_name.clone(),
                        path_str.clone(),
                        kind.clone(),
                        source_label.clone(),
                        true,
                        target_monitor.as_deref(),
                    );
                    self.refresh_gallery();
                    self.steam_notice = None;
                    self.error_banner = None;

                    self.mutation_seq = self.mutation_seq.wrapping_add(1);
                    let _ = self.ipc_tx.send(UiIpcCmd::ImportVideo {
                        seq: self.mutation_seq,
                        name: final_name,
                        path: path_str,
                        from_youtube: true,
                        source_label: Some(source_label),
                        kind: Some(kind),
                        apply: true,
                        monitor: target_monitor,
                    });
                }
                Err(err) => {
                    self.steam_notice = Some(err);
                }
            }
        }
    }

    fn start_video_url_probe(&mut self, ctx: &egui::Context) {
        if self.is_url_busy() {
            return;
        }
        let url = self.video_url_input.trim().to_string();
        if url.is_empty() {
            self.url_error = Some("Please paste a video link first.".to_string());
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let bg_ctx = ctx.clone();

        let initial_status = if is_steam_workshop_url(&url) {
            "Fetching Steam Workshop details...".to_string()
        } else {
            "Checking available qualities...".to_string()
        };

        self.url_error = None;
        self.url_flow = VideoUrlFlowState::Probing {
            cancel,
            rx,
            status: initial_status,
            progress: None,
        };

        let _ = std::thread::Builder::new()
            .name("ourwallpaper-video-probe".to_string())
            .spawn(move || {
                let tx_u = tx.clone();
                let ctx_u = bg_ctx.clone();
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    probe_video_qualities(&url, cancel_bg, move |u| {
                        let _ = tx_u.send(u);
                        ctx_u.request_repaint();
                    })
                }));
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        let _ = tx.send(ProbeUpdate::Failed(err.to_string()));
                        bg_ctx.request_repaint();
                    }
                    Err(_) => {
                        let _ = tx.send(ProbeUpdate::Failed(
                            "Unexpected error while checking video qualities.".to_string(),
                        ));
                        bg_ctx.request_repaint();
                    }
                }
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn start_video_url_download(
        &mut self,
        ctx: &egui::Context,
        info: VideoProbeInfo,
        custom_name: String,
        selected_tier: QualityTier,
        selected_fps: u32,
        use_clip: bool,
        clip_start_input: String,
        clip_end_input: String,
        clip_range: Option<ClipRange>,
    ) {
        if self.is_url_busy() {
            return;
        }

        let url = info.url.clone();
        let steam_workshop = info.steam_workshop.clone();
        let direct_stream = info.direct_stream_for(selected_tier).cloned();
        let resolved_yt_stream = info
            .resolved_yt_stream_for(selected_tier, selected_fps)
            .cloned();
        let out_dir = self.local_config.resolved_wallpapers_dir();
        let max_size_mb = self.local_config.max_download_size_mb;
        let speed_limit_kbps = self.local_config.download_speed_limit_kbps;
        let clean_name = sanitize_video_title(&custom_name);
        let name_clone = clean_name.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let bg_ctx = ctx.clone();

        let initial_status = if steam_workshop.is_some() {
            "Downloading Workshop wallpaper...".to_string()
        } else if direct_stream.is_some() {
            format!("Downloading {} video stream...", selected_tier.label())
        } else if let Some(clip) = clip_range {
            format!(
                "Downloading clip {}–{} ({} · {} FPS)...",
                format_timestamp_input(clip.start_secs),
                format_timestamp_input(clip.end_secs),
                selected_tier.label(),
                selected_fps
            )
        } else {
            "Connecting across 8 parallel streams...".to_string()
        };

        self.url_error = None;
        self.url_flow = VideoUrlFlowState::Downloading {
            info,
            custom_name: clean_name,
            selected_tier,
            selected_fps,
            use_clip,
            clip_start_input,
            clip_end_input,
            target_monitor: self.selected_monitor.clone(),
            cancel,
            rx,
            status: initial_status,
            progress: 0.0,
        };

        let _ = std::thread::Builder::new()
            .name("ourwallpaper-video-dl".to_string())
            .spawn(move || {
                let tx_u = tx.clone();
                let ctx_u = bg_ctx.clone();
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    if let Some(ws_details) = steam_workshop {
                        if let Some(mb) = max_size_mb.filter(|&m| m > 0)
                            && ws_details.file_size > mb.saturating_mul(1024 * 1024)
                        {
                            let actual_mb = ws_details.file_size as f64 / (1024.0 * 1024.0);
                            anyhow::bail!(
                                "This Steam Workshop item ({actual_mb:.1} MB) exceeds your Max Download Size limit ({mb} MB). Increase or remove the limit in Settings."
                            );
                        }
                        download_steam_workshop_wallpaper(
                            &ws_details,
                            &out_dir,
                            Some(&name_clone),
                            max_size_mb,
                            cancel_bg,
                            move |u| {
                                let _ = tx_u.send(u);
                                ctx_u.request_repaint();
                            },
                        )
                    } else if let Some(stream) = direct_stream {
                        download_direct_web_stream(
                            &stream,
                            &out_dir,
                            Some(&name_clone),
                            selected_tier,
                            max_size_mb,
                            speed_limit_kbps,
                            cancel_bg,
                            move |u| {
                                let _ = tx_u.send(u);
                                ctx_u.request_repaint();
                            },
                        )
                    } else {
                        download_youtube_wallpaper_with_options(
                            &url,
                            &out_dir,
                            Some(&name_clone),
                            selected_tier,
                            selected_fps,
                            max_size_mb,
                            speed_limit_kbps,
                            clip_range,
                            resolved_yt_stream.as_ref(),
                            cancel_bg,
                            move |u| {
                                let _ = tx_u.send(u);
                                ctx_u.request_repaint();
                            },
                        )
                    }
                }));
                match res {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        let _ = tx.send(DownloadUpdate::Failed(err.to_string()));
                        bg_ctx.request_repaint();
                    }
                    Err(_) => {
                        let _ = tx.send(DownloadUpdate::Failed(
                            "Unexpected error while downloading video.".to_string(),
                        ));
                        bg_ctx.request_repaint();
                    }
                }
            });
    }

    fn push_config_async(&mut self) {
        self.crop_preview.pending = None;
        self.crop_preview.queued = None;
        self.pending_config_push = false;
        self.last_config_push = Instant::now();
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        self.error_banner = None;
        let pause_rules = crate::ipc::PauseRulesMask {
            pause_mode: std::mem::take(&mut self.dirty_pause_mode),
            keep_other_displays: std::mem::take(&mut self.dirty_keep_other_displays),
        };
        let _ = self.ipc_tx.send(UiIpcCmd::UpdateConfig {
            seq: self.mutation_seq,
            config: Box::new(self.local_config.clone()),
            pause_rules,
        });
    }

    fn schedule_live_config_push(&mut self, immediate: bool) {
        if immediate || self.last_config_push.elapsed() >= Duration::from_millis(60) {
            self.push_config_async();
        } else {
            self.pending_config_push = true;
        }
    }

    fn flush_pending_config_push(&mut self, pointer_down: bool) {
        if let Some(last) = self.crop_preview.pending {
            if !pointer_down && last.elapsed() >= Duration::from_millis(220) {
                self.push_config_async();
            } else {
                self.send_queued_crop();
            }
            return;
        }
        if self.pending_config_push && self.last_config_push.elapsed() >= Duration::from_millis(60)
        {
            self.push_config_async();
        }
    }

    fn wallpaper_display_name(&self, id: &str) -> String {
        if let Some(cw) = self
            .local_config
            .custom_wallpapers
            .iter()
            .find(|w| w.id == id)
        {
            cw.name.clone()
        } else if let Some(sh) = find_builtin(id) {
            sh.name.to_string()
        } else {
            "Starfield Nebula".to_string()
        }
    }

    fn apply_wallpaper_to_target(&mut self, id: &str, target_monitor: Option<String>) {
        if target_monitor.as_ref().is_some_and(|name| {
            !self.known_monitors.iter().any(|m| m.device_name == *name)
        }) {
            self.error_banner = Some("Display disconnected. Select a connected display and try again.".into());
            return;
        }
        self.confirm_delete_id = None;
        self.inspector_confirm_delete_id = None;
        self.discover_confirm_delete_id = None;
        self.error_banner = None;

        if let Some(ref mon) = target_monitor {
            if self.local_config.monitor_layout == MonitorLayout::SpanAll {
                self.local_config.monitor_layout = MonitorLayout::PerMonitor;
                self.push_config_async();
            }
            self.local_config
                .per_monitor_wallpapers
                .insert(mon.clone(), id.to_string());
        } else {
            self.local_config.active_wallpaper = id.to_string();
            self.local_config.per_monitor_wallpapers.clear();
        }

        let wp_name = self.wallpaper_display_name(id);
        let toast_msg = if let Some(ref mon) = target_monitor {
            let disp_lbl = self
                .known_monitors
                .iter()
                .find(|m| &m.device_name == mon)
                .map(|m| format!("Display {}", m.index + 1))
                .unwrap_or_else(|| "selected display".to_string());
            format!("Applied '{wp_name}' to {disp_lbl}")
        } else {
            format!("Applied '{wp_name}'")
        };
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        let _ = self.ipc_tx.send(UiIpcCmd::SetWallpaper {
            seq: self.mutation_seq,
            monitor: target_monitor,
            wallpaper_id: id.to_string(),
            confirmation: toast_msg,
        });
    }

    fn apply_wallpaper_async(&mut self, id: &str) {
        let target = self.selected_monitor.clone();
        self.apply_wallpaper_to_target(id, target);
    }

    fn start_rename_wallpaper(&mut self, id: String, current_name: String) {
        self.confirm_delete_id = None;
        self.inspector_confirm_delete_id = None;
        self.discover_confirm_delete_id = None;
        self.renaming_wallpaper = Some((id, current_name));
        self.rename_focus_requested = true;
    }

    fn commit_rename_wallpaper_async(&mut self, id: String, new_name: String) -> bool {
        let clean_name = match self.local_config.rename_custom_wallpaper(&id, &new_name) {
            Ok(name) => name,
            Err(reason) => {
                self.toasts.push(ToastKind::Error, reason);
                self.rename_focus_requested = true;
                return false;
            }
        };
        self.renaming_wallpaper = None;
        self.rename_focus_requested = false;
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        let _ = self.ipc_tx.send(UiIpcCmd::RenameWallpaper {
            seq: self.mutation_seq,
            id,
            new_name: clean_name,
        });
        true
    }

    fn toggle_favorite_async(&mut self, id: &str) {
        let wp_name = self.wallpaper_display_name(id);
        self.gallery.key = None;
        let now_fav = self.local_config.toggle_favorite(id);
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        let _ = self.ipc_tx.send(UiIpcCmd::ToggleFavorite {
            seq: self.mutation_seq,
            wallpaper_id: id.to_string(),
            name: wp_name,
            now_fav,
        });
    }

    fn start_update_check(&mut self, ctx: &egui::Context, silent: bool) {
        if self.updater_state.is_busy() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx_bg = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("ourwallpaper-update-check".to_string())
            .spawn(move || {
                let res = check_for_updates().map_err(|e| e.to_string());
                let _ = tx.send(res);
                ctx_bg.request_repaint();
            });
        self.updater_state = UpdaterUiState::Checking { rx, silent };
    }

    fn start_background_stage_update(&mut self, ctx: &egui::Context, release: ReleaseInfo) {
        let (tx, rx) = mpsc::channel();
        let ctx_bg = ctx.clone();
        let rel_bg = release.clone();
        let _ = std::thread::Builder::new()
            .name("ourwallpaper-update-stage".to_string())
            .spawn(move || {
                let tx_ev = tx.clone();
                let ctx_ev = ctx_bg.clone();
                let res = download_and_stage_update(&rel_bg, move |ev| {
                    let _ = tx_ev.send(ev);
                    ctx_ev.request_repaint();
                });
                if let Err(err) = res {
                    let _ = tx.send(UpdateInstallEvent::Failed(err.to_string()));
                    ctx_bg.request_repaint();
                }
            });
        self.updater_state = UpdaterUiState::Staging {
            release,
            fraction: 0.0,
            status: "Downloading update in background...".to_string(),
            rx,
        };
    }

    fn start_apply_staged_and_relaunch(&mut self, ctx: &egui::Context, staged: StagedUpdate) {
        let (tx, rx) = mpsc::channel();
        let ctx_bg = ctx.clone();
        let staged_bg = staged.clone();
        self.updater_relaunching = true;
        let _ = std::thread::Builder::new()
            .name("ourwallpaper-update-apply".to_string())
            .spawn(move || {
                let res = apply_staged_update(&staged_bg, true, true).map_err(|e| e.to_string());
                let _ = tx.send(res);
                ctx_bg.request_repaint();
            });
        self.updater_state = UpdaterUiState::ApplyingStaged { staged, rx };
    }

    fn start_update_install(&mut self, ctx: &egui::Context, release: ReleaseInfo) {
        let (tx, rx) = mpsc::channel();
        let ctx_bg = ctx.clone();
        let rel_bg = release.clone();
        self.updater_relaunching = true;
        let _ = std::thread::Builder::new()
            .name("ourwallpaper-update-install".to_string())
            .spawn(move || {
                let tx_ev = tx.clone();
                let ctx_ev = ctx_bg.clone();
                let res = download_and_install_update(&rel_bg, true, move |ev| {
                    let _ = tx_ev.send(ev);
                    ctx_ev.request_repaint();
                });
                if let Err(err) = res {
                    let _ = tx.send(UpdateInstallEvent::Failed(err.to_string()));
                    ctx_bg.request_repaint();
                }
            });
        self.updater_state = UpdaterUiState::Installing {
            release,
            fraction: 0.0,
            status: "Connecting to GitHub...".to_string(),
            rx,
        };
    }

    fn start_bandwidth_probe(&mut self, ctx: &egui::Context) {
        if let Some(prev) = self.bandwidth_probe_cancel.take() {
            prev.store(true, Ordering::SeqCst);
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let bg_ctx = ctx.clone();
        self.bandwidth_probe_cancel = Some(cancel);
        self.bandwidth_probe_rx = Some(rx);
        self.bandwidth_probe_error = None;

        let _ = std::thread::Builder::new()
            .name("ourwallpaper-bw-probe".to_string())
            .spawn(move || {
                let res = probe_auto_bandwidth_cap(&cancel_bg).map_err(|e| e.to_string());
                let _ = tx.send(res);
                bg_ctx.request_repaint();
            });
    }

    fn poll_bandwidth_probe(&mut self) {
        let Some(ref rx) = self.bandwidth_probe_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(res)) => {
                self.bandwidth_probe_rx = None;
                self.bandwidth_probe_cancel = None;
                self.bandwidth_probe_error = None;
                self.local_config.download_speed_limit_kbps = res.cap_kbps;
                self.local_config.download_speed_auto_80 = true;
                self.local_config.download_speed_measured_mbps =
                    Some(res.measured_mbps.round().max(1.0) as u32);
                log::info!(
                    "Auto 80% calibrated: measured {:.1} MB/s ({:.0} Mbps) -> cap {} KB/s",
                    res.measured_mb_s,
                    res.measured_mbps,
                    res.cap_kbps
                );
                self.push_config_async();
                self.toasts.push(
                    ToastKind::Success,
                    format!(
                        "Auto 80% set to {} (measured {:.0} Mbps)",
                        format_speed_limit_kbps(res.cap_kbps),
                        res.measured_mbps
                    ),
                );
            }
            Ok(Err(err)) => {
                self.bandwidth_probe_rx = None;
                self.bandwidth_probe_cancel = None;
                self.bandwidth_probe_error = Some(err.clone());
                self.toasts.push(ToastKind::Error, err);
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.bandwidth_probe_rx = None;
                self.bandwidth_probe_cancel = None;
            }
        }
    }

    fn poll_updater_events(&mut self, ctx: &egui::Context) {
        let mut next_state: Option<UpdaterUiState> = None;
        let mut auto_stage_release: Option<ReleaseInfo> = None;
        let mut close_for_relaunch = false;
        let mut toast_to_push: Option<(ToastKind, String)> = None;

        match &mut self.updater_state {
            UpdaterUiState::Checking { rx, silent } => {
                if let Ok(res) = rx.try_recv() {
                    let was_silent = *silent;
                    match res {
                        Ok(UpdateCheckResult::UpToDate { message, .. }) => {
                            next_state = Some(UpdaterUiState::Idle {
                                status: message,
                                is_error: false,
                            });
                        }
                        Ok(UpdateCheckResult::UpdateAvailable(rel)) => {
                            if was_silent && self.local_config.auto_update {
                                auto_stage_release = Some(rel);
                            } else {
                                let ver = rel.version.clone();
                                next_state = Some(UpdaterUiState::UpdateAvailable {
                                    release: rel,
                                    error: None,
                                });
                                toast_to_push = Some((
                                    ToastKind::Info,
                                    format!("Update available: v{ver} — open Settings to install"),
                                ));
                            }
                        }
                        Err(err) => {
                            if was_silent {
                                next_state = Some(UpdaterUiState::default_idle());
                            } else {
                                next_state = Some(UpdaterUiState::Idle {
                                    status: err,
                                    is_error: true,
                                });
                            }
                        }
                    }
                }
            }
            UpdaterUiState::Staging {
                release,
                fraction,
                status,
                rx,
            } => {
                while let Ok(ev) = rx.try_recv() {
                    match ev {
                        UpdateInstallEvent::Progress {
                            fraction: f,
                            message,
                        } => {
                            *fraction = f;
                            *status = message;
                        }
                        UpdateInstallEvent::Staged(staged) => {
                            let ver = staged.version.clone();
                            self.updater_banner_dismissed = false;
                            toast_to_push = Some((
                                ToastKind::Success,
                                format!("Update v{ver} downloaded — Restart Now"),
                            ));
                            next_state = Some(UpdaterUiState::Staged {
                                staged,
                                error: None,
                            });
                            break;
                        }
                        UpdateInstallEvent::Failed(err) => {
                            log::warn!("Background update staging failed: {err}");
                            next_state = Some(UpdaterUiState::UpdateAvailable {
                                release: release.clone(),
                                error: None,
                            });
                            break;
                        }
                        UpdateInstallEvent::Installing | UpdateInstallEvent::ReadyToRelaunch(_) => {}
                    }
                }
            }
            UpdaterUiState::ApplyingStaged { staged, rx } => {
                if let Ok(res) = rx.try_recv() {
                    match res {
                        Ok(plan) => {
                            *self
                                .pending_ui_relaunch
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = plan;
                            close_for_relaunch = true;
                        }
                        Err(err) => {
                            self.updater_relaunching = false;
                            toast_to_push = Some((ToastKind::Error, err.clone()));
                            next_state = Some(UpdaterUiState::Staged {
                                staged: staged.clone(),
                                error: Some(err),
                            });
                        }
                    }
                }
            }
            UpdaterUiState::Installing {
                release,
                fraction,
                status,
                rx,
            } => {
                while let Ok(ev) = rx.try_recv() {
                    match ev {
                        UpdateInstallEvent::Progress {
                            fraction: f,
                            message,
                        } => {
                            *fraction = f;
                            *status = message;
                        }
                        UpdateInstallEvent::Installing => {
                            *fraction = 1.0;
                            *status = "Installing & restarting...".to_string();
                        }
                        UpdateInstallEvent::Staged(staged) => {
                            self.updater_relaunching = false;
                            next_state = Some(UpdaterUiState::Staged {
                                staged,
                                error: None,
                            });
                            break;
                        }
                        UpdateInstallEvent::ReadyToRelaunch(plan) => {
                            *fraction = 1.0;
                            *status = "Restarting OurWallpaper...".to_string();
                            *self
                                .pending_ui_relaunch
                                .lock()
                                .unwrap_or_else(|e| e.into_inner()) = plan;
                            close_for_relaunch = true;
                        }
                        UpdateInstallEvent::Failed(err) => {
                            self.updater_relaunching = false;
                            toast_to_push = Some((ToastKind::Error, err.clone()));
                            next_state = Some(UpdaterUiState::UpdateAvailable {
                                release: release.clone(),
                                error: Some(err),
                            });
                            break;
                        }
                    }
                }
            }
            _ => {}
        }

        if let Some(rel) = auto_stage_release {
            self.start_background_stage_update(ctx, rel);
        } else if let Some(st) = next_state {
            self.updater_state = st;
        }
        if let Some((kind, msg)) = toast_to_push {
            self.toasts.push(kind, msg);
        }
        if close_for_relaunch {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn toggle_pause_async(&mut self) {
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        let _ = self.ipc_tx.send(UiIpcCmd::TogglePause {
            seq: self.mutation_seq,
        });
    }

    fn next_wallpaper_async(&mut self) {
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        let _ = self.ipc_tx.send(UiIpcCmd::NextWallpaper {
            seq: self.mutation_seq,
        });
    }

    fn confirm_delete_wallpaper_async(&mut self, ctx: &egui::Context, id: String, path: String) {
        if self.deleting_wallpapers.contains(&id) {
            return;
        }
        // Cancel any active hover preview non-blockingly (<0.1ms) and hand off worker JoinHandles
        // to the dedicated background delete thread so the UI thread NEVER freezes on a heavy `.mp4`.
        let preview_handles = self.hover_preview.take_workers_for_background_join();

        let wp_name = self.wallpaper_display_name(&id);
        let managed = crate::engine::local_files::path_is_inside_dir(
            &self.local_config.resolved_wallpapers_dir(),
            Path::new(&path),
        );
        self.confirm_delete_id = None;
        self.inspector_confirm_delete_id = None;
        self.discover_confirm_delete_id = None;
        if self
            .renaming_wallpaper
            .as_ref()
            .is_some_and(|(rid, _)| rid == &id)
        {
            self.renaming_wallpaper = None;
        }
        self.error_banner = None;
        self.deleting_wallpapers.insert(id.clone());

        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        let seq = self.mutation_seq;
        let out_tx = self.delete_outcome_tx.clone();
        let ctx_clone = ctx.clone();

        let _ = std::thread::Builder::new()
            .name("ourwallpaper-ui-delete".to_string())
            .spawn(move || {
                // Ensure any UI hover-preview reader finishes closing its file handle off-thread
                // before asking the daemon (or offline fallback) to move the file to Recycle Bin.
                for handle in preview_handles {
                    let _ = handle.join();
                }

                let mut outcome = UiDeleteOutcome {
                    seq,
                    id: id.clone(),
                    toast_kind: None,
                    toast_msg: None,
                    error: None,
                    telemetry: None,
                    offline_config: None,
                    folder_stats: None,
                };

                match send_request_with_timeout(
                    IpcRequest::RemoveCustomWallpaper {
                        id: id.clone(),
                        delete_file: managed,
                        use_recycle_bin: true,
                    },
                    Duration::from_secs(25),
                ) {
                    Ok(IpcResponse::Ok) => {
                        outcome.toast_kind = Some(ToastKind::Info);
                        outcome.toast_msg = Some(if managed {
                            format!("Moved '{wp_name}' to Recycle Bin")
                        } else {
                            format!("Removed '{wp_name}' from library. Original kept.")
                        });
                        if let Ok(IpcResponse::Status { telemetry }) = send_request_with_timeout(
                            IpcRequest::GetStatus,
                            Duration::from_secs(5),
                        ) {
                            outcome.folder_stats = Some(telemetry.config.wallpapers_folder_stats());
                            outcome.telemetry = Some(telemetry);
                        }
                    }
                    Ok(IpcResponse::Error { message }) => {
                        outcome.toast_kind = Some(ToastKind::Error);
                        outcome.toast_msg = Some(message.clone());
                        outcome.error = Some(message);
                        if let Ok(IpcResponse::Status { telemetry }) = send_request_with_timeout(
                            IpcRequest::GetStatus,
                            Duration::from_secs(5),
                        ) {
                            outcome.folder_stats = Some(telemetry.config.wallpapers_folder_stats());
                            outcome.telemetry = Some(telemetry);
                        }
                    }
                    Err(err) if engine_still_running() => {
                        let message = format!("Could not confirm deletion with the engine: {err}");
                        outcome.toast_kind = Some(ToastKind::Error);
                        outcome.toast_msg = Some(message.clone());
                        outcome.error = Some(message);
                    }
                    Err(_) => {
                        // Daemon offline: run safe Recycle Bin move & config cleanup completely off-thread.
                        let mut cfg = AppConfig::load();
                        let result = cfg.custom_wallpapers.iter()
                            .find(|w| w.id == id && w.path == path)
                            .ok_or_else(|| std::io::Error::other("Wallpaper changed. Refresh the library."))
                            .and_then(|entry| {
                                if !managed { return Ok(false); }
                                let (target, is_dir) = cfg.removal_target(entry);
                                if !crate::engine::local_files::inside(&cfg.resolved_wallpapers_dir(), &target) {
                                    return Err(std::io::Error::other("Cannot recycle files outside the wallpaper folder"));
                                }
                                crate::config::delete_path_for_user(&target, is_dir, true)
                            });
                        if let Err(err) = result {
                            let msg = format!("Could not remove wallpaper: {err}");
                            outcome.toast_kind = Some(ToastKind::Error);
                            outcome.toast_msg = Some(msg.clone());
                            outcome.error = Some(msg);
                        } else {
                            cfg.custom_wallpapers.retain(|w| w.id != id);
                            cfg.prune_wallpaper_metadata(&id);
                            cfg.per_monitor_wallpapers.retain(|_, v| v != &id);
                            if cfg.active_wallpaper == id {
                                cfg.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
                            }
                            let _ = cfg.sync_wallpapers_folder();
                            if let Err(err) = cfg.save() {
                                let msg = format!("File removed, but saving the library failed: {err}");
                                outcome.toast_kind = Some(ToastKind::Error);
                                outcome.toast_msg = Some(msg.clone());
                                outcome.error = Some(msg);
                            } else {
                                outcome.toast_kind = Some(ToastKind::Info);
                                outcome.toast_msg = Some(if managed {
                            format!("Moved '{wp_name}' to Recycle Bin")
                        } else {
                            format!("Removed '{wp_name}' from library. Original kept.")
                        });
                            }
                        }
                        outcome.folder_stats = Some(cfg.wallpapers_folder_stats());
                        outcome.offline_config = Some(Box::new(cfg));
                    }
                    _ => {}
                }

                let _ = out_tx.send(outcome);
                ctx_clone.request_repaint();
            });
    }

    fn poll_delete_and_dialog_events(&mut self) {
        let mut config_updated = false;
        while let Ok(outcome) = self.delete_outcome_rx.try_recv() {
            self.deleting_wallpapers.remove(&outcome.id);
            if outcome.error.is_none() {
                self.thumbnails.remove(&outcome.id);
                self.posters.forget(&outcome.id);
                config_updated = true;
                self.local_config
                    .custom_wallpapers
                    .retain(|w| w.id != outcome.id);
                self.local_config.prune_wallpaper_metadata(&outcome.id);
                self.local_config
                    .per_monitor_wallpapers
                    .retain(|_, v| v != &outcome.id);
                if self.local_config.active_wallpaper == outcome.id {
                    self.local_config.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
                }
            }
            if let Some(stats) = outcome.folder_stats {
                self.folder_stats = stats;
            }
            if let Some(telemetry) = outcome.telemetry.filter(|_| outcome.seq >= self.mutation_seq) {
                if !telemetry.monitors.is_empty() {
                    self.known_monitors = telemetry.monitors.clone();
                    prune_stale_selected_monitor(&mut self.selected_monitor, &self.known_monitors);
                }
                if outcome.seq >= self.mutation_seq && !self.pending_config_push {
                    self.local_config = telemetry.config.clone();
                    config_updated = true;
                }
                self.telemetry = Some(*telemetry);
            } else if let Some(cfg) = outcome.offline_config
                && outcome.seq >= self.mutation_seq
                && !self.pending_config_push
            {
                self.telemetry = None;
                self.local_config = *cfg;
                config_updated = true;
            }
            if let Some(err) = outcome.error {
                // Single dismissible alert banner on error (avoid duplicate banner + toast)
                self.error_banner = Some(err);
            } else if let (Some(kind), Some(msg)) = (outcome.toast_kind, outcome.toast_msg) {
                self.toasts.push(kind, msg);
            }
        }

        if let Some(rx) = &self.pending_file_pick_rx {
            match rx.try_recv() {
                Ok(Some(path)) => {
                    self.pending_file_pick_rx = None;
                    let kind = infer_wallpaper_kind_from_path(&path, false);
                    let default_name = match kind {
                        CustomWallpaperKind::Web3D => path
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|s| s.to_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("3D Web Scene")
                            .to_string(),
                        _ => path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("Local Wallpaper")
                            .to_string(),
                    };
                    let desc = match kind {
                        CustomWallpaperKind::Image => "Local image".to_string(),
                        CustomWallpaperKind::Scene3D => "Local 3D Model (.glb/.gltf)".to_string(),
                        CustomWallpaperKind::Web3D => "Interactive 3D WebGL Scene".to_string(),
                        CustomWallpaperKind::Parallax3D => "3D Parallax Scene".to_string(),
                        _ => "Local hardware-accelerated video".to_string(),
                    };
                    let path_str = path.to_string_lossy().to_string();
                    let target_monitor = self.selected_monitor.clone();
                    self.insert_local_custom_wallpaper(
                        default_name.clone(),
                        path_str.clone(),
                        kind.clone(),
                        desc.clone(),
                        true,
                        target_monitor.as_deref(),
                    );
                    self.refresh_gallery();
                    self.error_banner = None;
                    self.library_filter = LibraryFilter::All;
                    self.search_query.clear();
                    self.view = ActiveView::Library;

                    self.mutation_seq = self.mutation_seq.wrapping_add(1);
                    let _ = self.ipc_tx.send(UiIpcCmd::ImportVideo {
                        seq: self.mutation_seq,
                        name: default_name,
                        path: path_str,
                        from_youtube: false,
                        source_label: Some(desc),
                        kind: Some(kind),
                        apply: true,
                        monitor: target_monitor,
                    });
                }
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending_file_pick_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        if let Some(rx) = &self.pending_folder_pick_rx {
            match rx.try_recv() {
                Ok(Some(res)) => {
                    self.pending_folder_pick_rx = None;
                    self.local_config = *res.config;
                    self.folder_stats = res.folder_stats;
                    config_updated = true;
                    self.toasts.push(
                        ToastKind::Success,
                        format!(
                            "Storage folder updated ({} {})",
                            self.folder_stats.0,
                            if self.folder_stats.0 == 1 {
                                "wallpaper"
                            } else {
                                "wallpapers"
                            }
                        ),
                    );
                    self.schedule_live_config_push(true);
                }
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending_folder_pick_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        if config_updated {
            set_active_youtube_cookies_browser(&self.local_config.youtube_cookies_browser);
            let valid_ids: HashSet<&str> = BUILTIN_SHADERS
                .iter()
                .map(|s| s.id)
                .chain(
                    self.local_config
                        .custom_wallpapers
                        .iter()
                        .map(|c| c.id.as_str()),
                )
                .collect();
            self.thumbnails.retain(|k, _| valid_ids.contains(k.as_str()));
            self.posters.video_thumb_in_flight.retain(|k, _| valid_ids.contains(k.as_str()));
            self.posters.failed.retain(|k, _| valid_ids.contains(k.as_str()));
            self.posters.touched.retain(|k, _| valid_ids.contains(k.as_str()));
            self.refresh_gallery();
        }
    }

    fn handle_dropped_files(&mut self, paths: Vec<std::path::PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let supported = classify_dropped_wallpaper_paths(&paths);
        if supported.is_empty() {
            self.toasts.push(
                ToastKind::Error,
                "Drop a video, JPG, PNG, WebP, 3D model or HTML scene.",
            );
            return;
        }

        let total = supported.len();
        let target_monitor = self.selected_monitor.clone();
        for (idx, (path, kind)) in supported.into_iter().enumerate() {
            let apply = idx + 1 == total;
            let default_name = match kind {
                CustomWallpaperKind::Web3D | CustomWallpaperKind::Parallax3D => path
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("3D Scene")
                    .to_string(),
                _ => path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Imported Wallpaper")
                    .to_string(),
            };
            let desc = match kind {
                CustomWallpaperKind::Image => "Local image".to_string(),
                CustomWallpaperKind::Scene3D => "Local 3D Model (.glb/.gltf)".to_string(),
                CustomWallpaperKind::Web3D => "Interactive 3D WebGL Scene".to_string(),
                CustomWallpaperKind::Parallax3D => "3D Parallax Scene".to_string(),
                _ => "Local hardware-accelerated video".to_string(),
            };
            self.mutation_seq = self.mutation_seq.wrapping_add(1);
            let _ = self.ipc_tx.send(UiIpcCmd::ImportVideo {
                seq: self.mutation_seq,
                name: default_name,
                path: path.to_string_lossy().to_string(),
                from_youtube: false,
                source_label: Some(desc),
                kind: Some(kind),
                apply,
                monitor: target_monitor.clone(),
            });
        }
        self.error_banner = None;
        self.library_filter = LibraryFilter::All;
        self.search_query.clear();
        self.view = ActiveView::Library;
    }

    // =========================================================================
    // PANE 1: LEFT STUDIO NAVIGATION SIDEBAR (210px, #080B11)
    // =========================================================================
    fn render_left_sidebar(&mut self, ui: &mut egui::Ui) {
        let prev_view = self.view;
        // Keep the bottom-up playback and download controls clear of Collections.
        let downloading = self.is_url_busy() || !self.discover_downloads.is_empty();
        let compact = ui.available_height() < if downloading { 715.0 } else { 600.0 };
        if compact {
            ui.spacing_mut().item_spacing.y = 1.0;
        }

        // 2. Primary Studio Navigation with vector icons
        ui.label(
            RichText::new("WORKSPACE")
                .font(font_semibold(9.8))
                .color(TEXT_MUTED),
        );
        ui.add_space(5.0);

        if sidebar_nav_item(
            ui,
            compact,
            "nav_library",
            "Library",
            NavIconKind::LibraryGrid,
            self.view == ActiveView::Library,
        ) {
            self.view = ActiveView::Library;
        }
        ui.add_space(2.0);
        if sidebar_nav_item(
            ui,
            compact,
            "nav_discover",
            "Discover",
            NavIconKind::DiscoverCompass,
            self.view == ActiveView::Discover,
        ) {
            self.view = ActiveView::Discover;
        }
        ui.add_space(2.0);
        if sidebar_nav_item(
            ui,
            compact,
            "nav_add",
            "Add Wallpaper",
            NavIconKind::AddCloud,
            self.view == ActiveView::AddWallpaper,
        ) {
            self.view = ActiveView::AddWallpaper;
        }
        ui.add_space(2.0);
        if sidebar_nav_item(
            ui,
            compact,
            "nav_clock",
            "Widgets",
            NavIconKind::Clock,
            self.view == ActiveView::Clock,
        ) {
            self.view = ActiveView::Clock;
        }
        ui.add_space(2.0);
        if sidebar_nav_item(
            ui,
            compact,
            "nav_settings",
            "Settings",
            NavIconKind::Sliders,
            self.view == ActiveView::Settings,
        ) {
            self.view = ActiveView::Settings;
        }

        ui.add_space(if compact { 5.0 } else { 14.0 });

        // 3. Quick Library Filters with live counts (+ Favorites & optional Playlist badge)
        let video_count = self
            .local_config
            .custom_wallpapers
            .iter()
            .filter(|w| w.kind.is_video())
            .count();
        let user_3d_count = self
            .local_config
            .custom_wallpapers
            .iter()
            .filter(|w| w.kind.is_3d())
            .count();
        let scenes_3d_count = user_3d_count;
        let shader_count = BUILTIN_SHADERS.len();
        let total_count = self.local_config.custom_wallpapers.len() + shader_count;
        let fav_count = self
            .local_config
            .favorites
            .iter()
            .filter(|id| {
                id.as_str() == DEFAULT_WALLPAPER_ID
                    || self
                        .local_config
                        .custom_wallpapers
                        .iter()
                        .any(|w| w.id == **id)
            })
            .count();

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("COLLECTIONS")
                    .font(font_semibold(9.8))
                    .color(TEXT_MUTED),
            );
            if self.local_config.playlist_interval_mins > 0 && !self.local_config.schedule.enabled {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(16, 185, 129, 24))
                        .corner_radius(CornerRadius::same(6))
                        .stroke(Stroke::new(
                            0.8,
                            Color32::from_rgba_unmultiplied(16, 185, 129, 95),
                        ))
                        .inner_margin(Margin::symmetric(5, 1))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "AUTO {}m",
                                    self.local_config.playlist_interval_mins
                                ))
                                .font(font_tabular(8.4))
                                .color(ACCENT_EMERALD),
                            );
                        })
                        .response
                        .on_hover_text(format!(
                            "Auto-Cycle Playlist active (every {} min)",
                            self.local_config.playlist_interval_mins
                        ));
                });
            }
        });
        ui.add_space(5.0);

        if sidebar_filter_row(
            ui,
            compact,
            "flt_all",
            "All Wallpapers",
            total_count,
            self.view == ActiveView::Library && self.library_filter == LibraryFilter::All,
            ACCENT_CYAN,
        ) {
            self.view = ActiveView::Library;
            self.library_filter = LibraryFilter::All;
        }
        ui.add_space(2.0);
        if sidebar_filter_row(
            ui,
            compact,
            "flt_favorites",
            "Favorites",
            fav_count,
            self.view == ActiveView::Library && self.library_filter == LibraryFilter::Favorites,
            STUDIO_AMBER,
        ) {
            self.view = ActiveView::Library;
            self.library_filter = LibraryFilter::Favorites;
        }
        ui.add_space(2.0);
        if sidebar_filter_row(
            ui,
            compact,
            "flt_videos",
            "My Videos",
            video_count,
            self.view == ActiveView::Library && self.library_filter == LibraryFilter::MyVideos,
            ACCENT_EMERALD,
        ) {
            self.view = ActiveView::Library;
            self.library_filter = LibraryFilter::MyVideos;
        }
        ui.add_space(2.0);
        if sidebar_filter_row(
            ui,
            compact,
            "flt_3d",
            "3D Scenes",
            scenes_3d_count,
            self.view == ActiveView::Library && self.library_filter == LibraryFilter::Scenes3D,
            ACCENT_VIOLET,
        ) {
            self.view = ActiveView::Library;
            self.library_filter = LibraryFilter::Scenes3D;
        }
        ui.add_space(2.0);
        if sidebar_filter_row(
            ui,
            compact,
            "flt_shaders",
            "Built-In Shaders",
            shader_count,
            self.view == ActiveView::Library && self.library_filter == LibraryFilter::Shaders,
            ACCENT_INDIGO,
        ) {
            self.view = ActiveView::Library;
            self.library_filter = LibraryFilter::Shaders;
        }

        // 4. Bottom-anchored Display Mode switcher + Engine Pause/Resume + Ctrl+K Pill + Active Download Card
        let mut cancel_sidebar_discover_id: Option<String> = None;
        let mut cancel_sidebar_url = false;
        let mut trigger_toggle_pause = false;
        let mut trigger_open_palette = false;
        let engine_paused = self
            .telemetry
            .as_ref()
            .is_some_and(|t| t.state == EngineRunState::Paused);
        let pause_reason_str = self
            .telemetry
            .as_ref()
            .map(|t| t.pause_reason.as_str())
            .unwrap_or("");
        let occluded_mon_count = self
            .telemetry
            .as_ref()
            .map(|t| t.paused_monitors.len())
            .unwrap_or(0);
        let pause_sub_line: Option<String> = if engine_paused {
            Some(compact_pause_badge_line(pause_reason_str))
        } else if occluded_mon_count > 0 && self.local_config.monitor_layout == MonitorLayout::SpanAll {
            Some(format!("{} covered · Span active", occluded_mon_count))
        } else if occluded_mon_count > 0 {
            Some(format!(
                "{occluded_mon_count} {} paused · 0% GPU",
                if occluded_mon_count == 1 {
                    "display"
                } else {
                    "displays"
                }
            ))
        } else {
            None
        };
        let pause_tip = if let Some(ref t) = self.telemetry {
            let state_line = if t.state == EngineRunState::Paused {
                if t.pause_reason.is_empty() {
                    "State: Paused (Manual)".to_string()
                } else {
                    format!("State: Paused ({})", t.pause_reason)
                }
            } else if !t.paused_monitors.is_empty() && t.config.monitor_layout == MonitorLayout::SpanAll {
                format!("Span active · {} covered", t.paused_monitors.len())
            } else if !t.paused_monitors.is_empty() {
                format!(
                    "State: Active ({} occluded display paused)",
                    t.paused_monitors.len()
                )
            } else {
                format!("State: Rendering · {:.0} FPS", t.fps)
            };
            format!(
                "{state_line}\nRAM: {:.1} MB · VRAM: {}\nDisplays: {} · Click or press Space to {}",
                t.ram_mb,
                t.vram_mode,
                t.monitors.len().max(1),
                if engine_paused { "resume" } else { "pause" }
            )
        } else {
            "Wallpaper daemon connecting · Click to start/toggle".to_string()
        };

        #[cfg(test)]
        let collections_end = ui.cursor().top() - ui.spacing().item_spacing.y;
        let _footer = ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            let mut layout_changed = false;
            Frame::new()
                .fill(Color32::from_rgb(14, 14, 16))
                .corner_radius(CornerRadius::same(10))
                .stroke(Stroke::new(1.0, BORDER_PANEL))
                .inner_margin(Margin::same(4))
                .show(ui, |ui| {
                    let avail = ui.available_width();
                    let btn_w = ((avail - 4.0) * 0.5).max(74.0);
                    ui.allocate_ui_with_layout(Vec2::new(avail, 26.), Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let per_sel =
                            self.local_config.monitor_layout == MonitorLayout::PerMonitor;
                        if sidebar_mode_segment(ui, "mode_per", "Per-Monitor", btn_w, per_sel)
                            && !per_sel
                        {
                            self.local_config.monitor_layout = MonitorLayout::PerMonitor;
                            layout_changed = true;
                        }
                        let span_sel = self.local_config.monitor_layout == MonitorLayout::SpanAll;
                        if sidebar_mode_segment(ui, "mode_span", "Span All", btn_w, span_sel)
                            && !span_sel
                        {
                            self.local_config.monitor_layout = MonitorLayout::SpanAll;
                            self.selected_monitor = None;
                            layout_changed = true;
                        }
                    });
                });
            if layout_changed {
                self.push_config_async();
            }

            ui.add_space(5.0);
            ui.label(
                RichText::new("DISPLAY MODE")
                    .font(font_semibold(9.2))
                    .color(TEXT_MUTED),
            );

            // Integrated Engine Status & Pause/Resume Pill + `Ctrl+K` Command Palette button.
            // Use `allocate_ui_with_layout` with exact `pill_h` inside `Layout::bottom_up` so a
            // 2-line status pill (`40px`) never grows downward over the `DISPLAY MODE` label below.
            ui.add_space(10.0);
            let pill_h = if pause_sub_line.is_some() { 40.0 } else { 28.0 };
            let total_w = ui.available_width().max(150.0);
            ui.allocate_ui_with_layout(
                Vec2::new(total_w, pill_h),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let cmd_w = 50.0;
                    let status_w = (total_w - cmd_w - 6.0).max(96.0);

                // Left: Engine Active / Paused toggle pill (surfaces live auto-pause reason when paused)
                let (st_rect, st_resp) =
                    ui.allocate_exact_size(Vec2::new(status_w, pill_h), Sense::click());
                let st_hov = ui.ctx().animate_bool_with_time(
                    ui.scope_id().with("sidebar_eng_hov"),
                    st_resp.hovered(),
                    0.12,
                );
                if st_resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                let (dot_col, lbl_txt, icon_kind, lbl_col) = if self.telemetry.is_none() {
                    let offline = self.smoke_started.elapsed() >= Duration::from_secs(4);
                    (
                        if offline { TEXT_MUTED } else { ACCENT_CYAN },
                        if offline { "Engine Offline" } else { "Connecting..." },
                        StudioIcon::Play,
                        TEXT_SECONDARY,
                    )
                } else if engine_paused {
                    (STUDIO_AMBER, "Paused", StudioIcon::Play, STUDIO_AMBER)
                } else {
                    (ACCENT_EMERALD, "Engine Active", StudioIcon::Pause, TEXT_PRIMARY)
                };
                let st_bg = lerp_color(
                    if engine_paused {
                        Color32::from_rgb(24, 20, 14)
                    } else {
                        Color32::from_rgb(14, 14, 16)
                    },
                    Color32::from_rgb(22, 22, 25),
                    st_hov,
                );
                let st_stroke = lerp_color(
                    if engine_paused {
                        STUDIO_AMBER.linear_multiply(0.45)
                    } else {
                        BORDER_PANEL
                    },
                    Color32::from_rgba_unmultiplied(dot_col.r(), dot_col.g(), dot_col.b(), 165),
                    st_hov * 0.42,
                );
                ui.painter().rect_filled(st_rect, CornerRadius::same(8), st_bg);
                ui.painter().rect_stroke(
                    st_rect,
                    CornerRadius::same(8),
                    Stroke::new(1.0, st_stroke),
                    StrokeKind::Inside,
                );
                let row1_y = if pause_sub_line.is_some() {
                    st_rect.top() + 13.0
                } else {
                    st_rect.center().y
                };
                ui.painter().circle_filled(
                    pos2(st_rect.left() + 11.0, row1_y),
                    3.2,
                    dot_col,
                );
                ui.painter().text(
                    pos2(st_rect.left() + 20.0, row1_y),
                    Align2::LEFT_CENTER,
                    lbl_txt,
                    font_semibold(10.6),
                    lbl_col,
                );
                let ic_r = Rect::from_center_size(
                    pos2(st_rect.right() - 12.0, row1_y),
                    Vec2::splat(10.5),
                );
                paint_studio_icon(
                    ui.painter(),
                    ic_r,
                    icon_kind,
                    lerp_color(TEXT_MUTED, dot_col, st_hov.max(0.45)),
                );
                if let Some(ref sub) = pause_sub_line {
                    let sub_rect = Rect::from_min_max(
                        pos2(st_rect.left() + 10.0, st_rect.top() + 22.0),
                        pos2(st_rect.right() - 8.0, st_rect.bottom() - 3.0),
                    );
                    let mut sub_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(sub_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    sub_ui.add(
                        egui::Label::new(
                            RichText::new(sub)
                                .font(FontId::proportional(9.3))
                                .color(if engine_paused {
                                    STUDIO_AMBER.linear_multiply(0.82)
                                } else {
                                    TEXT_MUTED
                                }),
                        )
                        .truncate()
                        .selectable(false),
                    );
                }
                if st_resp.on_hover_text(&pause_tip).clicked() {
                    trigger_toggle_pause = true;
                }

                // Right: Sleek `Ctrl+K` quick-search button
                let (ck_rect, ck_resp) =
                    ui.allocate_exact_size(Vec2::new(cmd_w, pill_h), Sense::click());
                let ck_hov = ui.ctx().animate_bool_with_time(
                    ui.scope_id().with("sidebar_ctrlk_hov"),
                    ck_resp.hovered(),
                    0.12,
                );
                if ck_resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                ui.painter().rect_filled(
                    ck_rect,
                    CornerRadius::same(8),
                    lerp_color(
                        Color32::from_rgb(14, 14, 16),
                        Color32::from_rgba_unmultiplied(56, 189, 248, 30),
                        ck_hov,
                    ),
                );
                ui.painter().rect_stroke(
                    ck_rect,
                    CornerRadius::same(8),
                    Stroke::new(1.0, lerp_color(BORDER_PANEL, BORDER_HOVER, ck_hov)),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    ck_rect.center(),
                    Align2::CENTER_CENTER,
                    "Ctrl+K",
                    font_tabular(9.6),
                    lerp_color(TEXT_SECONDARY, TEXT_PRIMARY, ck_hov),
                );
                if ck_resp
                    .on_hover_text("Open Command Palette (Ctrl+K)")
                    .clicked()
                {
                    trigger_open_palette = true;
                }
            });

            // Persistent Active Download Indicator (visible across Library, Discover, Add, Settings)
            struct SidebarDlSummary {
                title: String,
                frac: f32,
                metric: String,
                count: usize,
                disc_id: Option<String>,
                cancel_tip: &'static str,
            }
            let url_active_count = usize::from(self.is_url_busy());
            let active_dl_summary: Option<SidebarDlSummary> = if !self.discover_downloads.is_empty()
            {
                let count = self.discover_downloads.len() + url_active_count;
                self.discover_downloads
                    .iter()
                    .min_by_key(|(k, _)| *k)
                    .map(|(id, task)| SidebarDlSummary {
                        title: task.item_title.clone(),
                        frac: task.progress.clamp(0.0, 1.0),
                        metric: compact_download_metric(&task.status, task.progress),
                        count,
                        disc_id: Some(id.clone()),
                        cancel_tip: "Cancel download",
                    })
            } else {
                match &self.url_flow {
                    VideoUrlFlowState::Downloading {
                        custom_name,
                        progress,
                        status,
                        ..
                    } => Some(SidebarDlSummary {
                        title: if custom_name.trim().is_empty() {
                            "Video Download".to_string()
                        } else {
                            custom_name.clone()
                        },
                        frac: progress.clamp(0.0, 1.0),
                        metric: compact_download_metric(status, *progress),
                        count: 1,
                        disc_id: None,
                        cancel_tip: "Cancel download",
                    }),
                    VideoUrlFlowState::Probing {
                        status, progress, ..
                    } => Some(SidebarDlSummary {
                        title: "Inspecting Link".to_string(),
                        frac: progress.unwrap_or(0.18).clamp(0.0, 1.0),
                        metric: status.clone(),
                        count: 1,
                        disc_id: None,
                        cancel_tip: "Cancel inspection",
                    }),
                    _ => None,
                }
            };

            if let Some(SidebarDlSummary {
                title: dl_title,
                frac: dl_frac,
                metric: dl_metric,
                count: dl_count,
                disc_id: maybe_disc_id,
                cancel_tip,
            }) = active_dl_summary
            {
                ui.add_space(if compact { 5.0 } else { 10.0 });
                Frame::new()
                    .fill(Color32::from_rgb(15, 15, 17))
                    .corner_radius(CornerRadius::same(10))
                    .stroke(Stroke::new(
                        1.0,
                        Color32::from_rgba_unmultiplied(56, 189, 248, 120),
                    ))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        // Include the title row, progress bar, two gaps and metric line.
                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width(), 56.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.spacing_mut().item_spacing.y = 5.0;
                                ui.horizontal(|ui| {
                                    let (ic_rect, _) =
                                        ui.allocate_exact_size(Vec2::splat(13.0), Sense::hover());
                                    paint_studio_icon(
                                        ui.painter(),
                                        ic_rect,
                                        StudioIcon::Download,
                                        ACCENT_CYAN,
                                    );
                                    let lbl = if dl_count > 1 {
                                        format!("{dl_title} (+{})", dl_count - 1)
                                    } else {
                                        dl_title.clone()
                                    };
                                    let avail_title_w = (ui.available_width() - 24.0).max(52.0);
                                    ui.allocate_ui_with_layout(
                                        Vec2::new(avail_title_w, 18.0),
                                        Layout::left_to_right(Align::Center),
                                        |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(&lbl)
                                                        .font(font_semibold(11.2))
                                                        .color(TEXT_PRIMARY),
                                                )
                                                .truncate()
                                                .selectable(false),
                                            )
                                            .on_hover_text(&dl_title);
                                        },
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if vector_icon_button(
                                            ui,
                                            "sidebar_dl_cancel",
                                            StudioIcon::Close,
                                            18.0,
                                            TEXT_MUTED,
                                            ACCENT_ROSE,
                                            Color32::from_rgba_unmultiplied(244, 63, 94, 42),
                                            cancel_tip,
                                        )
                                        .clicked()
                                        {
                                            if let Some(ref did) = maybe_disc_id {
                                                cancel_sidebar_discover_id = Some(did.clone());
                                            } else {
                                                cancel_sidebar_url = true;
                                            }
                                        }
                                    });
                                });

                            // Crisp 4px glowing progress bar
                            let bar_w = ui.available_width().max(120.0);
                            let (bar_rect, _) =
                                ui.allocate_exact_size(Vec2::new(bar_w, 4.0), Sense::hover());
                            ui.painter().rect_filled(
                                bar_rect,
                                CornerRadius::same(2),
                                Color32::from_rgb(26, 26, 30),
                            );
                            let fill_w = (bar_w * dl_frac).max(4.0);
                            let fill_rect = Rect::from_min_size(bar_rect.min, Vec2::new(fill_w, 4.0));
                            ui.painter().rect_filled(
                                fill_rect,
                                CornerRadius::same(2),
                                ACCENT_CYAN,
                            );

                            ui.add(
                                egui::Label::new(
                                    RichText::new(&dl_metric)
                                        .font(font_tabular(9.8))
                                        .color(ACCENT_CYAN),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        });
                    });
            }
        });

        #[cfg(test)]
        assert!(collections_end <= _footer.response.rect.top() + 1., "sidebar overlap {collections_end} {:?}", _footer.response.rect);

        if trigger_toggle_pause {
            self.toggle_pause_async();
        } else if trigger_open_palette {
            self.open_command_palette();
        }
        if let Some(did) = cancel_sidebar_discover_id
            && let Some(task) = self.discover_downloads.get(&did)
        {
            task.cancel.store(true, Ordering::SeqCst);
        } else if cancel_sidebar_url {
            match &self.url_flow {
                VideoUrlFlowState::Probing { cancel, .. }
                | VideoUrlFlowState::Downloading { cancel, .. } => {
                    cancel.store(true, Ordering::SeqCst);
                }
                _ => {}
            }
        }

        if self.view != prev_view {
            self.confirm_delete_id = None;
            self.discover_confirm_delete_id = None;
            if self.view == ActiveView::Library {
                self.request_async_poll(true);
            } else if self.view == ActiveView::Discover && !self.discover_loaded_once {
                let url = self
                    .discover_category
                    .page_url_with_4k_filter(1, self.discover_quality.resolution.is_4k());
                self.request_discover_page(ui.ctx(), url, false);
            }
        }
    }

    // =========================================================================
    // PANE 2: RIGHT "ACTIVE WALLPAPER INSPECTOR" (300px, #0B0F18)
    // =========================================================================
    fn render_right_inspector(&mut self, ui: &mut egui::Ui) {
        let active_id = self.current_active_wallpaper_id();
        if self
            .inspector_confirm_delete_id
            .as_deref()
            .is_some_and(|cid| cid != active_id.as_str())
        {
            self.inspector_confirm_delete_id = None;
        }

        let active_custom: Option<CustomWallpaper> = self
            .local_config
            .custom_wallpapers
            .iter()
            .find(|w| w.id == active_id)
            .cloned();

        let (active_title, active_sub, active_specs_badge, active_tag, active_tag_col) =
            if let Some(ref cw) = active_custom {
                let col = match cw.kind {
                    CustomWallpaperKind::YouTubeVideo => ACCENT_CYAN,
                    CustomWallpaperKind::Video | CustomWallpaperKind::Image => ACCENT_EMERALD,
                    CustomWallpaperKind::Scene3D | CustomWallpaperKind::Parallax3D => ACCENT_VIOLET,
                    CustomWallpaperKind::Web3D => ACCENT_CYAN,
                };
                let pill_tag = cw
                    .verified_tier_tag()
                    .unwrap_or_else(|| cw.kind.badge_label().to_string());
                let pill_col = match pill_tag.as_str() {
                    "TRUE 4K" | "4K" => ACCENT_CYAN,
                    "2K" => ACCENT_INDIGO,
                    s if s.ends_with('p') => ACCENT_EMERALD,
                    _ => col,
                };
                (
                    cw.name.clone(),
                    cw.description.clone(),
                    cw.verified_specs_with_size(),
                    pill_tag,
                    pill_col,
                )
            } else if let Some(sh) = find_builtin(&active_id) {
                (
                    sh.name.to_string(),
                    sh.subtitle.to_string(),
                    None,
                    "SHADER".to_string(),
                    ACCENT_INDIGO,
                )
            } else {
                (
                    "Starfield Nebula".to_string(),
                    "Deep parallax starfield with volumetric nebula clouds".to_string(),
                    None,
                    "SHADER".to_string(),
                    ACCENT_INDIGO,
                )
            };

        let mut inspector_delete_confirm: Option<(String, String)> = None;
        let mut inspector_reveal_path: Option<String> = None;
        let mut inspector_rename_req: Option<(String, String)> = None;
        let mut inspector_sync_static: Option<(String, String)> = None;

        let target_label = if self.local_config.monitor_layout == MonitorLayout::SpanAll {
            "Span All".to_string()
        } else if let Some(ref dev) = self.selected_monitor {
            self.known_monitors
                .iter()
                .find(|m| &m.device_name == dev)
                .map(|m| format!("Display {}", m.index + 1))
                .unwrap_or_else(|| "All Displays".to_string())
        } else {
            "All Displays".to_string()
        };
        let active_display_note_for_del = target_label.clone();
        let live_displays = if self.test_mode == UiTestMode::Normal { self.live_displays() } else { Vec::new() };
        self.live_previews.sync(ui.ctx(), &live_displays);

        studio_vertical_scroll(ui, "studio_right_inspector", None, 6.0, |ui| {
                // Keep the image unobstructed. Show the media type and resolution above it.
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Active wallpaper").font(font_semibold(15.0)).color(TEXT_PRIMARY));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(&active_tag).font(font_semibold(11.0)).color(active_tag_col));
                    });
                });
                ui.add_space(8.0);
                let preview_w = ui.available_width().max(220.0);
                let preview_h = (preview_w * 9.0 / 16.0).round();
                let (preview_rect, _) =
                    ui.allocate_exact_size(Vec2::new(preview_w, preview_h), Sense::hover());

                let (g1, g2) = placeholder_gradient_colors(&active_id);
                let selected = self.selected_monitor.as_deref()
                    .filter(|_| self.local_config.monitor_layout == MonitorLayout::PerMonitor);
                let thumb = live_preview::active_card_display(&live_displays, selected, &active_id)
                    .and_then(|d| self.live_previews.picture(d, ui.is_rect_visible(preview_rect)))
                    .or_else(|| self.thumbnails.get(&active_id));

                paint_fullbleed_thumbnail(
                    ui.painter(),
                    preview_rect,
                    thumb,
                    g1,
                    g2,
                    "Loading preview...",
                    CornerRadius::same(12),
                );
                ui.painter().rect_stroke(
                    preview_rect,
                    CornerRadius::same(12),
                    Stroke::new(1.0, BORDER_PANEL),
                    StrokeKind::Inside,
                );

                ui.add_space(8.0);
                let active_is_fav = self.local_config.is_favorite(&active_id);
                let mut toggle_active_fav = false;
                ui.horizontal(|ui| {
                    let title_w = (ui.available_width() - 28.0).max(120.0);
                    ui.allocate_ui_with_layout(
                        Vec2::new(title_w, 22.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&active_title)
                                        .font(font_semibold(15.0))
                                        .color(TEXT_PRIMARY),
                                )
                                .truncate()
                                .selectable(false),
                            )
                            .on_hover_text(&active_title);
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if vector_icon_button(
                            ui,
                            ("insp_fav_star", &active_id),
                            if active_is_fav {
                                StudioIcon::StarFilled
                            } else {
                                StudioIcon::Star
                            },
                            22.0,
                            if active_is_fav {
                                STUDIO_AMBER
                            } else {
                                TEXT_MUTED
                            },
                            STUDIO_AMBER,
                            Color32::from_rgba_unmultiplied(251, 191, 36, 30),
                            if active_is_fav {
                                "Remove from Favorites"
                            } else {
                                "Add to Favorites"
                            },
                        )
                        .clicked()
                        {
                            toggle_active_fav = true;
                        }
                    });
                });
                if toggle_active_fav {
                    self.toggle_favorite_async(&active_id);
                }

                let detail = active_specs_badge.as_deref().unwrap_or(&active_sub);
                if !detail.is_empty() {
                    ui.add(
                        egui::Label::new(RichText::new(detail)
                            .font(FontId::proportional(11.5))
                            .color(TEXT_MUTED))
                            .wrap()
                            .selectable(false),
                    ).on_hover_text(detail);
                }

                // Compact Wallpaper Quick-Action Row (demotes destructive Delete out of hero slot;
                // Folder, Rename, Boot Frame + subtle hover-rose Trash icon with size & fallback confirmation)
                if let Some(ref cw) = active_custom {
                    ui.add_space(7.0);
                    let is_deleting = self.deleting_wallpapers.contains(&cw.id);
                    let is_confirming = !is_deleting
                        && self.inspector_confirm_delete_id.as_deref() == Some(cw.id.as_str());
                    if is_deleting {
                        Frame::new()
                            .fill(Color32::from_rgb(20, 16, 26))
                            .corner_radius(CornerRadius::same(8))
                            .stroke(Stroke::new(1.0, ACCENT_ROSE.linear_multiply(0.55)))
                            .inner_margin(Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width().max(180.0));
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        RichText::new("Removing wallpaper...")
                                            .font(font_semibold(11.5))
                                            .color(TEXT_SECONDARY),
                                    );
                                });
                            });
                    } else if is_confirming {
                        let managed = crate::engine::local_files::path_is_inside_dir(
                            &self.local_config.resolved_wallpapers_dir(),
                            Path::new(&cw.path),
                        );
                        let del_ctx = format_delete_confirm_context(
                            cw,
                            Some(active_display_note_for_del.as_str()),
                        );
                        Frame::new()
                            .fill(Color32::from_rgb(24, 14, 22))
                            .corner_radius(CornerRadius::same(8))
                            .stroke(Stroke::new(1.0, ACCENT_ROSE.linear_multiply(0.85)))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width().max(200.0));
                                ui.label(
                                    RichText::new(removal_prompt(managed).0)
                                        .font(font_semibold(11.6))
                                        .color(TEXT_PRIMARY),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(del_ctx)
                                            .font(FontId::proportional(10.3))
                                            .color(TEXT_MUTED),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(6.0);
                                let half_w = ((ui.available_width() - 6.0) * 0.5).floor().max(84.0);
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let confirm_btn = egui::Button::new(
                                        RichText::new(removal_prompt(managed).1)
                                            .font(font_semibold(11.2))
                                            .color(Color32::WHITE),
                                    )
                                    .fill(ACCENT_ROSE)
                                    .stroke(Stroke::NONE)
                                    .corner_radius(CornerRadius::same(7))
                                    .min_size(Vec2::new(half_w, 28.0));
                                    if ui.add(confirm_btn).clicked() {
                                        inspector_delete_confirm =
                                            Some((cw.id.clone(), cw.path.clone()));
                                    }
                                    let cancel_btn = egui::Button::new(
                                        RichText::new("Cancel").size(11.2).color(TEXT_PRIMARY),
                                    )
                                    .fill(Color32::from_rgb(32, 32, 37))
                                    .corner_radius(CornerRadius::same(7))
                                    .min_size(Vec2::new(half_w, 28.0));
                                    if ui.add(cancel_btn).clicked() {
                                        self.inspector_confirm_delete_id = None;
                                    }
                                });
                            });
                    } else {
                        Frame::new()
                            .fill(BG_CARD)
                            .corner_radius(CornerRadius::same(8))
                            .stroke(Stroke::new(1.0, BORDER_PANEL))
                            .inner_margin(Margin::symmetric(6, 4))
                            .show(ui, |ui| {
                                ui.set_min_width((ui.available_width() - 2.0).max(180.0));
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    if vector_icon_button(
                                        ui,
                                        ("insp_act_folder", &cw.id),
                                        StudioIcon::Folder,
                                        24.0,
                                        TEXT_SECONDARY,
                                        ACCENT_CYAN,
                                        Color32::from_rgba_unmultiplied(56, 189, 248, 24),
                                        "Show in File Explorer",
                                    )
                                    .clicked()
                                    {
                                        inspector_reveal_path = Some(cw.path.clone());
                                    }
                                    if vector_icon_button(
                                        ui,
                                        ("insp_act_rename", &cw.id),
                                        StudioIcon::Edit,
                                        24.0,
                                        TEXT_SECONDARY,
                                        ACCENT_CYAN,
                                        Color32::from_rgba_unmultiplied(56, 189, 248, 24),
                                        "Rename wallpaper",
                                    )
                                    .clicked()
                                    {
                                        inspector_rename_req =
                                            Some((cw.id.clone(), cw.name.clone()));
                                    }
                                    if vector_icon_button(
                                        ui,
                                        ("insp_act_boot", &cw.id),
                                        StudioIcon::Monitor,
                                        24.0,
                                        TEXT_SECONDARY,
                                        ACCENT_INDIGO,
                                        Color32::from_rgba_unmultiplied(129, 140, 248, 26),
                                        "Sync as Static Windows Boot Frame",
                                    )
                                    .clicked()
                                    {
                                        inspector_sync_static =
                                            Some((cw.id.clone(), cw.name.clone()));
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if vector_icon_button(
                                            ui,
                                            ("insp_act_del", &cw.id),
                                            StudioIcon::Trash,
                                            24.0,
                                            TEXT_MUTED,
                                            ACCENT_ROSE,
                                            Color32::from_rgba_unmultiplied(244, 63, 94, 30),
                                            "Remove from library. Managed files go to the Recycle Bin.",
                                        )
                                        .clicked()
                                        {
                                            self.inspector_confirm_delete_id = Some(cw.id.clone());
                                        }
                                    });
                                });
                            });
                    }
                }

                ui.add_space(9.0);
                inspector_divider(ui);
                ui.add_space(9.0);

                if self.view == ActiveView::Clock {
                    self.clock_inspector(ui);
                    return;
                }

                // Show the target once. The display map keeps per-screen details on hover.
                let is_span = self.local_config.monitor_layout == MonitorLayout::SpanAll;
                let map_title = if is_span {
                    "Span all displays".to_string()
                } else if self.selected_monitor.is_some() {
                    target_label.clone()
                } else {
                    "Target display".to_string()
                };
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(map_title)
                            .font(font_semibold(13.0))
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let all_active = self.local_config.monitor_layout
                            == MonitorLayout::PerMonitor
                            && self.selected_monitor.is_none();
                        let label = if all_active {
                            format!("All displays ({})", self.known_monitors.len().max(1))
                        } else {
                            "All displays".into()
                        };
                        if compact_segment_pill(ui, "insp_all_disp", &label, all_active)
                            .on_hover_text("Apply the next wallpaper to every display separately")
                            .clicked()
                        {
                            let mut changed = false;
                            if self.local_config.monitor_layout != MonitorLayout::PerMonitor {
                                self.local_config.monitor_layout = MonitorLayout::PerMonitor;
                                changed = true;
                            }
                            self.selected_monitor = None;
                            if changed {
                                self.push_config_async();
                            }
                        }
                    });
                });

                ui.add_space(4.0);

                let monitors = &self.known_monitors;
                let mut layout_dirty = false;
                let mut clicked_monitor_dev: Option<(String, bool)> = None;

                let map_w = ui.available_width().max(220.0);
                let map_h = (map_w * 0.29).clamp(78.0, 98.0).round();
                let (canvas_rect, _) =
                    ui.allocate_exact_size(Vec2::new(map_w, map_h), Sense::hover());

                let global_paused = self
                    .telemetry
                    .as_ref()
                    .is_some_and(|t| t.state == EngineRunState::Paused);
                let occluded_monitors: HashSet<&str> = self
                    .telemetry
                    .as_ref()
                    .map(|t| t.paused_monitors.iter().map(String::as_str).collect())
                    .unwrap_or_default();

                // Recessed obsidian topology canvas
                ui.painter().rect_filled(
                    canvas_rect,
                    CornerRadius::same(10),
                    Color32::from_rgb(14, 14, 16),
                );
                ui.painter().rect_stroke(
                    canvas_rect,
                    CornerRadius::same(10),
                    Stroke::new(1.0, BORDER_PANEL),
                    StrokeKind::Inside,
                );

                let mon_rects = compute_monitor_topology_rects(monitors, canvas_rect);
                for (m, m_rect) in monitors.iter().zip(mon_rects.iter().copied()) {
                    let is_selected = is_span
                        || self.selected_monitor.is_none()
                        || self.selected_monitor.as_deref() == Some(m.device_name.as_str());
                    let is_explicit = !is_span
                        && self.selected_monitor.as_deref() == Some(m.device_name.as_str());

                    let resp = ui.interact(
                        m_rect,
                        ui.scope_id().with("topo_mon").with(&m.device_name),
                        Sense::click(),
                    );
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if resp.clicked() {
                        clicked_monitor_dev = Some((m.device_name.clone(), is_explicit));
                    }

                    let hov_t = ui.ctx().animate_bool_with_time(
                        ui.scope_id().with("topo_hov").with(&m.device_name),
                        resp.hovered(),
                        0.12,
                    );
                    let sel_t = ui.ctx().animate_bool_with_time(
                        ui.scope_id().with("topo_sel").with(&m.device_name),
                        is_selected,
                        0.14,
                    );

                    // Resolve the live wallpaper assigned to THIS physical monitor
                    let live = self.telemetry.as_ref().map(|t| (&t.config, t.displayed_wallpapers.as_slice()));
                    let assigned_id = inspector_wallpaper(&self.local_config, Some(&m.device_name), live).to_owned();
                    let assigned_name = self.wallpaper_display_name(&assigned_id);
                    let assigned_thumb = live_displays.iter().find(|d| d.name == m.device_name)
                        .and_then(|d| self.live_previews.picture(d, ui.is_rect_visible(m_rect)))
                        .or_else(|| self.thumbnails.get(&assigned_id));
                    let (mg1, mg2) = placeholder_gradient_colors(&assigned_id);

                    let bezel_round = CornerRadius::same(6);
                    let screen_rect = m_rect.shrink(2.0);
                    let screen_round = CornerRadius::same(4);

                    // Outer ambient glow for targeted monitor
                    if is_explicit || hov_t > 0.05 {
                        let ga = if is_explicit {
                            58
                        } else {
                            (hov_t * 42.0) as u8
                        };
                        ui.painter().rect_stroke(
                            m_rect.expand(1.2),
                            CornerRadius::same(7),
                            Stroke::new(2.0, Color32::from_rgba_unmultiplied(56, 189, 248, ga)),
                            StrokeKind::Outside,
                        );
                    }

                    // Bezel body
                    ui.painter().rect_filled(
                        m_rect,
                        bezel_round,
                        Color32::from_rgb(11, 11, 13),
                    );

                    // Miniature live wallpaper thumbnail inside bezel
                    let tint = if is_selected {
                        Color32::WHITE
                    } else {
                        Color32::from_rgba_unmultiplied(150, 160, 180, 170)
                    };
                    if let Some(tex) = assigned_thumb {
                        paint_rounded_image(
                            ui.painter(),
                            screen_rect,
                            tex.id(),
                            screen_round,
                            tint,
                        );
                    } else {
                        ui.painter().rect_filled(screen_rect, screen_round, mg1);
                        let rh = Rect::from_min_max(
                            pos2(screen_rect.center().x, screen_rect.top()),
                            screen_rect.max,
                        );
                        ui.painter()
                            .rect_filled(rh, screen_round, mg2.gamma_multiply(0.75));
                    }
                    // Subtle dark scrim over mini-preview so index badge is legible
                    ui.painter().rect_filled(
                        screen_rect,
                        screen_round,
                        Color32::from_rgba_unmultiplied(8, 12, 22, if is_selected { 52 } else { 115 }),
                    );

                    let border_col = if is_explicit {
                        ACCENT_CYAN
                    } else {
                        lerp_color(
                            BORDER_SUBTLE,
                            Color32::from_rgba_unmultiplied(56, 189, 248, 160),
                            sel_t.max(hov_t * 0.7),
                        )
                    };
                    ui.painter().rect_stroke(
                        m_rect,
                        bezel_round,
                        Stroke::new(if is_explicit { 1.7 } else { 1.1 }, border_col),
                        StrokeKind::Inside,
                    );

                    // Top-left display index pill + vector primary star icon (compact on narrow portrait bezels)
                    let show_star = m.is_primary && screen_rect.width() >= 44.0;
                    let pill_w = if show_star { 32.0 } else { 19.0 };
                    let pill_rect = Rect::from_min_size(
                        pos2(screen_rect.left() + 4.0, screen_rect.top() + 4.0),
                        Vec2::new(pill_w, 16.0),
                    );
                    ui.painter().rect_filled(
                        pill_rect,
                        CornerRadius::same(4),
                        Color32::from_rgba_unmultiplied(8, 12, 22, 224),
                    );
                    ui.painter().text(
                        pos2(
                            pill_rect.left() + if show_star { 8.5 } else { pill_w * 0.5 },
                            pill_rect.center().y,
                        ),
                        Align2::CENTER_CENTER,
                        format!("{}", m.index + 1),
                        font_tabular(9.8),
                        if is_selected { ACCENT_CYAN } else { TEXT_MUTED },
                    );
                    if show_star {
                        let star_rect = Rect::from_center_size(
                            pos2(pill_rect.right() - 8.0, pill_rect.center().y),
                            Vec2::splat(9.0),
                        );
                        paint_studio_icon(
                            ui.painter(),
                            star_rect,
                            StudioIcon::StarFilled,
                            ACCENT_CYAN,
                        );
                    }

                    // Bottom resolution caption inside wide-enough bezels
                    if screen_rect.width() >= 68.0 && screen_rect.height() >= 38.0 {
                        ui.painter().text(
                            pos2(screen_rect.center().x, screen_rect.bottom() - 8.5),
                            Align2::CENTER_CENTER,
                            format!("{}×{}", m.width, m.height),
                            font_tabular(8.8),
                            Color32::from_rgba_unmultiplied(238, 242, 251, 222),
                        );
                    }

                    // Crisp amber PAUSED dot on top-right corner of occluded / paused monitors
                    let mon_is_paused =
                        global_paused || occluded_monitors.contains(m.device_name.as_str());
                    if mon_is_paused {
                        let dot_c = pos2(screen_rect.right() - 8.0, screen_rect.top() + 8.0);
                        ui.painter().circle_filled(
                            dot_c,
                            5.2,
                            Color32::from_rgba_unmultiplied(251, 191, 36, 72),
                        );
                        ui.painter().circle_filled(dot_c, 3.0, STUDIO_AMBER);
                    }

                    let tip = format!(
                        "Display {}{} · {}×{}\nActive: {}{}\nClick to target this display",
                        m.index + 1,
                        if m.is_primary { " (Primary)" } else { "" },
                        m.width,
                        m.height,
                        assigned_name,
                        if mon_is_paused && is_span && !global_paused {
                            "\nStatus: Covered (shared wallpaper still running)"
                        } else if mon_is_paused {
                            "\nStatus: Paused (0% GPU)"
                        } else {
                            ""
                        }
                    );
                    resp.on_hover_text(tip);
                }

                if let Some((dev, was_explicit)) = clicked_monitor_dev {
                    if self.local_config.monitor_layout != MonitorLayout::PerMonitor {
                        self.local_config.monitor_layout = MonitorLayout::PerMonitor;
                        layout_dirty = true;
                    }
                    if was_explicit {
                        self.selected_monitor = None;
                    } else {
                        self.selected_monitor = Some(dev);
                    }
                }
                if layout_dirty {
                    self.push_config_async();
                }

                ui.add_space(9.0);
                inspector_divider(ui);
                ui.add_space(9.0);

                // 3. Per-Wallpaper Quick Properties (saved independently per wallpaper ID — ZERO audio controls)
                let mut tuning: WallpaperTuning =
                    self.local_config.effective_tuning_for(&active_id);
                let has_custom_tuning = self.local_config.has_custom_tuning(&active_id);
                let mut live_changed = false;
                let mut commit_immediate = false;
                let mut reset_tuning_clicked = false;

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Wallpaper settings")
                            .font(font_semibold(14.0))
                            .color(TEXT_PRIMARY),
                    );
                    if has_custom_tuning {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if compact_segment_pill(ui, "insp_reset_all_props", "Reset", true)
                                .on_hover_text("Reset brightness, speed & fit for this wallpaper")
                                .clicked()
                            {
                                reset_tuning_clicked = true;
                            }
                        });
                    }
                });
                ui.add_space(5.0);

                // Brightness (30% - 100%)
                let bright_pct = (tuning.brightness * 100.0).round() as u32;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Brightness")
                            .font(font_semibold(12.2))
                            .color(TEXT_SECONDARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{bright_pct:>3}%"))
                                .font(font_tabular(11.6))
                                .color(ACCENT_CYAN),
                        );
                    });
                });
                ui.add_space(1.0);
                let br_resp = studio_slider(
                    ui,
                    ("insp_brightness", &active_id),
                    &mut tuning.brightness,
                    MIN_BRIGHTNESS,
                    MAX_BRIGHTNESS,
                    Some(0.01),
                    None,
                    ACCENT_INDIGO,
                    ACCENT_CYAN,
                );
                if br_resp.changed {
                    tuning.brightness = tuning.brightness.clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS);
                    live_changed = true;
                }
                if br_resp.drag_stopped {
                    commit_immediate = true;
                }

                ui.add_space(5.0);

                if !active_custom.as_ref().is_some_and(|w| w.kind == CustomWallpaperKind::Image) {
                    // Playback Speed (0.25x - 2.00x) with 1.0x center detent tick & quick reset
                    let speed_modified = (tuning.playback_speed - 1.0).abs() > 0.01;
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Playback Speed")
                                .font(font_semibold(12.2))
                                .color(TEXT_SECONDARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if speed_modified
                                && compact_segment_pill(ui, "insp_reset_spd", "1.0×", true)
                                    .on_hover_text("Reset speed to 1.00×")
                                    .clicked()
                            {
                                tuning.playback_speed = 1.0;
                                live_changed = true;
                                commit_immediate = true;
                            }
                            ui.label(
                                RichText::new(format!("{:.2}×", tuning.playback_speed))
                                    .font(font_tabular(11.6))
                                    .color(ACCENT_CYAN),
                            );
                        });
                    });
                    ui.add_space(1.0);
                    let sp_resp = studio_slider(
                        ui,
                        ("insp_speed", &active_id),
                        &mut tuning.playback_speed,
                        MIN_PLAYBACK_SPEED,
                        MAX_PLAYBACK_SPEED,
                        Some(0.05),
                        Some(1.0),
                        ACCENT_INDIGO,
                        ACCENT_CYAN,
                    );
                    if sp_resp.changed {
                        tuning.playback_speed = tuning
                            .playback_speed
                            .clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED);
                        live_changed = true;
                    }
                    if sp_resp.drag_stopped {
                        commit_immediate = true;
                    }

                    ui.add_space(6.0);
                }

                // Fit Mode segmented pills (saved per-wallpaper)
                ui.label(
                    RichText::new("Fit Mode")
                        .font(font_semibold(12.2))
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(4.0);
                let fit_w = ((ui.available_width() - 10.0) / 3.0).floor().max(64.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    for mode in [VideoScaling::Fill, VideoScaling::Fit, VideoScaling::Stretch] {
                        let is_sel = tuning.fit_mode == mode;
                        if fixed_width_pill(
                            ui,
                            ("insp_fit", mode.as_u32()),
                            mode.short_label(),
                            fit_w,
                            is_sel,
                            ACCENT_CYAN,
                        ) && !is_sel
                        {
                            tuning.fit_mode = mode;
                            live_changed = true;
                            commit_immediate = true;
                        }
                    }
                });

                let original_frame = tuning.framing;
                let can_frame = active_custom.as_ref().is_some_and(|w| {
                    w.kind.is_video() || w.kind == CustomWallpaperKind::Image
                });
                let finished = can_frame && crop::controls(ui, &active_id, &mut tuning.framing);
                let crop_changed = original_frame != tuning.framing;
                if finished && (crop_changed || self.crop_preview.pending.is_some()) {
                    commit_immediate = true;
                }

                if reset_tuning_clicked {
                    self.local_config.reset_tuning_for(&active_id);
                    self.toasts.push(
                        ToastKind::Info,
                        format!("Reset properties for '{active_title}'"),
                    );
                    commit_immediate = true;
                } else {
                    // Subtle bordered collapsible card: Visual Adjustments & GPU Mastering
                    let active_is_image = self
                        .local_config
                        .custom_wallpapers
                        .iter()
                        .find(|w| w.id == active_id)
                        .is_some_and(|w| matches!(w.kind, CustomWallpaperKind::Image));
                    let active_is_video = self
                        .local_config
                        .custom_wallpapers
                        .iter()
                        .find(|w| w.id == active_id)
                        .is_some_and(|w| w.kind.is_video());
                    let active_supports_mastering = active_is_video || active_is_image;
                    ui.add_space(8.0);
                    let has_vis = tuning.has_visual_adjustments();
                    let vis_subtitle = if active_is_image {
                        "Mastering · Live FX · Blur"
                    } else if active_is_video {
                        "Deband · CAS · Anime · Blur"
                    } else {
                        "Contrast · Saturation · Blur"
                    };
                    inspector_collapsible_card(
                        ui,
                        ("insp_visual_adj", &active_id),
                        "Visual Adjustments",
                        vis_subtitle,
                        has_vis,
                        |ui| {
                            // Contrast (50% - 150%)
                            let con_pct = (tuning.contrast * 100.0).round() as u32;
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Contrast")
                                        .font(font_semibold(11.6))
                                        .color(TEXT_SECONDARY),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(format!("{con_pct:>3}%"))
                                            .font(font_tabular(11.2))
                                            .color(ACCENT_CYAN),
                                    );
                                });
                            });
                            let con_resp = studio_slider(
                                ui,
                                ("insp_contrast", &active_id),
                                &mut tuning.contrast,
                                MIN_CONTRAST,
                                MAX_CONTRAST,
                                Some(0.05),
                                Some(1.0),
                                ACCENT_INDIGO,
                                ACCENT_CYAN,
                            );
                            if con_resp.changed {
                                tuning.contrast = tuning.contrast.clamp(MIN_CONTRAST, MAX_CONTRAST);
                                live_changed = true;
                            }
                            if con_resp.drag_stopped {
                                commit_immediate = true;
                            }

                            ui.add_space(6.0);
                            // Saturation (0% - 200%)
                            let sat_pct = (tuning.saturation * 100.0).round() as u32;
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Saturation")
                                        .font(font_semibold(11.6))
                                        .color(TEXT_SECONDARY),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(format!("{sat_pct:>3}%"))
                                            .font(font_tabular(11.2))
                                            .color(ACCENT_CYAN),
                                    );
                                });
                            });
                            let sat_resp = studio_slider(
                                ui,
                                ("insp_saturation", &active_id),
                                &mut tuning.saturation,
                                MIN_SATURATION,
                                MAX_SATURATION,
                                Some(0.05),
                                Some(1.0),
                                ACCENT_INDIGO,
                                ACCENT_CYAN,
                            );
                            if sat_resp.changed {
                                tuning.saturation =
                                    tuning.saturation.clamp(MIN_SATURATION, MAX_SATURATION);
                                live_changed = true;
                            }
                            if sat_resp.drag_stopped {
                                commit_immediate = true;
                            }

                            ui.add_space(6.0);
                            // Blur (0.0 - 10.0 px)
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Blur")
                                        .font(font_semibold(11.6))
                                        .color(TEXT_SECONDARY),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.label(
                                        RichText::new(format!("{:.1} px", tuning.blur))
                                            .font(font_tabular(11.2))
                                            .color(ACCENT_CYAN),
                                    );
                                });
                            });
                            let blur_resp = studio_slider(
                                ui,
                                ("insp_blur", &active_id),
                                &mut tuning.blur,
                                MIN_BLUR,
                                MAX_BLUR,
                                Some(0.2),
                                None,
                                ACCENT_INDIGO,
                                ACCENT_CYAN,
                            );
                            if blur_resp.changed {
                                tuning.blur = tuning.blur.clamp(MIN_BLUR, MAX_BLUR);
                                live_changed = true;
                            }
                            if blur_resp.drag_stopped {
                                commit_immediate = true;
                            }

                            if active_supports_mastering {
                                ui.add_space(8.0);
                                inspector_divider(ui);
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("GPU Mastering")
                                        .font(font_semibold(11.2))
                                        .color(TEXT_MUTED),
                                );
                                ui.add_space(4.0);

                                // CAS Sharpening (0% - 100%)
                                let sharp_pct = (tuning.sharpening * 100.0).round() as u32;
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("CAS Sharpening")
                                            .font(font_semibold(11.4))
                                            .color(TEXT_SECONDARY),
                                    )
                                    .on_hover_text(
                                        "Contrast-adaptive sharpening boosts fine detail without haloing (~0% cost when 0%)",
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(format!("{sharp_pct:>3}%"))
                                                .font(font_tabular(11.0))
                                                .color(ACCENT_CYAN),
                                        );
                                    });
                                });
                                let sharp_resp = studio_slider(
                                    ui,
                                    ("insp_cas_sharpen", &active_id),
                                    &mut tuning.sharpening,
                                    MIN_SHARPENING,
                                    MAX_SHARPENING,
                                    Some(0.05),
                                    None,
                                    ACCENT_INDIGO,
                                    ACCENT_CYAN,
                                );
                                if sharp_resp.changed {
                                    tuning.sharpening =
                                        tuning.sharpening.clamp(MIN_SHARPENING, MAX_SHARPENING);
                                    live_changed = true;
                                }
                                if sharp_resp.drag_stopped {
                                    commit_immediate = true;
                                }

                                ui.add_space(6.0);
                                // Debanding toggle
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Debanding")
                                            .font(font_semibold(11.4))
                                            .color(TEXT_SECONDARY),
                                    )
                                    .on_hover_text(
                                        "Multi-tap rotated shader debanding removes 8-bit dark-scene banding in 4K movies & anime",
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if animated_switch(
                                            ui,
                                            ("insp_deband", &active_id),
                                            &mut tuning.debanding,
                                        )
                                        .changed()
                                        {
                                            live_changed = true;
                                            commit_immediate = true;
                                        }
                                    });
                                });

                                ui.add_space(5.0);
                                // Anime Clean-Sharp toggle
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Anime Clean-Sharp")
                                            .font(font_semibold(11.4))
                                            .color(TEXT_SECONDARY),
                                    )
                                    .on_hover_text(
                                        "Edge-clarity preset tuned for animated & illustrated wallpapers (smooths flat cel zones, crisps dark lines)",
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if animated_switch(
                                            ui,
                                            ("insp_anime_sharp", &active_id),
                                            &mut tuning.anime_clean_sharp,
                                        )
                                        .changed()
                                        {
                                            live_changed = true;
                                            commit_immediate = true;
                                        }
                                    });
                                });
                            }

                            // Static 4K/8K Image Live Motion Overlays (`0% GPU` when paused/covered)
                            if active_is_image {
                                ui.add_space(8.0);
                                inspector_divider(ui);
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new("Live Motion FX")
                                        .font(font_semibold(11.2))
                                        .color(TEXT_MUTED),
                                )
                                .on_hover_text(
                                    "Lightweight GPU parallax & atmospheric overlays for static 4K/8K images (0% GPU when paused)",
                                );
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                    for fx in StillMotionFx::ALL {
                                        let sel = tuning.still_motion_fx == fx;
                                        if compact_segment_pill(
                                            ui,
                                            ("insp_still_fx", &active_id, fx.label()),
                                            fx.label(),
                                            sel,
                                        )
                                        .clicked()
                                            && !sel
                                        {
                                            tuning.still_motion_fx = fx;
                                            live_changed = true;
                                            commit_immediate = true;
                                        }
                                    }
                                });
                            }

                            if tuning.has_visual_adjustments() {
                                ui.add_space(6.0);
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if compact_segment_pill(ui, "insp_reset_visuals", "Reset", true)
                                        .on_hover_text(
                                            "Reset visual adjustments, mastering & live FX to defaults",
                                        )
                                        .clicked()
                                    {
                                        tuning.reset_visual_adjustments();
                                        live_changed = true;
                                        commit_immediate = true;
                                    }
                                });
                            }
                        },
                    );

                    // Subtle bordered collapsible card: Video Trim & Real GPU Loop Crossfade (video wallpapers only)
                    if active_is_video {
                        ui.add_space(6.0);
                        let has_loop = tuning.has_trim_or_smooth_loop();
                        inspector_collapsible_card(
                            ui,
                            ("insp_playback_loop", &active_id),
                            "Playback & Loop",
                            "Trim · Loop Crossfade",
                            has_loop,
                            |ui| {
                                // Trim Start (0% - 90%)
                                let ts_pct = (tuning.trim_start_pct * 100.0).round() as u32;
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Trim Start")
                                            .font(font_semibold(11.6))
                                            .color(TEXT_SECONDARY),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(format!("{ts_pct:>3}%"))
                                                .font(font_tabular(11.2))
                                                .color(ACCENT_CYAN),
                                        );
                                    });
                                });
                                let ts_resp = studio_slider(
                                    ui,
                                    ("insp_trim_start", &active_id),
                                    &mut tuning.trim_start_pct,
                                    MIN_TRIM_START,
                                    MAX_TRIM_START,
                                    Some(0.01),
                                    None,
                                    ACCENT_INDIGO,
                                    ACCENT_CYAN,
                                );
                                if ts_resp.changed {
                                    let (s, e) = sanitize_trim_bounds(
                                        tuning.trim_start_pct,
                                        tuning.trim_end_pct,
                                    );
                                    tuning.trim_start_pct = s;
                                    tuning.trim_end_pct = e;
                                    live_changed = true;
                                }
                                if ts_resp.drag_stopped {
                                    commit_immediate = true;
                                }

                                ui.add_space(6.0);
                                // Trim End (10% - 100%)
                                let te_pct = (tuning.trim_end_pct * 100.0).round() as u32;
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new("Trim End")
                                            .font(font_semibold(11.6))
                                            .color(TEXT_SECONDARY),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(format!("{te_pct:>3}%"))
                                                .font(font_tabular(11.2))
                                                .color(ACCENT_CYAN),
                                        );
                                    });
                                });
                                let te_resp = studio_slider(
                                    ui,
                                    ("insp_trim_end", &active_id),
                                    &mut tuning.trim_end_pct,
                                    MIN_TRIM_END,
                                    MAX_TRIM_END,
                                    Some(0.01),
                                    None,
                                    ACCENT_INDIGO,
                                    ACCENT_CYAN,
                                );
                                if te_resp.changed {
                                    let (s, e) = sanitize_trim_bounds(
                                        tuning.trim_start_pct,
                                        tuning.trim_end_pct,
                                    );
                                    tuning.trim_start_pct = s;
                                    tuning.trim_end_pct = e;
                                    live_changed = true;
                                }
                                if te_resp.drag_stopped {
                                    commit_immediate = true;
                                }

                                ui.add_space(8.0);
                                ui.label(
                                    RichText::new("Loop Crossfade")
                                        .font(font_semibold(11.4))
                                        .color(TEXT_SECONDARY),
                                )
                                .on_hover_text(
                                    "Smoothly GPU-blends the loop tail into the loop start with zero jump cut and zero re-encoding",
                                );
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                    for mode in LoopCrossfade::ALL {
                                        let sel = tuning.loop_crossfade == mode;
                                        if compact_segment_pill(
                                            ui,
                                            ("insp_loop_xfade", &active_id, mode.label()),
                                            mode.label(),
                                            sel,
                                        )
                                        .clicked()
                                            && !sel
                                        {
                                            tuning.loop_crossfade = mode;
                                            tuning.smooth_loop = mode != LoopCrossfade::Off;
                                            live_changed = true;
                                            commit_immediate = true;
                                        }
                                    }
                                });

                                if tuning.has_trim_or_smooth_loop() {
                                    ui.add_space(6.0);
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if compact_segment_pill(
                                            ui,
                                            ("insp_reset_loop", &active_id),
                                            "Reset",
                                            true,
                                        )
                                        .on_hover_text("Reset trim range and loop crossfade")
                                        .clicked()
                                        {
                                            tuning.reset_trim_and_loop();
                                            live_changed = true;
                                            commit_immediate = true;
                                        }
                                    });
                                }
                            },
                        );
                    }

                    if live_changed || commit_immediate || crop_changed {
                        self.local_config.set_tuning_for(&active_id, tuning);
                        if crop_changed && !commit_immediate {
                            self.preview_crop(&active_id, tuning.framing);
                        }
                    }
                }

                ui.add_space(10.0);
                inspector_divider(ui);
                ui.add_space(9.0);

                // Global Auto-Pause quick pills (clearly separated from per-wallpaper properties)
                ui.label(
                    RichText::new("Auto-pause")
                        .font(font_semibold(13.0))
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(5.0);
                let pause_w = ((ui.available_width() - 10.0) / 3.0).floor().max(64.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    for (mode, lbl) in [
                        (PauseMode::Fullscreen, "Fullscreen"),
                        (PauseMode::Maximized, "Maximized"),
                        (PauseMode::AlwaysRun, "Always Run"),
                    ] {
                        let is_sel = self.local_config.pause_mode == mode;
                        if fixed_width_pill(
                            ui,
                            ("insp_pause", lbl),
                            lbl,
                            pause_w,
                            is_sel,
                            ACCENT_INDIGO,
                        ) && !is_sel
                        {
                            self.local_config.pause_mode = mode;
                            self.dirty_pause_mode = true;
                            live_changed = true;
                            commit_immediate = true;
                        }
                    }
                });

                if live_changed || commit_immediate {
                    self.schedule_live_config_push(commit_immediate);
                }
                // Generous bottom scroll clearance so Visual Adjustments, Playback & Loop,
                // and Global Auto-Pause never clip against the bottom window edge.
                ui.add_space(22.0);
            });

        if let Some((del_id, del_path)) = inspector_delete_confirm {
            self.confirm_delete_wallpaper_async(ui.ctx(), del_id, del_path);
        } else if let Some(path) = inspector_reveal_path {
            reveal_file_in_explorer(Path::new(&path));
        } else if let Some((rid, rname)) = inspector_rename_req {
            self.start_rename_wallpaper(rid, rname);
        } else if let Some((sid, sname)) = inspector_sync_static {
            self.trigger_static_sync_ipc(Some(sid), sname);
        }
    }

    // =========================================================================
    // PANE 3: CENTER MAIN STAGE (#0D111B) — Library / Add Wallpaper / Settings
    // =========================================================================
    fn render_library_stage(&mut self, ui: &mut egui::Ui) {
        let query = self.search_query.trim().to_lowercase();
        let show_shaders = matches!(
            self.library_filter,
            LibraryFilter::All | LibraryFilter::Shaders | LibraryFilter::Favorites
        );

        self.gallery.filter(&self.local_config, self.library_filter, &query);
        let filtered_custom = &self.gallery.ids;

        let filtered_shaders: Vec<&BuiltinShader> = if show_shaders {
            BUILTIN_SHADERS
                .iter()
                .filter(|sh| {
                    self.library_filter != LibraryFilter::Favorites
                        || self.local_config.is_favorite(sh.id)
                })
                .filter(|sh| matches_library_query(&query, sh.name, sh.subtitle))
                .collect()
        } else {
            Vec::new()
        };

        let total_shown = filtered_custom.len() + filtered_shaders.len();
        let filter_heading = match self.library_filter {
            LibraryFilter::All => "All Wallpapers",
            LibraryFilter::Favorites => "Favorites",
            LibraryFilter::MyVideos => "My Videos",
            LibraryFilter::Scenes3D => "3D Scenes",
            LibraryFilter::Shaders => "Built-In Shaders",
        };

        // Top Search & Filter Header Row (stacks cleanly below heading on narrow 960px windows)
        let narrow_lib = ui.available_width() < 540.0;
        let render_lib_heading = |ui: &mut egui::Ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0;
                ui.label(
                    RichText::new(filter_heading)
                        .font(font_semibold(19.0))
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(format!(
                        "{total_shown} {} · Click to apply · Hover to preview",
                        if total_shown == 1 { "item" } else { "items" }
                    ))
                    .font(FontId::proportional(11.5))
                    .color(TEXT_MUTED),
                );
            });
        };
        let mut focus_lib_search = self.focus_search_requested;
        self.focus_search_requested = false;
        let mut lib_search_changed = false;
        let mut render_lib_search = |ui: &mut egui::Ui, search_query: &mut String, desired_w: f32| {
            let box_inner_w = desired_w + if search_query.is_empty() { 26.0 } else { 52.0 };
            Frame::new()
                .fill(BG_INPUT)
                .corner_radius(CornerRadius::same(10))
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .inner_margin(Margin::symmetric(12, 6))
                .show(ui, |ui| {
                    ui.allocate_ui_with_layout(
                        Vec2::new(box_inner_w, 20.0),
                        Layout::left_to_right(Align::Center),
                        |ui| {
                            let (mag_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                            paint_search_icon(ui.painter(), mag_rect, TEXT_MUTED);
                            ui.add_space(2.0);
                            let resp = ui.add(
                                egui::TextEdit::singleline(search_query)
                                    .id_salt("studio_library_search")
                                    .hint_text("Search wallpapers    Ctrl+F")
                                    .frame(Frame::NONE)
                                    .desired_width(desired_w),
                            );
                            field_focus(ui, &resp);
                            if resp.changed() {
                                lib_search_changed = true;
                            }
                            if focus_lib_search {
                                resp.request_focus();
                                focus_lib_search = false;
                            }
                            if !search_query.is_empty()
                                && vector_icon_button(
                                    ui,
                                    "lib_search_clear",
                                    StudioIcon::Close,
                                    18.0,
                                    TEXT_MUTED,
                                    TEXT_PRIMARY,
                                    Color32::from_rgba_unmultiplied(255, 255, 255, 22),
                                    "Clear search",
                                )
                                .clicked()
                            {
                                search_query.clear();
                                lib_search_changed = true;
                            }
                        },
                    );
                });
        };
        if narrow_lib {
            render_lib_heading(ui);
            ui.add_space(8.0);
            let extra = if self.search_query.is_empty() { 26.0 } else { 52.0 };
            let sw = (ui.available_width() - 32.0 - extra).max(140.0);
            render_lib_search(ui, &mut self.search_query, sw);
        } else {
            ui.horizontal(|ui| {
                render_lib_heading(ui);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let sw = (ui.available_width() * 0.46).clamp(185.0, 250.0);
                    render_lib_search(ui, &mut self.search_query, sw);
                });
            });
        }
        if lib_search_changed {
            self.confirm_delete_id = None;
        }

        ui.add_space(14.0);

        let active_id = self.current_active_wallpaper_id();

        // Responsive full-bleed 16:9 studio gallery: 2 columns at 1180px -> up to 4 crisp columns when maximized
        let spacing = 14.0;
        let avail_w = (ui.available_width() - 4.0).max(400.0);
        let cols: usize = responsive_grid_columns(avail_w);
        let card_w = ((avail_w - spacing * (cols as f32 - 1.0)) / cols as f32).floor();

        let mut clicked_apply: Option<(String, Option<String>)> = None;
        let mut request_confirm_id: Option<String> = None;
        let mut cancel_confirm = false;
        let mut confirmed_delete: Option<(String, String)> = None;
        let mut request_rename: Option<(String, String)> = None;
        let mut reveal_path: Option<String> = None;
        let mut toggle_fav_id: Option<String> = None;
        let mut sync_static_wp: Option<(String, String)> = None;
        let monitors_snapshot = self.known_monitors.clone();
        let time_secs = ui.ctx().input(|i| i.time);

        // Section 1 (AT THE VERY TOP): My Wallpapers (user-downloaded + folder-synced, newest first)
        if !filtered_custom.is_empty() {
            let folder_dir = self.local_config.resolved_wallpapers_dir();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("My Wallpapers")
                        .font(font_semibold(14.0))
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(format!("({})", filtered_custom.len()))
                        .font(font_tabular(11.5))
                        .color(TEXT_MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let open_btn = egui::Button::new(
                        RichText::new("Open Folder")
                            .font(font_semibold(11.0))
                            .color(TEXT_SECONDARY),
                    )
                    .fill(BG_CARD_HOVER)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(88.0, 25.0));
                    let resp = ui.add(open_btn);
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if resp.clicked() {
                        open_folder_in_explorer(&folder_dir);
                    }
                });
            });
            ui.add_space(8.0);

            // The outer scroll area owns scrolling. Reserve skipped rows at exactly
            // the same stride as horizontal() plus the explicit gallery spacing.
            let height = (card_w * (THUMB_HEIGHT as f32 / THUMB_WIDTH as f32)).round();
            let stride = height + spacing + ui.spacing().item_spacing.y;
            let rows = filtered_custom.len().div_ceil(cols);
            let visible = visible_rows(ui.clip_rect(), ui.cursor().min.y, stride, rows);
            let around = visible.start.saturating_sub(1)..(visible.end + 1).min(rows);
            if self.test_mode != UiTestMode::Stress {
                for row in visible.clone().chain(around.clone().filter(|i| !visible.contains(i))) {
                    let start = row * cols;
                    for id in &filtered_custom[start..(start + cols).min(filtered_custom.len())] {
                        if let Some(&i) = self.gallery.indices.get(id) {
                            self.posters.request(&self.local_config.custom_wallpapers[i],
                                                 &self.thumbnails, &self.custom_thumb_job_tx);
                        }
                    }
                }
            }
            ui.add_space(around.start as f32 * stride);
            for row in around.clone() {
                let start = row * cols;
                ui.push_id(("gallery-row", row), |ui| ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for id in &filtered_custom[start..(start + cols).min(filtered_custom.len())] {
                        let Some(&i) = self.gallery.indices.get(id) else { continue };
                        let cw = &self.local_config.custom_wallpapers[i];
                        let is_active = active_id == cw.id;
                        let is_fav = self.local_config.is_favorite(&cw.id);
                        let is_deleting = self.deleting_wallpapers.contains(&cw.id);
                        let is_confirming = !is_deleting
                            && self.confirm_delete_id.as_deref() == Some(cw.id.as_str());
                        let preview_key = format!("lib:{}", cw.id);
                        let (hover_tex, hover_active) =
                            self.hover_preview.preview_for(&preview_key);
                        let thumb = hover_tex.or_else(|| self.thumbnails.get(&cw.id));
                        let (card_action, wants_preview) = draw_studio_video_card(
                            ui,
                            cw,
                            thumb,
                            self.posters.failed.contains_key(&cw.id),
                            card_w,
                            is_active,
                            is_fav,
                            is_confirming,
                            is_confirming
                                && crate::engine::local_files::path_is_inside_dir(
                                    &self.local_config.resolved_wallpapers_dir(),
                                    Path::new(&cw.path),
                                ),
                            is_deleting,
                            hover_active,
                            hover_tex.is_some(),
                            time_secs,
                            &monitors_snapshot,
                        );
                        if wants_preview {
                            self.posters.hovered = Some(cw.id.clone());
                        }
                        if wants_preview && cw.kind.is_video() && !self.posters.failed.contains_key(&cw.id) {
                            self.frame_hovered_preview = Some(HoverPreviewTarget::LocalVideo {
                                key: preview_key,
                                path: cw.path.clone(),
                            });
                        }
                        match card_action {
                            VideoCardAction::Apply => {
                                clicked_apply =
                                    Some((cw.id.clone(), self.selected_monitor.clone()));
                            }
                            VideoCardAction::ApplyToMonitor(mon) => {
                                clicked_apply = Some((cw.id.clone(), mon));
                            }
                            VideoCardAction::ToggleFavorite => {
                                toggle_fav_id = Some(cw.id.clone());
                            }
                            VideoCardAction::Rename => {
                                request_rename = Some((cw.id.clone(), cw.name.clone()));
                            }
                            VideoCardAction::ShowInExplorer => {
                                reveal_path = Some(cw.path.clone());
                            }
                            VideoCardAction::SyncStaticFrame => {
                                sync_static_wp = Some((cw.id.clone(), cw.name.clone()));
                            }
                            VideoCardAction::RequestDelete => {
                                request_confirm_id = Some(cw.id.clone());
                            }
                            VideoCardAction::ConfirmDelete => {
                                confirmed_delete = Some((cw.id.clone(), cw.path.clone()));
                            }
                            VideoCardAction::CancelDelete => {
                                cancel_confirm = true;
                            }
                            VideoCardAction::Retry => {
                                self.posters.failed.remove(&cw.id);
                                self.posters.request(cw, &self.thumbnails, &self.custom_thumb_job_tx);
                            }
                            VideoCardAction::None => {}
                        }
                    }
                }));
                ui.add_space(spacing);
            }
            ui.add_space((rows - around.end) as f32 * stride);
            ui.add_space(6.0);
        } else if self.library_filter == LibraryFilter::Favorites
            && filtered_shaders.is_empty()
            && query.is_empty()
        {
            Frame::new()
                .fill(BG_CARD)
                .corner_radius(CornerRadius::same(12))
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .inner_margin(Margin::same(28))
                .show(ui, |ui| {
                    ui.set_min_width((ui.available_width() - 4.0).max(260.0));
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("No favorite wallpapers yet")
                                .font(font_semibold(15.0))
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Click the star icon on any wallpaper card (or in the Right Inspector) to save it to Favorites and power your Auto-Cycle Playlist.",
                            )
                            .font(FontId::proportional(12.0))
                            .color(TEXT_MUTED),
                        );
                        ui.add_space(14.0);
                        let all_btn = egui::Button::new(
                            RichText::new("Browse All Wallpapers")
                                .font(font_semibold(12.0))
                                .color(Color32::from_rgb(9, 9, 11)),
                        )
                        .fill(STUDIO_AMBER)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(176.0, 34.0));
                        if ui.add(all_btn).clicked() {
                            self.library_filter = LibraryFilter::All;
                        }
                    });
                });
        } else if self.library_filter == LibraryFilter::MyVideos && query.is_empty() {
            Frame::new()
                .fill(BG_CARD)
                .corner_radius(CornerRadius::same(12))
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .inner_margin(Margin::same(28))
                .show(ui, |ui| {
                    ui.set_min_width((ui.available_width() - 4.0).max(260.0));
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("No video wallpapers in your library yet")
                                .font(font_semibold(15.0))
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Browse 4K live wallpapers in Discover, paste a link from YouTube / X / TikTok, or drop .mp4/.webm files into your Wallpapers folder.",
                            )
                            .font(FontId::proportional(12.0))
                            .color(TEXT_MUTED),
                        );
                        ui.add_space(14.0);
                        ui.horizontal_wrapped(|ui| {
                            let discover_btn = egui::Button::new(
                                RichText::new("Browse Discover")
                                    .strong()
                                    .color(Color32::from_rgb(9, 9, 11)),
                            )
                            .fill(ACCENT_CYAN)
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(148.0, 36.0));
                            if ui.add(discover_btn).clicked() {
                                self.view = ActiveView::Discover;
                            }
                            let add_btn = egui::Button::new(
                                RichText::new("Add Video Wallpaper")
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            )
                            .fill(BG_CARD_HOVER)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(168.0, 36.0));
                            if ui.add(add_btn).clicked() {
                                self.view = ActiveView::AddWallpaper;
                            }
                        });
                    });
                });
        } else if self.library_filter == LibraryFilter::Scenes3D && query.is_empty() {
            Frame::new()
                .fill(BG_CARD)
                .corner_radius(CornerRadius::same(12))
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .inner_margin(Margin::same(28))
                .show(ui, |ui| {
                    ui.set_min_width((ui.available_width() - 4.0).max(260.0));
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("No 3D scenes in your library yet")
                                .font(font_semibold(15.0))
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Import local .glb / .gltf 3D models, interactive .html WebGL scenes, or scan your local Steam Workshop folder.",
                            )
                            .font(FontId::proportional(12.0))
                            .color(TEXT_MUTED),
                        );
                        ui.add_space(14.0);
                        let import_3d_btn = egui::Button::new(
                            RichText::new("Import 3D Scene")
                                .strong()
                                .color(Color32::from_rgb(9, 9, 11)),
                        )
                        .fill(ACCENT_VIOLET)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(164.0, 36.0));
                        if ui.add(import_3d_btn).clicked() {
                            self.view = ActiveView::AddWallpaper;
                        }
                    });
                });
        }

        // Section 2: Built-In Fallback Shader (`Starfield Nebula`)
        if !filtered_shaders.is_empty() {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Built-In Fallback")
                        .font(font_semibold(14.0))
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(format!("({})", filtered_shaders.len()))
                        .font(font_tabular(11.5))
                        .color(TEXT_MUTED),
                );
            });
            ui.add_space(8.0);

            let rows = filtered_shaders.len().div_ceil(cols);
            let height = (card_w * (THUMB_HEIGHT as f32 / THUMB_WIDTH as f32)).round();
            let stride = height + spacing + ui.spacing().item_spacing.y;
            let visible = visible_rows(ui.clip_rect(), ui.cursor().min.y, stride, rows);
            ui.add_space(visible.start as f32 * stride);
            for index in visible.clone() {
                let start = index * cols;
                let row = &filtered_shaders[start..(start + cols).min(filtered_shaders.len())];
                ui.push_id(("shader-row", index), |ui| ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for shader in row {
                        let is_active = active_id == shader.id;
                        let is_fav = self.local_config.is_favorite(shader.id);
                        let thumb = self.thumbnails.get(shader.id);
                        match draw_studio_shader_card(
                            ui,
                            shader,
                            thumb,
                            card_w,
                            is_active,
                            is_fav,
                            &monitors_snapshot,
                        ) {
                            ShaderCardAction::Apply => {
                                clicked_apply =
                                    Some((shader.id.to_string(), self.selected_monitor.clone()));
                            }
                            ShaderCardAction::ApplyToMonitor(mon) => {
                                clicked_apply = Some((shader.id.to_string(), mon));
                            }
                            ShaderCardAction::ToggleFavorite => {
                                toggle_fav_id = Some(shader.id.to_string());
                            }
                            ShaderCardAction::SyncStaticFrame => {
                                sync_static_wp =
                                    Some((shader.id.to_string(), shader.name.to_string()));
                            }
                            ShaderCardAction::None => {}
                        }
                    }
                }));
                ui.add_space(spacing);
            }
            ui.add_space((rows - visible.end) as f32 * stride);
        }

        // Empty search state
        if filtered_custom.is_empty() && filtered_shaders.is_empty() && !query.is_empty() {
            ui.add_space(28.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(format!("No wallpapers match \"{}\"", self.search_query.trim()))
                        .font(FontId::proportional(14.0))
                        .color(TEXT_MUTED),
                );
                ui.add_space(10.0);
                if ui.button("Clear Search").clicked() {
                    self.search_query.clear();
                }
            });
        }

        if cancel_confirm {
            self.confirm_delete_id = None;
        }
        if let Some(cid) = request_confirm_id {
            self.confirm_delete_id = Some(cid);
        }
        if let Some(fid) = toggle_fav_id {
            self.toggle_favorite_async(&fid);
        } else if let Some((sid, sname)) = sync_static_wp {
            self.trigger_static_sync_ipc(Some(sid), sname);
        } else if let Some(path) = reveal_path {
            reveal_file_in_explorer(Path::new(&path));
        } else if let Some((rid, rname)) = request_rename {
            self.start_rename_wallpaper(rid, rname);
        } else if let Some((del_id, del_path)) = confirmed_delete {
            self.confirm_delete_wallpaper_async(ui.ctx(), del_id, del_path);
        } else if let Some((id, target_mon)) = clicked_apply {
            self.apply_wallpaper_to_target(&id, target_mon);
        }
    }

    fn render_discover_stage(&mut self, ui: &mut egui::Ui) {
        if !self.discover_loaded_once && !self.discover_loading {
            let url = self
                .discover_category
                .page_url_with_4k_filter(1, self.discover_quality.resolution.is_4k());
            self.request_discover_page(ui.ctx(), url, false);
        }

        let mut trigger_search = false;
        let mut clear_search = false;
        let mut switch_category: Option<DiscoverCategory> = None;
        let mut switch_resolution: Option<DiscoverResolution> = None;
        let mut clear_size_filter = false;
        let mut reset_all_filters = false;
        let mut trigger_retry = false;
        let mut trigger_load_more: Option<String> = None;

        // Compact 2-Row Studio Discover Chrome (more vertical breathing room for 4K artwork)
        let narrow_disc = ui.available_width() < 540.0;
        let subtitle = if !self.discover_active_query.is_empty() {
            format!("\"{}\"", self.discover_active_query)
        } else {
            self.discover_category.label().to_string()
        };

        // Row 1: Title + Live Search Bar
        let mut focus_disc_search = self.focus_search_requested;
        self.focus_search_requested = false;
        if narrow_disc {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Discover")
                        .font(font_semibold(18.5))
                        .color(TEXT_PRIMARY),
                );
                discover_subtitle(ui, &subtitle, narrow_disc, "");
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let extra = if self.discover_search_input.is_empty() {
                    26.0
                } else {
                    52.0
                };
                let sw = (ui.available_width() - 102.0 - extra).max(110.0);
                Frame::new()
                    .fill(BG_INPUT)
                    .corner_radius(CornerRadius::same(10))
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .inner_margin(Margin::symmetric(12, 5))
                    .show(ui, |ui| {
                        ui.allocate_ui_with_layout(
                            Vec2::new(sw + extra, 20.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                let (mag_rect, _) =
                                    ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                                paint_search_icon(ui.painter(), mag_rect, TEXT_MUTED);
                                ui.add_space(2.0);
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut self.discover_search_input)
                                        .id_salt("studio_discover_search")
                                        .hint_text("Search live wallpapers...")
                                        .frame(Frame::NONE)
                                        .desired_width(sw),
                                );
                                field_focus(ui, &resp);
                                if focus_disc_search {
                                    resp.request_focus();
                                    focus_disc_search = false;
                                }
                                if resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    trigger_search = true;
                                }
                                if !self.discover_search_input.is_empty()
                                    && vector_icon_button(
                                        ui,
                                        "disc_search_clear_n",
                                        StudioIcon::Close,
                                        18.0,
                                        TEXT_MUTED,
                                        TEXT_PRIMARY,
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 22),
                                        "Clear search",
                                    )
                                    .clicked()
                                {
                                    clear_search = true;
                                }
                            },
                        );
                    });
                let search_btn = egui::Button::new(
                    RichText::new("Search")
                        .font(font_semibold(11.5))
                        .color(Color32::from_rgb(9, 9, 11)),
                )
                .fill(ACCENT_CYAN)
                .corner_radius(CornerRadius::same(16))
                .min_size(Vec2::new(66.0, 29.0));
                if ui.add(search_btn).clicked() {
                    trigger_search = true;
                }
            });
        } else {
            let row1_w = (ui.available_width() - 2.0).max(200.0);
            ui.allocate_ui_with_layout(
                Vec2::new(row1_w, 30.0),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_max_width(row1_w);
                    ui.label(
                        RichText::new("Discover")
                            .font(font_semibold(18.5))
                            .color(TEXT_PRIMARY),
                    );
                    discover_subtitle(ui, &subtitle, narrow_disc, "");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let search_btn = egui::Button::new(
                        RichText::new("Search")
                            .font(font_semibold(11.5))
                            .color(Color32::from_rgb(9, 9, 11)),
                    )
                    .fill(ACCENT_CYAN)
                    .corner_radius(CornerRadius::same(16))
                    .min_size(Vec2::new(66.0, 29.0));
                    if ui.add(search_btn).clicked() {
                        trigger_search = true;
                    }

                    let extra = if self.discover_search_input.is_empty() {
                        26.0
                    } else {
                        52.0
                    };
                    let discover_search_w = (ui.available_width() * 0.48).clamp(160.0, 240.0);
                    Frame::new()
                        .fill(BG_INPUT)
                        .corner_radius(CornerRadius::same(10))
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .inner_margin(Margin::symmetric(12, 5))
                        .show(ui, |ui| {
                            ui.allocate_ui_with_layout(
                                Vec2::new(discover_search_w + extra, 20.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    let (mag_rect, _) =
                                        ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                                    paint_search_icon(ui.painter(), mag_rect, TEXT_MUTED);
                                    ui.add_space(2.0);
                                    let resp = ui.add(
                                        egui::TextEdit::singleline(&mut self.discover_search_input)
                                            .id_salt("studio_discover_search")
                                            .hint_text("Search live wallpapers...")
                                            .frame(Frame::NONE)
                                            .desired_width(discover_search_w),
                                    );
                                    field_focus(ui, &resp);
                                    if focus_disc_search {
                                        resp.request_focus();
                                        focus_disc_search = false;
                                    }
                                    if resp.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                    {
                                        trigger_search = true;
                                    }
                                    if !self.discover_search_input.is_empty()
                                        && vector_icon_button(
                                            ui,
                                            "disc_search_clear_w",
                                            StudioIcon::Close,
                                            18.0,
                                            TEXT_MUTED,
                                            TEXT_PRIMARY,
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 22),
                                            "Clear search",
                                        )
                                        .clicked()
                                    {
                                        clear_search = true;
                                    }
                                },
                            );
                        });
                    });
                },
            );
        }

        ui.add_space(6.0);

        // Row 2: Tightened Category Pills + Quality Bar + Sort/Size + Inline Active Filter Reset
        let row2_w = (ui.available_width() - 4.0).max(200.0);
        ui.allocate_ui_with_layout(
            Vec2::new(row2_w, 0.0),
            Layout::left_to_right(Align::Center).with_main_wrap(true),
            |ui| {
                ui.set_max_width(row2_w);
                ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
            for cat in DiscoverCategory::ALL {
                let is_sel =
                    self.discover_active_query.is_empty() && self.discover_category == cat;
                if animated_pill(
                    ui,
                    ("discover_cat", cat),
                    cat.label(),
                    is_sel,
                    true,
                    ACCENT_CYAN,
                )
                .clicked()
                {
                    switch_category = Some(cat);
                }
            }

            // Atomic `[ 4K ] [ 1080p ]  |  [ Best Quality ]` quality bar:
            // Only draw the separator if the quality bar fits on the CURRENT row (never leave an orphan `|`).
            let bar_w = discover_quality_bar_width(ui, self.discover_quality.best_quality);
            let rem_row_w = ui.max_rect().right() - ui.cursor().left();
            let not_line_start = ui.cursor().left() > ui.min_rect().left() + 4.0;
            if not_line_start && rem_row_w >= bar_w + 20.0 {
                let (sep_rect, _) = ui.allocate_exact_size(Vec2::new(8.0, 28.0), Sense::hover());
                ui.painter().line_segment(
                    [
                        pos2(sep_rect.center().x, sep_rect.top() + 5.0),
                        pos2(sep_rect.center().x, sep_rect.bottom() - 5.0),
                    ],
                    Stroke::new(1.0, BORDER_SUBTLE),
                );
            }
            let (new_res, toggled_best) = discover_quality_bar(ui, self.discover_quality);
            if let Some(res) = new_res {
                switch_resolution = Some(res);
            }
            if toggled_best {
                self.discover_quality.best_quality = !self.discover_quality.best_quality;
            }

            // Sleek custom Sort pill + unclipped popover matching `Size: Any ▾`
            let sort_active = self.discover_sort_mode != DiscoverSortMode::Default;
            let sort_btn = ui.add(
                egui::Button::new(
                    RichText::new(format!("{} ▾", self.discover_sort_mode.pill_label()))
                        .font(font_semibold(11.2))
                        .color(if sort_active {
                            ACCENT_CYAN
                        } else {
                            TEXT_SECONDARY
                        }),
                )
                .fill(if sort_active {
                    Color32::from_rgba_unmultiplied(56, 189, 248, 22)
                } else {
                    BG_INPUT
                })
                .stroke(Stroke::new(
                    1.0,
                    if sort_active {
                        ACCENT_CYAN.linear_multiply(0.85)
                    } else {
                        BORDER_SUBTLE
                    },
                ))
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(112.0, 28.0)),
            );
            if sort_btn.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            egui::Popup::from_toggle_button_response(&sort_btn)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .width(232.0)
                .show(|ui| {
                    ui.set_min_width(216.0);
                    ui.label(
                        RichText::new("Sort Wallpapers")
                            .font(font_semibold(11.8))
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(6.0);
                    for mode in DiscoverSortMode::ALL {
                        let is_sel = self.discover_sort_mode == mode;
                        let row_w = ui.available_width().max(206.0);
                        let (row_rect, row_resp) =
                            ui.allocate_exact_size(Vec2::new(row_w, 32.0), Sense::click());
                        if row_resp.hovered() {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        }
                        let row_fill = if is_sel {
                            Color32::from_rgba_unmultiplied(56, 189, 248, 26)
                        } else if row_resp.hovered() {
                            BG_CARD_HOVER
                        } else {
                            Color32::TRANSPARENT
                        };
                        if row_fill != Color32::TRANSPARENT {
                            ui.painter()
                                .rect_filled(row_rect, CornerRadius::same(7), row_fill);
                        }
                        if is_sel {
                            ui.painter().rect_stroke(
                                row_rect,
                                CornerRadius::same(7),
                                Stroke::new(1.0, ACCENT_CYAN.linear_multiply(0.75)),
                                StrokeKind::Inside,
                            );
                        }
                        let txt_col = if is_sel { ACCENT_CYAN } else { TEXT_PRIMARY };
                        let galley = ui.painter().layout_no_wrap(
                            mode.menu_label().to_string(),
                            font_semibold(11.8),
                            txt_col,
                        );
                        ui.painter().galley(
                            pos2(
                                row_rect.left() + 10.0,
                                row_rect.center().y - galley.size().y * 0.5,
                            ),
                            galley,
                            txt_col,
                        );
                        if is_sel {
                            let chk_rect = Rect::from_center_size(
                                pos2(row_rect.right() - 14.0, row_rect.center().y),
                                Vec2::splat(13.0),
                            );
                            paint_studio_icon(ui.painter(), chk_rect, StudioIcon::Check, ACCENT_CYAN);
                        }
                        if row_resp.clicked() {
                            self.discover_sort_mode = mode;
                            self.discover_confirm_delete_id = None;
                            ui.close();
                        }
                        ui.add_space(2.0);
                    }
                });

            // Custom `Min – Max MB` Size Range Popover (`Size: Any`, `Size: 10–25 MB`, `Size: ≥ 50 MB`, etc.)
            let range_active = self.discover_size_range.is_active();
            let size_pill_lbl = self.discover_size_range.pill_label();
            let size_btn = ui.add(
                egui::Button::new(
                    RichText::new(format!("{size_pill_lbl} ▾"))
                        .font(font_semibold(11.2))
                        .color(if range_active {
                            ACCENT_CYAN
                        } else {
                            TEXT_SECONDARY
                        }),
                )
                .fill(if range_active {
                    Color32::from_rgba_unmultiplied(56, 189, 248, 22)
                } else {
                    BG_INPUT
                })
                .stroke(Stroke::new(
                    1.0,
                    if range_active {
                        ACCENT_CYAN.linear_multiply(0.85)
                    } else {
                        BORDER_SUBTLE
                    },
                ))
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(88.0, 28.0)),
            );
            if size_btn.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            egui::Popup::from_toggle_button_response(&size_btn)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .width(256.0)
                .show(|ui| {
                    ui.set_min_width(240.0);
                    let can_clear = range_active
                        || !self.discover_size_min_input.is_empty()
                        || !self.discover_size_max_input.is_empty();
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("File Size Range (MB)")
                                .font(font_semibold(12.0))
                                .color(TEXT_PRIMARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if can_clear {
                                let clear_btn = egui::Button::new(
                                    RichText::new("Clear")
                                        .font(font_semibold(11.2))
                                        .color(ACCENT_CYAN),
                                )
                                .fill(Color32::from_rgba_unmultiplied(56, 189, 248, 22))
                                .stroke(Stroke::new(
                                    0.9,
                                    Color32::from_rgba_unmultiplied(56, 189, 248, 120),
                                ))
                                .corner_radius(CornerRadius::same(6));
                                let resp = ui.add(clear_btn);
                                if resp.hovered() {
                                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                }
                                if resp.clicked() {
                                    self.discover_size_min_input.clear();
                                    self.discover_size_max_input.clear();
                                    self.discover_size_range = DiscoverSizeRange::default();
                                    self.discover_confirm_delete_id = None;
                                }
                            } else {
                                ui.label(
                                    RichText::new("Clear")
                                        .font(font_semibold(11.2))
                                        .color(Color32::from_rgb(165, 165, 176)),
                                );
                            }
                        });
                    });
                    ui.add_space(6.0);
                    let retain_decimal = |s: &mut String| {
                        let mut seen_dot = false;
                        s.retain(|c| {
                            if c.is_ascii_digit() {
                                true
                            } else if c == '.' && !seen_dot {
                                seen_dot = true;
                                true
                            } else {
                                false
                            }
                        });
                    };
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("Min (MB)")
                                    .font(FontId::proportional(10.5))
                                    .color(TEXT_MUTED),
                            );
                            let min_resp = ui.add(
                                egui::TextEdit::singleline(&mut self.discover_size_min_input)
                                    .id_salt("discover_min_mb_input")
                                    .hint_text("e.g. 10")
                                    .desired_width(96.0),
                            );
                            if min_resp.changed() {
                                retain_decimal(&mut self.discover_size_min_input);
                                self.discover_size_range = DiscoverSizeRange::from_inputs(
                                    &self.discover_size_min_input,
                                    &self.discover_size_max_input,
                                );
                                self.discover_confirm_delete_id = None;
                            }
                        });
                        ui.vertical(|ui| {
                            ui.add_space(16.0);
                            ui.label(RichText::new("–").color(TEXT_MUTED).size(14.0));
                        });
                        ui.vertical(|ui| {
                            ui.label(
                                RichText::new("Max (MB)")
                                    .font(FontId::proportional(10.5))
                                    .color(TEXT_MUTED),
                            );
                            let max_resp = ui.add(
                                egui::TextEdit::singleline(&mut self.discover_size_max_input)
                                    .id_salt("discover_max_mb_input")
                                    .hint_text("e.g. 50")
                                    .desired_width(96.0),
                            );
                            if max_resp.changed() {
                                retain_decimal(&mut self.discover_size_max_input);
                                self.discover_size_range = DiscoverSizeRange::from_inputs(
                                    &self.discover_size_min_input,
                                    &self.discover_size_max_input,
                                );
                                self.discover_confirm_delete_id = None;
                            }
                        });
                    });
                    if let (Some(lo), Some(hi)) = (
                        self.discover_size_range.min_mb,
                        self.discover_size_range.max_mb,
                    ) && lo > hi
                    {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("Applied as {hi:.0}–{lo:.0} MB"))
                                .font(FontId::proportional(10.2))
                                .color(STUDIO_AMBER),
                        );
                    }
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Quick Presets")
                            .font(FontId::proportional(10.5))
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(4.0);
                    let norm_cur = self.discover_size_range.normalized();
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                        for (lbl, p_min, p_max) in [
                            ("Any", None, None),
                            ("< 10 MB", None, Some(10.0f32)),
                            ("10–25 MB", Some(10.0), Some(25.0)),
                            ("25–50 MB", Some(25.0), Some(50.0)),
                            ("50+ MB", Some(50.0), None),
                        ] {
                            let is_match = norm_cur.min_mb == p_min && norm_cur.max_mb == p_max;
                            if animated_pill(
                                ui,
                                ("size_preset", lbl),
                                lbl,
                                is_match,
                                true,
                                ACCENT_CYAN,
                            )
                            .clicked()
                            {
                                self.discover_size_min_input = p_min
                                    .map(|v| format!("{}", v as u64))
                                    .unwrap_or_default();
                                self.discover_size_max_input = p_max
                                    .map(|v| format!("{}", v as u64))
                                    .unwrap_or_default();
                                self.discover_size_range = DiscoverSizeRange {
                                    min_mb: p_min,
                                    max_mb: p_max,
                                };
                                self.discover_confirm_delete_id = None;
                            }
                        }
                    });
                    if let Some(cap_mb) = self.local_config.max_download_size_mb {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(format!(
                                "Global download cap: ≤ {cap_mb} MB (Settings)"
                            ))
                            .font(FontId::proportional(10.2))
                            .color(TEXT_MUTED),
                        );
                    }
                });

            // Custom Community `Catalogs ▾` Popover (`Add Catalog URL`, strictly HTTPS + SSRF-protected)
            let enabled_custom_cnt = self
                .local_config
                .custom_catalog_urls
                .iter()
                .filter(|c| c.enabled)
                .count();
            let cat_btn_lbl = if enabled_custom_cnt > 0 {
                format!("Catalogs (+{enabled_custom_cnt}) ▾")
            } else {
                "Catalogs ▾".to_string()
            };
            let cat_btn = ui.add(
                egui::Button::new(
                    RichText::new(cat_btn_lbl)
                        .font(font_semibold(11.2))
                        .color(if enabled_custom_cnt > 0 {
                            ACCENT_CYAN
                        } else {
                            TEXT_SECONDARY
                        }),
                )
                .fill(if enabled_custom_cnt > 0 {
                    Color32::from_rgba_unmultiplied(56, 189, 248, 22)
                } else {
                    BG_INPUT
                })
                .stroke(Stroke::new(
                    1.0,
                    if enabled_custom_cnt > 0 {
                        ACCENT_CYAN.linear_multiply(0.85)
                    } else {
                        BORDER_SUBTLE
                    },
                ))
                .corner_radius(CornerRadius::same(8))
                .min_size(Vec2::new(86.0, 28.0)),
            );
            if cat_btn.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let mut catalogs_changed = false;
            egui::Popup::from_toggle_button_response(&cat_btn)
                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                .width(304.0)
                .show(|ui| {
                    ui.set_min_width(288.0);
                    ui.label(
                        RichText::new("Community Catalogs")
                            .font(font_semibold(12.2))
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new(
                            "Add external HTTPS catalog.json feeds (strictly SSRF-protected).",
                        )
                        .font(FontId::proportional(10.6))
                        .color(TEXT_MUTED),
                    );
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("● Built-in Curated (90)")
                                .font(font_semibold(11.2))
                                .color(ACCENT_EMERALD),
                        );
                    });
                    if !self.local_config.custom_catalog_urls.is_empty() {
                        ui.add_space(4.0);
                        let mut remove_idx: Option<usize> = None;
                        for (idx, src) in
                            self.local_config.custom_catalog_urls.iter_mut().enumerate()
                        {
                            ui.horizontal(|ui| {
                                if ui.checkbox(&mut src.enabled, "").changed() {
                                    catalogs_changed = true;
                                }
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&src.name)
                                            .font(font_semibold(11.2))
                                            .color(if src.enabled {
                                                TEXT_PRIMARY
                                            } else {
                                                TEXT_MUTED
                                            }),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&src.url);
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if vector_icon_button(
                                        ui,
                                        ("rm_custom_cat", idx),
                                        StudioIcon::Close,
                                        18.0,
                                        TEXT_MUTED,
                                        ACCENT_ROSE,
                                        Color32::from_rgba_unmultiplied(244, 63, 94, 24),
                                        "Remove catalog",
                                    )
                                    .clicked()
                                    {
                                        remove_idx = Some(idx);
                                    }
                                });
                            });
                        }
                        if let Some(i) = remove_idx {
                            self.local_config.custom_catalog_urls.remove(i);
                            catalogs_changed = true;
                        }
                    }

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Add Catalog URL")
                            .font(font_semibold(11.2))
                            .color(TEXT_SECONDARY),
                    );
                    ui.add_space(4.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.custom_catalog_name_input)
                            .id_salt("disc_custom_cat_name")
                            .hint_text("Feed name (optional)")
                            .desired_width(276.0),
                    );
                    ui.add_space(4.0);
                    let url_resp = ui.add(
                        egui::TextEdit::singleline(&mut self.custom_catalog_url_input)
                            .id_salt("disc_custom_cat_url")
                            .hint_text("https://.../catalog.json")
                            .desired_width(276.0),
                    );
                    ui.add_space(6.0);
                    let can_add = !self.custom_catalog_url_input.trim().is_empty()
                        && self.local_config.custom_catalog_urls.len() < MAX_CUSTOM_CATALOGS;
                    let submit = ui
                        .add_enabled(
                            can_add,
                            egui::Button::new(
                                RichText::new("+ Add Catalog URL")
                                    .font(font_semibold(11.2))
                                    .color(if can_add {
                                        Color32::from_rgb(9, 9, 11)
                                    } else {
                                        TEXT_MUTED
                                    }),
                            )
                            .fill(if can_add { ACCENT_CYAN } else { BG_CARD_HOVER })
                            .corner_radius(CornerRadius::same(7))
                            .min_size(Vec2::new(276.0, 26.0)),
                        )
                        .clicked()
                        || (can_add
                            && url_resp.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                    if submit {
                        match validate_custom_catalog_url(&self.custom_catalog_url_input) {
                            Ok(clean_url) => {
                                if self
                                    .local_config
                                    .custom_catalog_urls
                                    .iter()
                                    .any(|c| c.url.eq_ignore_ascii_case(&clean_url))
                                {
                                    self.toasts
                                        .push(ToastKind::Info, "Catalog URL is already added.");
                                } else {
                                    let name = {
                                        let n = self.custom_catalog_name_input.trim();
                                        if n.is_empty() {
                                            "Community Catalog".to_string()
                                        } else {
                                            n.chars().take(48).collect()
                                        }
                                    };
                                    self.local_config.custom_catalog_urls.push(
                                        CustomCatalogSource {
                                            name: name.clone(),
                                            url: clean_url,
                                            enabled: true,
                                        },
                                    );
                                    self.custom_catalog_name_input.clear();
                                    self.custom_catalog_url_input.clear();
                                    self.toasts
                                        .push(ToastKind::Success, format!("Added catalog '{name}'"));
                                    catalogs_changed = true;
                                }
                            }
                            Err(err) => {
                                self.toasts.push(ToastKind::Error, err.to_string());
                            }
                        }
                    }
                });
            if catalogs_changed {
                self.schedule_live_config_push(true);
                trigger_retry = true;
            }

            // Inline active filter chips + single `Reset Filters` pill (appears only when filters are active)
            let any_filter_active = !self.discover_active_query.is_empty()
                || self.discover_sort_mode != DiscoverSortMode::Default
                || self.discover_size_range.is_active()
                || !self.discover_quality.resolution.is_4k()
                || !self.discover_quality.best_quality;
            if any_filter_active {
                let reset_btn = ui.add(
                    egui::Button::new(
                        RichText::new("Reset Filters")
                            .font(font_semibold(10.8))
                            .color(ACCENT_ROSE),
                    )
                    .fill(Color32::from_rgba_unmultiplied(244, 63, 94, 18))
                    .stroke(Stroke::new(
                        0.9,
                        Color32::from_rgba_unmultiplied(244, 63, 94, 95),
                    ))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(84.0, 28.0)),
                );
                if reset_btn.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if reset_btn
                    .on_hover_text("Reset search, resolution, sort, and size filters")
                    .clicked()
                {
                    reset_all_filters = true;
                }
            }
            },
        );

        ui.add_space(7.0);

        // Error state with Retry
        if let Some(ref err_msg) = self.discover_error {
            Frame::new()
                .fill(Color32::from_rgb(20, 14, 24))
                .corner_radius(CornerRadius::same(10))
                .stroke(Stroke::new(1.0, ACCENT_ROSE.linear_multiply(0.8)))
                .inner_margin(Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    let bw = (ui.available_width() - 4.0).max(240.0);
                    ui.set_width(bw);
                    ui.horizontal(|ui| {
                        let msg_w = (bw - 72.0).max(140.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(msg_w, 0.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(err_msg).color(ACCENT_ROSE).size(12.2),
                                    )
                                    .wrap(),
                                );
                            },
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Retry")
                                            .font(font_semibold(11.5))
                                            .color(Color32::from_rgb(9, 9, 11)),
                                    )
                                    .fill(ACCENT_CYAN)
                                    .corner_radius(CornerRadius::same(7)),
                                )
                                .clicked()
                            {
                                trigger_retry = true;
                            }
                        });
                    });
                });
            ui.add_space(12.0);
        }

        // Responsive 2–4 column studio grid (up to 4 crisp columns when maximized on 1440p/4K)
        let spacing = 14.0;
        let avail_w = (ui.available_width() - 4.0).max(400.0);
        let cols: usize = responsive_grid_columns(avail_w);
        let card_w = ((avail_w - spacing * (cols as f32 - 1.0)) / cols as f32).floor();
        let card_h = (card_w * (THUMB_HEIGHT as f32 / THUMB_WIDTH as f32)).round();

        let active_id = self.current_active_wallpaper_id();
        let monitors_snapshot = self.known_monitors.clone();
        let mut clicked_apply: Option<(String, Option<String>)> = None;
        let mut clicked_download: Option<DiscoverItem> = None;
        let mut clicked_cancel_id: Option<String> = None;
        let mut request_delete_id: Option<String> = None;
        let mut cancel_delete_confirm = false;
        let mut confirmed_delete: Option<(String, String)> = None;
        let mut request_rename: Option<(String, String)> = None;
        let mut reveal_path: Option<String> = None;
        let mut toggle_fav_id: Option<String> = None;
        let mut sync_static_wp: Option<(String, String)> = None;

        let strict_4k = self.discover_quality.resolution.is_4k();
        let size_range = self.discover_size_range;
        let res_filtered =
            filter_items_for_resolution(&self.discover_items, self.discover_quality.resolution);
        let mut filtered_items = filter_items_for_size_range(
            &res_filtered,
            self.discover_quality.resolution,
            size_range,
        );
        sort_discover_items(
            &mut filtered_items,
            self.discover_quality.resolution,
            self.discover_sort_mode,
        );

        if self.discover_loading && self.discover_items.is_empty() {
            // Smooth animated loading skeletons while fetching catalog page asynchronously
            let skeleton_rows = 3usize;
            let time = ui.ctx().input(|i| i.time);
            for _ in 0..skeleton_rows {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for _ in 0..cols {
                        let (rect, _) =
                            ui.allocate_exact_size(Vec2::new(card_w, card_h), Sense::hover());
                        paint_skeleton_placeholder(ui.painter(), rect, CornerRadius::same(12), time);
                    }
                });
                ui.add_space(spacing);
            }
        } else if filtered_items.is_empty() && self.discover_error.is_none() {
            Frame::new()
                .fill(BG_CARD)
                .corner_radius(CornerRadius::same(12))
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .inner_margin(Margin::same(28))
                .show(ui, |ui| {
                    ui.set_min_width((ui.available_width() - 4.0).max(260.0));
                    ui.vertical_centered(|ui| {
                        let empty_title = if !res_filtered.is_empty() && size_range.is_active() {
                            "No wallpapers match your size filter".to_string()
                        } else if !self.discover_items.is_empty() && strict_4k {
                            "No 4K wallpapers found here".to_string()
                        } else {
                            "No wallpapers found for this search".to_string()
                        };
                        ui.label(
                            RichText::new(empty_title)
                                .font(font_semibold(15.0))
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(
                                "Try widening your Size range, switching to 1080p, or picking another category.",
                            )
                            .font(FontId::proportional(12.0))
                            .color(TEXT_MUTED),
                        );
                        ui.add_space(12.0);
                        ui.horizontal_wrapped(|ui| {
                            if size_range.is_active() && ui.button("Clear Size Filter").clicked() {
                                clear_size_filter = true;
                            }
                            if strict_4k && ui.button("Switch to 1080p").clicked() {
                                switch_resolution = Some(DiscoverResolution::Hd1080p);
                            }
                            if !self.discover_active_query.is_empty()
                                && ui.button("Clear Search").clicked()
                            {
                                clear_search = true;
                            }
                        });
                    });
                });
        } else {
            let time = ui.ctx().input(|i| i.time);
            let mut thumbs_to_queue: Vec<(String, String)> = Vec::new();
            let mut thumbs_to_touch: Vec<String> = Vec::new();
            let prefetch_viewport = ui.clip_rect().expand(card_h * 2.5);

            for row in filtered_items.chunks(cols) {
                let row_rect = Rect::from_min_size(
                    ui.cursor().min,
                    Vec2::new(ui.available_width().max(card_w), card_h),
                );
                if prefetch_viewport.intersects(row_rect) {
                    for item in row {
                        if self.discover_thumbs.contains_key(&item.id) {
                            thumbs_to_touch.push(item.id.clone());
                        } else if !self.discover_thumbs_queued.contains(&item.id)
                            && !self.discover_thumbs_failed.contains(&item.id)
                        {
                            thumbs_to_queue.push((item.id.clone(), item.thumb_url.clone()));
                        }
                    }
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for item in row {
                        let installed = self.find_installed_discover_wallpaper(item);
                        let is_active = installed
                            .as_ref()
                            .is_some_and(|cw| cw.id == active_id.as_str());
                        let is_fav = installed
                            .as_ref()
                            .is_some_and(|cw| self.local_config.is_favorite(&cw.id));
                        let is_deleting = installed
                            .as_ref()
                            .is_some_and(|cw| self.deleting_wallpapers.contains(&cw.id));
                        let is_confirming_del = !is_deleting
                            && installed.as_ref().is_some_and(|cw| {
                                self.discover_confirm_delete_id.as_deref() == Some(cw.id.as_str())
                            });
                        let preview_key = format!("disc:{}", item.id);
                        let (hover_tex, hover_active) =
                            self.hover_preview.preview_for(&preview_key);
                        let thumb = hover_tex.or_else(|| self.discover_thumbs.get(&item.id));
                        let dl_state = self
                            .discover_downloads
                            .get(&item.id)
                            .map(|t| (t.progress, t.status.as_str()));

                        let (disc_action, wants_preview) = draw_discover_card(
                            ui,
                            item,
                            thumb,
                            card_w,
                            installed.as_ref(),
                            is_active,
                            is_fav,
                            is_confirming_del,
                            is_confirming_del && installed.as_ref().is_some_and(|cw| {
                                crate::engine::local_files::path_is_inside_dir(
                                    &self.local_config.resolved_wallpapers_dir(),
                                    Path::new(&cw.path),
                                )
                            }),
                            is_deleting,
                            hover_active,
                            hover_tex.is_some(),
                            self.discover_quality,
                            dl_state,
                            time,
                            &monitors_snapshot,
                        );
                        if wants_preview {
                            if let Some(ref cw) = installed
                                && cw.kind.is_video()
                            {
                                self.frame_hovered_preview = Some(HoverPreviewTarget::LocalVideo {
                                    key: preview_key,
                                    path: cw.path.clone(),
                                });
                            } else if let Some(ref purl) = item.preview_url {
                                self.frame_hovered_preview = Some(HoverPreviewTarget::DiscoverClip {
                                    key: preview_key,
                                    id: item.id.clone(),
                                    preview_url: purl.clone(),
                                    page_url: item.page_url.clone(),
                                });
                            }
                        }
                        match disc_action {
                            DiscoverCardAction::DownloadAndApply => {
                                clicked_download = Some(item.clone());
                            }
                            DiscoverCardAction::ApplyInstalled => {
                                if let Some(cw) = installed {
                                    clicked_apply =
                                        Some((cw.id, self.selected_monitor.clone()));
                                }
                            }
                            DiscoverCardAction::ApplyInstalledToMonitor(mon) => {
                                if let Some(cw) = installed {
                                    clicked_apply = Some((cw.id, mon));
                                }
                            }
                            DiscoverCardAction::ToggleFavoriteInstalled => {
                                if let Some(cw) = installed {
                                    toggle_fav_id = Some(cw.id);
                                }
                            }
                            DiscoverCardAction::RenameInstalled => {
                                if let Some(cw) = installed {
                                    request_rename = Some((cw.id, cw.name));
                                }
                            }
                            DiscoverCardAction::ShowInstalledInExplorer => {
                                if let Some(cw) = installed {
                                    reveal_path = Some(cw.path);
                                }
                            }
                            DiscoverCardAction::SyncStaticFrameInstalled => {
                                if let Some(cw) = installed {
                                    sync_static_wp = Some((cw.id, cw.name));
                                }
                            }
                            DiscoverCardAction::CancelDownload => {
                                clicked_cancel_id = Some(item.id.clone());
                            }
                            DiscoverCardAction::RequestDelete => {
                                if let Some(cw) = installed {
                                    request_delete_id = Some(cw.id);
                                }
                            }
                            DiscoverCardAction::ConfirmDelete => {
                                if let Some(cw) = installed {
                                    confirmed_delete = Some((cw.id, cw.path));
                                }
                            }
                            DiscoverCardAction::CancelDelete => {
                                cancel_delete_confirm = true;
                            }
                            DiscoverCardAction::None => {}
                        }
                    }
                });
                ui.add_space(spacing);
            }

            for id in thumbs_to_touch {
                self.touch_discover_thumb(&id);
            }
            for (id, url) in thumbs_to_queue {
                self.ensure_discover_thumb_queued(&id, &url);
            }

            // Pagination (`Load More`)
            if let Some(ref next_url) = self.discover_next_page {
                ui.add_space(6.0);
                ui.vertical_centered(|ui| {
                    if self.discover_loading_more {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Loading more wallpapers...")
                                    .font(FontId::proportional(12.5))
                                    .color(TEXT_MUTED),
                            );
                        });
                    } else {
                        let more_btn = egui::Button::new(
                            RichText::new("Load More Wallpapers")
                                .strong()
                                .size(12.5)
                                .color(TEXT_PRIMARY),
                        )
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0, ACCENT_CYAN.linear_multiply(0.75)))
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(200.0, 36.0));
                        if ui.add(more_btn).clicked() {
                            trigger_load_more = Some(next_url.clone());
                        }
                    }
                });
                ui.add_space(10.0);
            }
        }

        // Dispatch delete confirmations & catalog actions cleanly after UI borrowing ends
        if cancel_delete_confirm {
            self.discover_confirm_delete_id = None;
        }
        if let Some(req_id) = request_delete_id {
            self.discover_confirm_delete_id = Some(req_id);
        }

        if reset_all_filters {
            let need_reload = !self.discover_active_query.is_empty()
                || !self.discover_quality.resolution.is_4k();
            self.discover_confirm_delete_id = None;
            self.discover_search_input.clear();
            self.discover_active_query.clear();
            self.discover_sort_mode = DiscoverSortMode::Default;
            self.discover_size_min_input.clear();
            self.discover_size_max_input.clear();
            self.discover_size_range = DiscoverSizeRange::default();
            self.discover_quality = DiscoverQuality::default();
            if need_reload {
                let url = self.discover_category.page_url_with_4k_filter(1, true);
                self.request_discover_page(ui.ctx(), url, false);
            }
        }
        if clear_size_filter {
            self.discover_size_min_input.clear();
            self.discover_size_max_input.clear();
            self.discover_size_range = DiscoverSizeRange::default();
        }

        if let Some(fid) = toggle_fav_id {
            self.toggle_favorite_async(&fid);
        } else if let Some((sid, sname)) = sync_static_wp {
            self.trigger_static_sync_ipc(Some(sid), sname);
        } else if let Some(path) = reveal_path {
            reveal_file_in_explorer(Path::new(&path));
        } else if let Some((rid, rname)) = request_rename {
            self.start_rename_wallpaper(rid, rname);
        } else if let Some((del_id, del_path)) = confirmed_delete {
            self.confirm_delete_wallpaper_async(ui.ctx(), del_id, del_path);
        } else if clear_search {
            self.discover_confirm_delete_id = None;
            self.discover_search_input.clear();
            self.discover_active_query.clear();
            let url = self
                .discover_category
                .page_url_with_4k_filter(1, self.discover_quality.resolution.is_4k());
            self.request_discover_page(ui.ctx(), url, false);
        } else if trigger_search {
            self.discover_confirm_delete_id = None;
            let q = self.discover_search_input.trim().to_string();
            self.discover_active_query = q.clone();
            let url = if q.is_empty() {
                self.discover_category
                    .page_url_with_4k_filter(1, self.discover_quality.resolution.is_4k())
            } else {
                search_url(&q)
            };
            self.request_discover_page(ui.ctx(), url, false);
        } else if let Some(cat) = switch_category {
            self.discover_confirm_delete_id = None;
            self.discover_category = cat;
            self.discover_search_input.clear();
            self.discover_active_query.clear();
            let url = cat.page_url_with_4k_filter(1, self.discover_quality.resolution.is_4k());
            self.request_discover_page(ui.ctx(), url, false);
        } else if let Some(new_res) = switch_resolution {
            self.discover_confirm_delete_id = None;
            self.discover_quality.resolution = new_res;
            // Refresh curated category results cleanly for strict 4K vs 1080p browsing
            if self.discover_active_query.is_empty() {
                let url = self
                    .discover_category
                    .page_url_with_4k_filter(1, new_res.is_4k());
                self.request_discover_page(ui.ctx(), url, false);
            }
        } else if trigger_retry {
            if let Some(failed_next) = self.discover_failed_next_page.clone()
                && !self.discover_items.is_empty()
            {
                // Preserve already-loaded cards and retry only the failed `Load More` page.
                self.request_discover_page(ui.ctx(), failed_next, true);
            } else {
                let url = if self.discover_active_query.is_empty() {
                    self.discover_category
                        .page_url_with_4k_filter(1, self.discover_quality.resolution.is_4k())
                } else {
                    search_url(&self.discover_active_query)
                };
                self.request_discover_page(ui.ctx(), url, false);
            }
        } else if let Some(next_url) = trigger_load_more {
            self.request_discover_page(ui.ctx(), next_url, true);
        } else if let Some(cancel_id) = clicked_cancel_id
            && let Some(task) = self.discover_downloads.get(&cancel_id)
        {
            task.cancel.store(true, Ordering::SeqCst);
        } else if let Some((apply_id, target_mon)) = clicked_apply {
            self.apply_wallpaper_to_target(&apply_id, target_mon);
        } else if let Some(item) = clicked_download {
            self.discover_confirm_delete_id = None;
            self.start_discover_download(ui.ctx(), item);
        }
    }

    fn render_add_wallpaper_stage(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Add Wallpaper")
                .font(FontId::proportional(19.0))
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.label(
            RichText::new(
                "Import high-framerate live wallpapers from video links or local files.",
            )
            .font(FontId::proportional(12.0))
            .color(TEXT_MUTED),
        );
        ui.add_space(14.0);

        struct PendingUrlDownload {
            info: VideoProbeInfo,
            custom_name: String,
            tier: QualityTier,
            fps: u32,
            use_clip: bool,
            clip_start: String,
            clip_end: String,
            clip_range: Option<ClipRange>,
        }
        let mut trigger_probe = false;
        let mut trigger_download: Option<PendingUrlDownload> = None;
        let mut trigger_url_clear = false;
        let mut trigger_url_paste = false;
        let mut url_was_edited = false;
        let is_busy = self.is_url_busy();
        let save_dir = self.local_config.resolved_wallpapers_dir();

        // Card 1: Multi-Platform Video URL Importer (always-visible URL input + auto-reset)
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(20))
            .show(ui, |ui| {
                let inner_w = (ui.available_width() - 8.0).max(260.0);
                ui.set_width(inner_w);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Import from Video URL")
                            .font(font_semibold(16.0))
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(56, 189, 248, 22))
                            .corner_radius(CornerRadius::same(10))
                            .stroke(Stroke::new(
                                0.8,
                                Color32::from_rgba_unmultiplied(56, 189, 248, 95),
                            ))
                            .inner_margin(Margin::symmetric(8, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("Up to 4K · 60 FPS")
                                        .font(font_semibold(10.5))
                                        .color(ACCENT_CYAN),
                                );
                            });
                    });
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Paste any link from live wallpaper websites, YouTube, X, Instagram, TikTok, or direct video URLs — Up to 4K · 60 FPS",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_MUTED),
                );
                ui.add_space(14.0);

                // Permanently visible URL bar with inline close button + 1-click `Paste` + `Inspect Link`
                // Stacks cleanly onto 2 rows on narrow viewports so the URL box stays spacious with 0.0px overflow.
                let paste_w = 62.0;
                let button_w = 114.0;
                let stack_url_actions = inner_w < 430.0;
                let show_clear = !self.video_url_input.is_empty() && !is_busy;
                let mut enter_pressed = false;

                let render_url_box = |ui: &mut egui::Ui,
                                      input: &mut String,
                                      box_w: f32,
                                      edited: &mut bool,
                                      enter: &mut bool,
                                      clear: &mut bool| {
                    let edit_w = (box_w - if show_clear { 46.0 } else { 26.0 }).max(96.0);
                    Frame::new()
                        .fill(BG_INPUT)
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(
                            1.0,
                            if is_busy { BORDER_PANEL } else { BORDER_SUBTLE },
                        ))
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let resp = ui.add_enabled(
                                    !is_busy,
                                    egui::TextEdit::singleline(input)
                                        .id_salt("studio_url_input")
                                        .hint_text("Paste a video or wallpaper URL...")
                                        .frame(Frame::NONE)
                                        .desired_width(edit_w),
                                );
                                field_focus(ui, &resp);
                                if resp.changed() {
                                    *edited = true;
                                }
                                if !is_busy
                                    && resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    *enter = true;
                                }
                                if show_clear
                                    && vector_icon_button(
                                        ui,
                                        "url_input_clear",
                                        StudioIcon::Close,
                                        18.0,
                                        TEXT_MUTED,
                                        TEXT_PRIMARY,
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 22),
                                        "Clear link",
                                    )
                                    .clicked()
                                {
                                    *clear = true;
                                }
                            });
                        });
                };

                let render_url_buttons = |ui: &mut egui::Ui,
                                          paste_out: &mut bool,
                                          probe_out: &mut bool| {
                    let paste_btn = egui::Button::new(
                        RichText::new("Paste")
                            .font(font_semibold(12.0))
                            .color(if is_busy { TEXT_MUTED } else { TEXT_PRIMARY }),
                    )
                    .fill(if is_busy {
                        BG_CARD
                    } else {
                        BG_CARD_HOVER
                    })
                    .stroke(Stroke::new(
                        1.0,
                        if is_busy { BORDER_PANEL } else { BORDER_SUBTLE },
                    ))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(paste_w, 34.0));
                    if ui
                        .add_enabled(!is_busy, paste_btn)
                        .on_hover_text("Paste video link from Windows clipboard")
                        .clicked()
                    {
                        *paste_out = true;
                    }

                    let btn = egui::Button::new(
                        RichText::new("Inspect Link")
                            .font(font_semibold(12.2))
                            .color(if is_busy {
                                TEXT_MUTED
                            } else {
                                Color32::from_rgb(9, 9, 11)
                            }),
                    )
                    .fill(if is_busy {
                        Color32::from_rgb(26, 26, 30)
                    } else {
                        ACCENT_CYAN
                    })
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(button_w, 34.0));

                    if ui.add_enabled(!is_busy, btn).clicked() {
                        *probe_out = true;
                    }
                };

                if stack_url_actions {
                    render_url_box(
                        ui,
                        &mut self.video_url_input,
                        inner_w,
                        &mut url_was_edited,
                        &mut enter_pressed,
                        &mut trigger_url_clear,
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        render_url_buttons(ui, &mut trigger_url_paste, &mut trigger_probe);
                    });
                } else {
                    let box_w = (inner_w - paste_w - button_w - 22.0).max(160.0);
                    ui.horizontal(|ui| {
                        render_url_box(
                            ui,
                            &mut self.video_url_input,
                            box_w,
                            &mut url_was_edited,
                            &mut enter_pressed,
                            &mut trigger_url_clear,
                        );
                        render_url_buttons(ui, &mut trigger_url_paste, &mut trigger_probe);
                    });
                }
                if enter_pressed {
                    trigger_probe = true;
                }

                ui.add_space(7.0);
                ui.label(
                    RichText::new(
                        "Users are solely responsible for the links and media they choose to import.",
                    )
                    .font(FontId::proportional(11.0))
                    .color(TEXT_MUTED),
                );

                if !matches!(self.url_flow, VideoUrlFlowState::Idle) {
                    ui.add_space(12.0);
                }

                match &mut self.url_flow {
                    VideoUrlFlowState::Idle => {}
                    VideoUrlFlowState::Probing {
                        cancel,
                        status,
                        progress,
                        ..
                    } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(status.as_str())
                                    .font(FontId::proportional(13.0))
                                    .color(TEXT_PRIMARY),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let cancel_btn = egui::Button::new(
                                    RichText::new("Cancel").color(ACCENT_ROSE).strong(),
                                )
                                .corner_radius(CornerRadius::same(8));
                                if ui.add(cancel_btn).clicked() {
                                    cancel.store(true, Ordering::SeqCst);
                                }
                            });
                        });
                        if let Some(frac) = *progress {
                            ui.add_space(10.0);
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_height(8.0)
                                    .fill(ACCENT_CYAN)
                                    .animate(true),
                            );
                        }
                    }
                    VideoUrlFlowState::Selecting {
                        info,
                        custom_name,
                        selected_tier,
                        selected_fps,
                        use_clip,
                        clip_start_input,
                        clip_end_input,
                    } => {
                        let mut name_submit = false;
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Name:")
                                    .strong()
                                    .color(TEXT_MUTED)
                                    .size(12.5),
                            );
                            ui.add_space(6.0);
                            let name_w = (inner_w - 64.0).max(200.0);
                            let name_resp = ui.add(
                                egui::TextEdit::singleline(custom_name)
                                    .id_salt("studio_name_select")
                                    .hint_text("Wallpaper display name")
                                    .desired_width(name_w)
                                    .margin(Margin::symmetric(10, 7)),
                            );
                            if name_resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                name_submit = true;
                            }
                        });

                        ui.add_space(12.0);

                        let can_clip = info.supports_clip_range();
                        let clip_validation: Option<Result<ClipRange, String>> =
                            if can_clip && *use_clip {
                                Some(validate_clip_range(
                                    clip_start_input,
                                    clip_end_input,
                                    info.duration_secs.unwrap_or(0.0),
                                ))
                            } else {
                                None
                            };
                        let active_clip: Option<ClipRange> =
                            clip_validation.as_ref().and_then(|r| r.as_ref().ok().copied());
                        let clip_err: Option<&str> =
                            clip_validation.as_ref().and_then(|r| r.as_ref().err().map(String::as_str));

                        if let Some(ref ws) = info.steam_workshop {
                            ui.horizontal(|ui| {
                                Frame::new()
                                    .fill(Color32::from_rgba_unmultiplied(129, 140, 248, 28))
                                    .corner_radius(CornerRadius::same(10))
                                    .stroke(Stroke::new(
                                        1.0,
                                        Color32::from_rgba_unmultiplied(129, 140, 248, 120),
                                    ))
                                    .inner_margin(Margin::symmetric(10, 4))
                                    .show(ui, |ui| {
                                        ui.label(
                                            RichText::new(ws.badge_label())
                                                .font(FontId::proportional(11.5))
                                                .strong()
                                                .color(ACCENT_INDIGO),
                                        );
                                    });
                                ui.add_space(8.0);
                                let ready_hint = match ws.item_type {
                                    WorkshopItemType::Video => {
                                        "Ready to download & extract video wallpaper"
                                    }
                                    WorkshopItemType::Web => {
                                        "Ready to import interactive 3D WebGL wallpaper"
                                    }
                                    WorkshopItemType::Scene => {
                                        "Ready to unpack 3D model, video, or depth-parallax scene"
                                    }
                                };
                                ui.label(
                                    RichText::new(ready_hint)
                                        .font(FontId::proportional(11.5))
                                        .color(TEXT_MUTED),
                                );
                            });
                        } else {
                            // Row 1 — Quality pills with live per-tier sizes & `RECOMMENDED` micro-tag
                            let rec_tier = recommended_quality_tier(info);
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                ui.label(
                                    RichText::new("Quality:")
                                        .strong()
                                        .color(TEXT_MUTED)
                                        .size(12.5),
                                );
                                for t_info in info.tiers {
                                    let is_sel = *selected_tier == t_info.tier;
                                    let is_rec = t_info.available && t_info.tier == rec_tier;
                                    let tier_fps = if *selected_fps > 30 && t_info.has_60fps {
                                        60
                                    } else {
                                        30
                                    };
                                    let base_txt = if t_info.available
                                        && let Some((bytes, is_est)) =
                                            info.size_for_selection(t_info.tier, tier_fps, active_clip)
                                    {
                                        let sz = format_bytes_compact(bytes, is_est);
                                        if sz.is_empty() {
                                            t_info.tier.label().to_string()
                                        } else {
                                            format!("{} · {sz}", t_info.tier.label())
                                        }
                                    } else {
                                        t_info.tier.label().to_string()
                                    };
                                    let pill_text = if is_rec {
                                        format!("{base_txt} · RECOMMENDED")
                                    } else {
                                        base_txt
                                    };
                                    let pill_resp = animated_pill(
                                        ui,
                                        ("tier_pill", t_info.tier.height()),
                                        &pill_text,
                                        is_sel,
                                        t_info.available,
                                        ACCENT_CYAN,
                                    );
                                    if t_info.available && pill_resp.clicked() {
                                        *selected_tier = t_info.tier;
                                        *selected_fps = if t_info.has_60fps { 60 } else { 30 };
                                    } else if !t_info.available {
                                        pill_resp.on_hover_text("Not available for this video");
                                    }
                                }
                            });

                            ui.add_space(8.0);

                            // Row 2 — Frame Rate pills (30 FPS | 60 FPS)
                            let cur_tier_info = info.tier_info(*selected_tier);
                            if !cur_tier_info.has_60fps && *selected_fps > 30 {
                                *selected_fps = 30;
                            }
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                ui.label(
                                    RichText::new("Frame Rate:")
                                        .strong()
                                        .color(TEXT_MUTED)
                                        .size(12.5),
                                );
                                if animated_pill(
                                    ui,
                                    "fps_pill_30",
                                    "30 FPS",
                                    *selected_fps == 30,
                                    true,
                                    ACCENT_CYAN,
                                )
                                .clicked()
                                {
                                    *selected_fps = 30;
                                }
                                let p60 = animated_pill(
                                    ui,
                                    "fps_pill_60",
                                    "60 FPS",
                                    *selected_fps == 60,
                                    cur_tier_info.has_60fps,
                                    ACCENT_CYAN,
                                );
                                if cur_tier_info.has_60fps && p60.clicked() {
                                    *selected_fps = 60;
                                } else if !cur_tier_info.has_60fps {
                                    p60.on_hover_text(
                                        "60 FPS is not available at this resolution",
                                    );
                                }
                            });

                            // Row 3 — Smart Pre-Download Clip Range for long videos (> 120s)
                            if can_clip {
                                let dur_u64 = info.duration_secs.unwrap_or(0.0).ceil() as u64;
                                ui.add_space(8.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                    ui.label(
                                        RichText::new("Download Range:")
                                            .strong()
                                            .color(TEXT_MUTED)
                                            .size(12.5),
                                    );
                                    if animated_pill(
                                        ui,
                                        "clip_mode_seg",
                                        "Clip Segment",
                                        *use_clip,
                                        true,
                                        ACCENT_CYAN,
                                    )
                                    .clicked()
                                    {
                                        *use_clip = true;
                                    }
                                    if animated_pill(
                                        ui,
                                        "clip_mode_full",
                                        "Full Video",
                                        !*use_clip,
                                        true,
                                        ACCENT_CYAN,
                                    )
                                    .clicked()
                                    {
                                        *use_clip = false;
                                    }
                                    if *use_clip {
                                        for (secs, lbl) in [(15u64, "15s"), (30, "30s"), (60, "60s")]
                                        {
                                            let end_s = secs.min(dur_u64);
                                            let is_preset = active_clip.is_some_and(|c| {
                                                c.start_secs == 0 && c.end_secs == end_s
                                            });
                                            if compact_segment_pill(
                                                ui,
                                                ("clip_preset", secs),
                                                lbl,
                                                is_preset,
                                            )
                                            .clicked()
                                            {
                                                *clip_start_input = "00:00".to_string();
                                                *clip_end_input = format_timestamp_input(end_s);
                                            }
                                        }
                                    }
                                });
                                if *use_clip {
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                        ui.label(
                                            RichText::new("Start:")
                                                .font(font_semibold(11.5))
                                                .color(TEXT_MUTED),
                                        );
                                        ui.add(
                                            egui::TextEdit::singleline(clip_start_input)
                                                .id_salt("clip_start_input")
                                                .hint_text("00:00")
                                                .desired_width(66.0)
                                                .margin(Margin::symmetric(8, 4)),
                                        );
                                        ui.label(
                                            RichText::new("End:")
                                                .font(font_semibold(11.5))
                                                .color(TEXT_MUTED),
                                        );
                                        ui.add(
                                            egui::TextEdit::singleline(clip_end_input)
                                                .id_salt("clip_end_input")
                                                .hint_text("00:30")
                                                .desired_width(66.0)
                                                .margin(Margin::symmetric(8, 4)),
                                        );
                                        if let Some(err) = clip_err {
                                            ui.label(
                                                RichText::new(err)
                                                    .font(FontId::proportional(11.2))
                                                    .color(ACCENT_ROSE),
                                            );
                                        } else if let Some(c) = active_clip {
                                            ui.label(
                                                RichText::new(format!(
                                                    "{}s loop cut directly on download",
                                                    c.duration_secs()
                                                ))
                                                .font(FontId::proportional(11.2))
                                                .color(TEXT_MUTED),
                                            );
                                        }
                                    });
                                }
                            }

                            // Compact Duration + Estimated Size + Remaining Disk Space + Large-File Warning strip
                            let sel_size =
                                info.size_for_selection(*selected_tier, *selected_fps, active_clip);
                            let free_bytes = match &self.cached_free_disk_bytes {
                                Some((dir, ts, b)) if dir == &save_dir && ts.elapsed() < Duration::from_secs(10) => *b,
                                _ => {
                                    let fetched = crate::config::available_disk_space_bytes(&save_dir);
                                    self.cached_free_disk_bytes = Some((save_dir.clone(), Instant::now(), fetched));
                                    fetched
                                }
                            };
                            if info.duration_secs.is_some() || sel_size.is_some() || free_bytes.is_some() {
                                ui.add_space(8.0);
                                let max_bytes = self.local_config.max_download_size_bytes();
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(10.0, 4.0);
                                    if let Some(dur) = info.duration_secs {
                                        ui.label(
                                            RichText::new(format!(
                                                "Duration: {}",
                                                format_duration_hms(dur.round().max(1.0) as u64)
                                            ))
                                            .font(font_tabular(11.4))
                                            .color(TEXT_SECONDARY),
                                        );
                                    }
                                    if let Some((bytes, is_est)) = sel_size {
                                        let sz_txt = format_bytes_compact(bytes, is_est);
                                        ui.label(
                                            RichText::new(format!("Estimated Size: {sz_txt}"))
                                                .font(font_tabular(11.4))
                                                .color(ACCENT_CYAN),
                                        );
                                        let over_limit = max_bytes.is_some_and(|lim| bytes > lim);
                                        let very_large = bytes > 500 * 1024 * 1024;
                                        if over_limit {
                                            let lim_mb =
                                                self.local_config.max_download_size_mb.unwrap_or(0);
                                            Frame::new()
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    251, 191, 36, 22,
                                                ))
                                                .corner_radius(CornerRadius::same(6))
                                                .stroke(Stroke::new(
                                                    0.9,
                                                    STUDIO_AMBER.linear_multiply(0.75),
                                                ))
                                                .inner_margin(Margin::symmetric(7, 2))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        RichText::new(format!(
                                                            "Exceeds {lim_mb} MB limit in Settings"
                                                        ))
                                                        .font(font_semibold(10.5))
                                                        .color(STUDIO_AMBER),
                                                    );
                                                });
                                        } else if very_large {
                                            Frame::new()
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    251, 191, 36, 22,
                                                ))
                                                .corner_radius(CornerRadius::same(6))
                                                .stroke(Stroke::new(
                                                    0.9,
                                                    STUDIO_AMBER.linear_multiply(0.75),
                                                ))
                                                .inner_margin(Margin::symmetric(7, 2))
                                                .show(ui, |ui| {
                                                    ui.label(
                                                        RichText::new(
                                                            "Large download (> 500 MB)",
                                                        )
                                                        .font(font_semibold(10.5))
                                                        .color(STUDIO_AMBER),
                                                    );
                                                });
                                        }
                                    }
                                    if let Some(free) = free_bytes {
                                            let low_disk = sel_size.is_some_and(|(bytes, _)| free < bytes.saturating_mul(2));
                                            ui.label(
                                                RichText::new(format!(
                                                    "· {} free",
                                                    format_storage_bytes(free)
                                                ))
                                                .font(font_tabular(11.2))
                                                .color(if low_disk {
                                                    STUDIO_AMBER
                                                } else {
                                                    TEXT_MUTED
                                                }),
                                            );
                                        }
                                });
                            }
                        }

                        ui.add_space(12.0);

                        let sel_btn_size = if let Some(ref ws) = info.steam_workshop {
                            if ws.file_size > 0 {
                                Some((ws.file_size, false))
                            } else {
                                None
                            }
                        } else {
                            info.size_for_selection(*selected_tier, *selected_fps, active_clip)
                        };
                        let dl_btn_label = if let Some((bytes, is_est)) = sel_btn_size {
                            let sz = format_bytes_compact(bytes, is_est);
                            if sz.is_empty() {
                                "Download & Apply".to_string()
                            } else {
                                format!("Download & Apply ({sz})")
                            }
                        } else {
                            "Download & Apply".to_string()
                        };
                        let can_start_dl = clip_err.is_none();
                        let dl_btn = egui::Button::new(
                            RichText::new(dl_btn_label)
                                .strong()
                                .color(Color32::from_rgb(9, 9, 11)),
                        )
                        .fill(ACCENT_CYAN)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(186.0, 36.0));
                        let dl_resp = ui.add_enabled(can_start_dl, dl_btn);
                        if can_start_dl && dl_resp.hovered() {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        }
                        if can_start_dl && (dl_resp.clicked() || name_submit) {
                            trigger_download = Some(PendingUrlDownload {
                                info: info.clone(),
                                custom_name: custom_name.clone(),
                                tier: *selected_tier,
                                fps: *selected_fps,
                                use_clip: *use_clip,
                                clip_start: clip_start_input.clone(),
                                clip_end: clip_end_input.clone(),
                                clip_range: active_clip,
                            });
                        }
                    }
                    VideoUrlFlowState::Downloading {
                        info,
                        custom_name,
                        selected_tier,
                        selected_fps,
                        cancel,
                        status,
                        progress,
                        ..
                    } => {
                        let right_badge = info
                            .steam_workshop
                            .as_ref()
                            .map(|ws| ws.badge_label())
                            .unwrap_or_else(|| {
                                format!("{} · {} FPS", selected_tier.label(), selected_fps)
                            });
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Name:")
                                    .strong()
                                    .color(TEXT_MUTED)
                                    .size(12.0),
                            );
                            let badge_reserve = if info.steam_workshop.is_some() {
                                250.0
                            } else {
                                170.0
                            };
                            ui.add(
                                egui::TextEdit::singleline(custom_name)
                                    .id_salt("studio_name_dl")
                                    .desired_width((inner_w - badge_reserve).max(160.0))
                                    .margin(Margin::symmetric(8, 5)),
                            );
                            ui.label(
                                RichText::new(right_badge)
                                    .font(FontId::proportional(11.5))
                                    .strong()
                                    .color(if info.steam_workshop.is_some() {
                                        ACCENT_INDIGO
                                    } else {
                                        ACCENT_CYAN
                                    }),
                            );
                        });
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(status.as_str())
                                    .font(FontId::proportional(12.5))
                                    .color(TEXT_PRIMARY),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let cancel_btn = egui::Button::new(
                                    RichText::new("Cancel").color(ACCENT_ROSE).strong(),
                                )
                                .corner_radius(CornerRadius::same(8));
                                if ui.add(cancel_btn).clicked() {
                                    cancel.store(true, Ordering::SeqCst);
                                }
                            });
                        });
                        ui.add_space(10.0);
                        ui.add(
                            egui::ProgressBar::new(*progress)
                                .desired_height(9.0)
                                .fill(ACCENT_CYAN)
                                .animate(true),
                        );
                    }
                }

                ui.add_space(12.0);
                ui.horizontal_wrapped(|ui| {
                    let save_path_str = save_dir.display().to_string();
                    ui.label(
                        RichText::new(format!("Saving to: {save_path_str}"))
                            .font(FontId::proportional(11.0))
                            .color(TEXT_MUTED),
                    )
                    .on_hover_text(&save_path_str);
                    if ui
                        .small_button(RichText::new("Open Folder").size(11.0))
                        .clicked()
                    {
                        open_folder_in_explorer(&save_dir);
                    }
                });

                if let Some(ref err_msg) = self.url_error {
                    let steam_item_id = match &self.url_flow {
                        VideoUrlFlowState::Selecting { info, .. } => info
                            .steam_workshop
                            .as_ref()
                            .map(|ws| ws.published_file_id.clone()),
                        _ => crate::engine::steam_workshop::extract_steam_workshop_id(
                            &self.video_url_input,
                        ),
                    };
                    let show_open_in_steam = steam_item_id.is_some()
                        && err_msg.contains("Subscribe in Steam");

                    ui.add_space(10.0);
                    Frame::new()
                        .fill(Color32::from_rgb(20, 14, 24))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, ACCENT_ROSE.linear_multiply(0.75)))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(RichText::new(err_msg).color(ACCENT_ROSE).size(12.0));
                                if show_open_in_steam
                                    && let Some(ref item_id) = steam_item_id
                                    && ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new("Open in Steam")
                                                    .size(11.5)
                                                    .strong()
                                                    .color(Color32::from_rgb(9, 9, 11)),
                                            )
                                            .fill(ACCENT_INDIGO)
                                            .corner_radius(CornerRadius::same(6)),
                                        )
                                        .clicked()
                                {
                                    open_steam_workshop_page(item_id);
                                }
                            });
                        });
                }
            });

        if trigger_url_clear {
            self.video_url_input.clear();
            apply_url_input_edit(&mut self.url_flow, &mut self.url_error);
        } else if trigger_url_paste {
            if let Some(pasted) = read_windows_clipboard_text() {
                self.video_url_input = pasted;
                apply_url_input_edit(&mut self.url_flow, &mut self.url_error);
            } else {
                self.toasts
                    .push(ToastKind::Info, "Clipboard is empty or has no text");
            }
        } else if url_was_edited {
            apply_url_input_edit(&mut self.url_flow, &mut self.url_error);
        }

        if trigger_probe {
            self.start_video_url_probe(ui.ctx());
        } else if let Some(dl) = trigger_download {
            self.start_video_url_download(
                ui.ctx(),
                dl.info,
                dl.custom_name,
                dl.tier,
                dl.fps,
                dl.use_clip,
                dl.clip_start,
                dl.clip_end,
                dl.clip_range,
            );
        }

        ui.add_space(14.0);

        // Card 2: Import Local Wallpaper
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(20))
            .show(ui, |ui| {
                let card2_w = (ui.available_width() - 8.0).max(260.0);
                ui.set_width(card2_w);

                ui.label(
                    RichText::new("Import Local Wallpaper")
                        .font(font_semibold(16.0))
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Select a video, image (JPG, PNG or WebP), 3D model (.glb / .gltf) or interactive WebGL scene (.html).",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_MUTED),
                );
                ui.add_space(14.0);

                let pick_busy = self.pending_file_pick_rx.is_some();
                let pick_btn = egui::Button::new(
                    RichText::new(if pick_busy {
                        "Opening File Picker..."
                    } else {
                        "Browse Files..."
                    })
                    .font(font_semibold(12.2))
                    .color(if pick_busy { TEXT_MUTED } else { TEXT_PRIMARY }),
                )
                .fill(BG_CARD_HOVER)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .min_size(Vec2::new(card2_w.min(250.0), 34.0))
                .corner_radius(CornerRadius::same(8));

                let pick_clicked = ui
                    .horizontal(|ui| ui.add_enabled(!pick_busy, pick_btn).clicked())
                    .inner;
                if pick_clicked {
                    let (tx, rx) = mpsc::channel();
                    let ctx_clone = ui.ctx().clone();
                    self.pending_file_pick_rx = Some(rx);
                    let _ = std::thread::Builder::new()
                        .name("ourwallpaper-file-dialog".to_string())
                        .spawn(move || {
                            let picked = rfd::FileDialog::new()
                                .add_filter(
                                    "Videos, Images & 3D Scenes",
                                    &[
                                        "jpg", "jpeg", "png", "webp", "mp4", "mkv", "webm", "mov", "avi", "glb", "gltf", "html",
                                        "htm",
                                    ],
                                )
                                .add_filter("Image Files", &["jpg", "jpeg", "png", "webp"])
                                .add_filter("Video Files", &["mp4", "mkv", "webm", "mov", "avi"])
                                .add_filter("3D Models (.glb / .gltf)", &["glb", "gltf"])
                                .add_filter("3D WebGL Scenes (.html)", &["html", "htm"])
                                .pick_file();
                            let _ = tx.send(picked);
                            ctx_clone.request_repaint();
                        });
                }
            });

        ui.add_space(14.0);

        // Card 3: 1-Click Local Steam Workshop Library Importer
        let mut trigger_steam_scan = false;
        let mut trigger_steam_import: Option<LocalSteamWorkshopItem> = None;
        let mut trigger_steam_apply_id: Option<String> = None;

        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(20))
            .show(ui, |ui| {
                let inner_w = (ui.available_width() - 8.0).max(260.0);
                ui.set_width(inner_w);

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Import from Local Steam Workshop")
                            .font(font_semibold(16.0))
                            .color(TEXT_PRIMARY),
                    );
                    if inner_w >= 410.0 {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(129, 140, 248, 22))
                                .corner_radius(CornerRadius::same(10))
                                .stroke(Stroke::new(
                                    0.8,
                                    Color32::from_rgba_unmultiplied(129, 140, 248, 95),
                                ))
                                .inner_margin(Margin::symmetric(8, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("1-CLICK LOCAL IMPORT")
                                            .font(FontId::proportional(10.0))
                                            .strong()
                                            .color(ACCENT_INDIGO),
                                    );
                                });
                        });
                    }
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Scan your local Steam libraries for subscribed Video, 3D Web, and Scene wallpapers and import them into OurWallpaper in 1 click.",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_MUTED),
                );
                ui.add_space(14.0);

                ui.horizontal_wrapped(|ui| {
                    let scan_btn = egui::Button::new(
                        RichText::new(if self.steam_scan_done {
                            "Rescan Local Steam Folders"
                        } else {
                            "Scan Local Steam Folders"
                        })
                        .strong()
                        .color(if self.steam_scan_loading {
                            TEXT_MUTED
                        } else {
                            TEXT_PRIMARY
                        }),
                    )
                    .fill(Color32::from_rgb(26, 26, 30))
                    .stroke(Stroke::new(1.0, ACCENT_INDIGO.linear_multiply(0.8)))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(210.0, 36.0));

                    if ui.add_enabled(!self.steam_scan_loading, scan_btn).clicked() {
                        trigger_steam_scan = true;
                    }

                    if self.steam_scan_loading {
                        ui.add_space(8.0);
                        ui.spinner();
                        ui.label(
                            RichText::new("Scanning Steam library folders...")
                                .font(FontId::proportional(12.0))
                                .color(TEXT_MUTED),
                        );
                    } else if self.steam_scan_done && !self.steam_local_items.is_empty() {
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!(
                                "Found {} local Steam Workshop {}",
                                self.steam_local_items.len(),
                                if self.steam_local_items.len() == 1 {
                                    "wallpaper"
                                } else {
                                    "wallpapers"
                                }
                            ))
                            .font(FontId::proportional(12.0))
                            .strong()
                            .color(ACCENT_EMERALD),
                        );
                    }
                });

                if self.steam_scan_done && !self.steam_scan_loading {
                    ui.add_space(12.0);
                    if self.steam_local_items.is_empty() {
                        Frame::new()
                            .fill(BG_INPUT)
                            .corner_radius(CornerRadius::same(8))
                            .stroke(Stroke::new(1.0, BORDER_PANEL))
                            .inner_margin(Margin::symmetric(14, 10))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width().max(220.0));
                                ui.label(
                                    RichText::new(
                                        "No local Steam Workshop wallpapers found on this PC",
                                    )
                                    .font(FontId::proportional(12.5))
                                    .color(TEXT_MUTED),
                                );
                            });
                    } else {
                        let items_clone = self.steam_local_items.clone();
                        for item in &items_clone {
                            let installed_id = self.find_installed_steam_wallpaper_id(item);
                            let is_importing =
                                self.steam_importing_id.as_deref() == Some(item.item_id.as_str());
                            let any_importing = self.steam_importing_id.is_some();
                            let (type_label, type_col) = match item.item_type {
                                WorkshopItemType::Video => ("VIDEO", ACCENT_EMERALD),
                                WorkshopItemType::Web => ("3D WEB", ACCENT_CYAN),
                                WorkshopItemType::Scene => ("3D SCENE", ACCENT_VIOLET),
                            };

                            Frame::new()
                                .fill(BG_INPUT)
                                .corner_radius(CornerRadius::same(8))
                                .stroke(Stroke::new(1.0, BORDER_PANEL))
                                .inner_margin(Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    let row_w = ui.available_width().max(220.0);
                                    ui.set_width(row_w);
                                    let info_w = (row_w - 130.0).max(110.0);
                                    ui.horizontal(|ui| {
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(info_w, 34.0),
                                            Layout::top_down(Align::Min),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.y = 2.0;
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&item.title)
                                                            .font(font_semibold(13.0))
                                                            .color(TEXT_PRIMARY),
                                                    )
                                                    .truncate(),
                                                )
                                                .on_hover_text(&item.title);
                                                ui.horizontal(|ui| {
                                                    ui.label(
                                                        RichText::new(type_label)
                                                            .font(font_semibold(10.0))
                                                            .color(type_col),
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(format!(
                                                                "· {} · ID {}",
                                                                item.size_mb_label(),
                                                                item.item_id
                                                            ))
                                                            .font(FontId::proportional(11.0))
                                                            .color(TEXT_MUTED),
                                                        )
                                                        .truncate(),
                                                    );
                                                });
                                            },
                                        );

                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if is_importing {
                                                ui.label(
                                                    RichText::new("Importing...")
                                                        .size(11.5)
                                                        .color(ACCENT_CYAN),
                                                );
                                                ui.spinner();
                                            } else if let Some(ref wp_id) = installed_id {
                                                let apply_btn = egui::Button::new(
                                                    RichText::new("Apply")
                                                        .strong()
                                                        .size(11.5)
                                                        .color(ACCENT_EMERALD),
                                                )
                                                .fill(Color32::from_rgba_unmultiplied(
                                                    16, 185, 129, 28,
                                                ))
                                                .stroke(Stroke::new(1.0, ACCENT_EMERALD))
                                                .corner_radius(CornerRadius::same(7))
                                                .min_size(Vec2::new(92.0, 28.0));
                                                if ui.add(apply_btn).clicked() {
                                                    trigger_steam_apply_id = Some(wp_id.clone());
                                                }
                                            } else {
                                                let imp_btn = egui::Button::new(
                                                    RichText::new("Import & Apply")
                                                        .strong()
                                                        .size(11.5)
                                                        .color(Color32::from_rgb(9, 9, 11)),
                                                )
                                                .fill(ACCENT_CYAN)
                                                .corner_radius(CornerRadius::same(7))
                                                .min_size(Vec2::new(112.0, 28.0));
                                                if ui
                                                    .add_enabled(!any_importing, imp_btn)
                                                    .clicked()
                                                {
                                                    trigger_steam_import = Some(item.clone());
                                                }
                                            }
                                        });
                                    });
                                });
                            ui.add_space(6.0);
                        }
                    }
                }

                if let Some(ref msg) = self.steam_notice {
                    ui.add_space(8.0);
                    Frame::new()
                        .fill(Color32::from_rgb(20, 14, 24))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, ACCENT_ROSE.linear_multiply(0.75)))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(msg).color(ACCENT_ROSE).size(12.0));
                        });
                }
            });

        // P2 Footer: Subtle dashed drag-and-drop / quick-browse zone
        ui.add_space(14.0);
        let drop_w = (ui.available_width() - 4.0).max(260.0);
        let (drop_rect, drop_resp) =
            ui.allocate_exact_size(Vec2::new(drop_w, 64.0), Sense::click());
        let drop_hov = ui.ctx().animate_bool_with_time(
            ui.scope_id().with("add_footer_drop_hov"),
            drop_resp.hovered(),
            0.14,
        );
        if drop_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        ui.painter().rect_filled(
            drop_rect,
            CornerRadius::same(12),
            lerp_color(
                Color32::from_rgb(14, 14, 16),
                Color32::from_rgba_unmultiplied(56, 189, 248, 16),
                drop_hov,
            ),
        );
        paint_dashed_rounded_rect(
            ui.painter(),
            drop_rect.shrink(1.0),
            12.0,
            Stroke::new(
                1.2,
                lerp_color(BORDER_SUBTLE, ACCENT_CYAN.linear_multiply(0.85), drop_hov),
            ),
            7.0,
            5.0,
        );
        let mut drop_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(drop_rect.shrink(8.0))
                .layout(Layout::top_down(Align::Center)),
        );
        drop_ui.add_space(6.0);
        drop_ui.label(
            RichText::new("Drop a video, image or 3D scene here")
                .font(font_semibold(12.2))
                .color(lerp_color(TEXT_SECONDARY, ACCENT_CYAN, drop_hov)),
        );
        drop_ui.add_space(2.0);
        drop_ui.label(
            RichText::new("MP4 · WebM · JPG · PNG · WebP · GLB · HTML · Click to browse")
                .font(FontId::proportional(10.8))
                .color(TEXT_MUTED),
        );
        if drop_resp.clicked() && self.pending_file_pick_rx.is_none() {
            let (tx, rx) = mpsc::channel();
            let ctx_clone = ui.ctx().clone();
            self.pending_file_pick_rx = Some(rx);
            let _ = std::thread::Builder::new()
                .name("ourwallpaper-file-dialog".to_string())
                .spawn(move || {
                    let picked = rfd::FileDialog::new()
                        .add_filter(
                            "Videos, Images & 3D Scenes",
                            &[
                                "jpg", "jpeg", "png", "webp", "mp4", "mkv", "webm", "mov", "avi", "glb", "gltf", "html", "htm",
                            ],
                        )
                        .add_filter("Image Files", &["jpg", "jpeg", "png", "webp"])
                        .add_filter("Video Files", &["mp4", "mkv", "webm", "mov", "avi"])
                        .add_filter("3D Models (.glb / .gltf)", &["glb", "gltf"])
                        .add_filter("3D WebGL Scenes (.html)", &["html", "htm"])
                        .pick_file();
                    let _ = tx.send(picked);
                    ctx_clone.request_repaint();
                });
        }

        if trigger_steam_scan {
            self.start_local_steam_scan(ui.ctx());
        } else if let Some(wp_id) = trigger_steam_apply_id {
            self.apply_wallpaper_async(&wp_id);
        } else if let Some(item) = trigger_steam_import {
            self.start_local_steam_import(ui.ctx(), item);
        }
    }

    /// Renders the `Updates` card at exactly `card_w` (outer) width and returns
    /// `(card_rect, natural_inner_content_height)`.
    #[allow(clippy::too_many_arguments)]
    fn render_settings_updates_card(
        &mut self,
        ui: &mut egui::Ui,
        card_w: f32,
        min_inner_h: f32,
        dirty: &mut bool,
        trigger_update_check: &mut bool,
        trigger_update_install: &mut Option<ReleaseInfo>,
        trigger_apply_staged: &mut Option<StagedUpdate>,
    ) -> (Rect, f32) {
        let frame_out = Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                // 16px margin on each side + 1px stroke on each side.
                let inner_w = (card_w - 34.0).max(0.0);
                ui.set_width(inner_w);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Updates")
                            .font(font_semibold(15.0))
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(56, 189, 248, 20))
                            .corner_radius(CornerRadius::same(10))
                            .stroke(Stroke::new(
                                0.9,
                                Color32::from_rgba_unmultiplied(56, 189, 248, 95),
                            ))
                            .inner_margin(Margin::symmetric(9, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(format!("v{CURRENT_VERSION}"))
                                        .font(font_tabular(11.0))
                                        .color(ACCENT_CYAN),
                                );
                            });
                    });
                });

                ui.add_space(10.0);
                if animated_toggle_row(
                    ui,
                    "toggle_auto_update",
                    &mut self.local_config.auto_update,
                    "Auto-Update",
                    "Install new releases on restart after downloading them",
                ) {
                    *dirty = true;
                }

                ui.add_space(12.0);
                match &self.updater_state {
                    UpdaterUiState::Idle { status, is_error } => {
                        ui.horizontal_wrapped(|ui| {
                            ui.add_space(48.0 + ui.spacing().item_spacing.x);
                            let btn = egui::Button::new(
                                RichText::new("Check for Updates")
                                    .font(font_semibold(12.0))
                                    .color(TEXT_PRIMARY),
                            )
                            .fill(BG_CARD_HOVER)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(146.0, 32.0));
                            let resp = ui.add(btn);
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                            }
                            if resp.clicked() {
                                *trigger_update_check = true;
                            }
                            if !status.is_empty() {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(status)
                                        .font(FontId::proportional(11.4))
                                        .color(if *is_error { ACCENT_ROSE } else { TEXT_MUTED }),
                                );
                            }
                        });
                    }
                    UpdaterUiState::Checking { .. } => {
                        ui.horizontal_wrapped(|ui| {
                            let btn = egui::Button::new(
                                RichText::new("Checking...")
                                    .font(font_semibold(12.0))
                                    .color(TEXT_MUTED),
                            )
                            .fill(Color32::from_rgb(17, 17, 19))
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(146.0, 32.0));
                            ui.add_enabled(false, btn);
                            ui.add_space(4.0);
                            ui.spinner();
                            ui.label(
                                RichText::new("Checking GitHub Releases...")
                                    .font(FontId::proportional(11.4))
                                    .color(TEXT_MUTED),
                            );
                        });
                    }
                    UpdaterUiState::UpdateAvailable { release, error } => {
                        let size_lbl = release.size_label();
                        let hover_notes = if size_lbl.is_empty() {
                            release.release_notes.clone()
                        } else {
                            format!(
                                "Version v{} ({size_lbl})\n\n{}",
                                release.version, release.release_notes
                            )
                        };
                        ui.horizontal_wrapped(|ui| {
                            let btn = egui::Button::new(
                                RichText::new(format!("Update to v{}", release.version))
                                    .font(font_semibold(12.0))
                                    .color(Color32::from_rgb(9, 9, 11)),
                            )
                            .fill(ACCENT_CYAN)
                            .stroke(Stroke::new(1.0, Color32::from_rgb(125, 224, 255)))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(152.0, 32.0));
                            let resp = ui.add(btn).on_hover_text(hover_notes);
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                            }
                            if resp.clicked() {
                                *trigger_update_install = Some(release.clone());
                            }
                            ui.add_space(4.0);
                            if let Some(err) = error {
                                ui.label(
                                    RichText::new(err)
                                        .font(FontId::proportional(11.4))
                                        .color(ACCENT_ROSE),
                                );
                            } else {
                                let ready_txt = if size_lbl.is_empty() {
                                    format!("v{} ready to install", release.version)
                                } else {
                                    format!("v{} ready · {size_lbl}", release.version)
                                };
                                ui.label(
                                    RichText::new(ready_txt)
                                        .font(font_tabular(11.4))
                                        .color(ACCENT_EMERALD),
                                );
                            }
                        });
                    }
                    UpdaterUiState::Staging {
                        release,
                        fraction,
                        status,
                        ..
                    } => {
                        ui.horizontal_wrapped(|ui| {
                            let btn = egui::Button::new(
                                RichText::new(format!("Downloading v{}...", release.version))
                                    .font(font_semibold(12.0))
                                    .color(TEXT_MUTED),
                            )
                            .fill(Color32::from_rgb(17, 17, 19))
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(146.0, 32.0));
                            ui.add_enabled(false, btn);
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(status)
                                    .font(font_tabular(11.4))
                                    .color(ACCENT_CYAN),
                            );
                        });
                        ui.add_space(8.0);
                        ui.add(
                            egui::ProgressBar::new(fraction.clamp(0.0, 1.0))
                                .desired_height(6.0)
                                .fill(ACCENT_CYAN)
                                .animate(true),
                        );
                    }
                    UpdaterUiState::Staged { staged, error } => {
                        ui.horizontal_wrapped(|ui| {
                            let btn = egui::Button::new(
                                RichText::new(format!("Restart Now (v{})", staged.version))
                                    .font(font_semibold(12.0))
                                    .color(Color32::from_rgb(9, 9, 11)),
                            )
                            .fill(ACCENT_EMERALD)
                            .stroke(Stroke::new(1.0, Color32::from_rgb(110, 231, 183)))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(158.0, 32.0));
                            let resp = ui.add(btn);
                            if resp.hovered() {
                                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                            }
                            if resp.clicked() {
                                *trigger_apply_staged = Some(staged.clone());
                            }
                            ui.add_space(4.0);
                            if let Some(err) = error {
                                ui.label(
                                    RichText::new(err)
                                        .font(FontId::proportional(11.4))
                                        .color(ACCENT_ROSE),
                                );
                            } else {
                                ui.label(
                                    RichText::new(format!(
                                        "v{} staged — applies on exit",
                                        staged.version
                                    ))
                                    .font(FontId::proportional(11.4))
                                    .color(ACCENT_EMERALD),
                                );
                            }
                        });
                    }
                    UpdaterUiState::ApplyingStaged { staged, .. } => {
                        ui.horizontal_wrapped(|ui| {
                            let btn = egui::Button::new(
                                RichText::new("Restarting...")
                                    .font(font_semibold(12.0))
                                    .color(Color32::from_rgb(9, 9, 11)),
                            )
                            .fill(ACCENT_EMERALD.linear_multiply(0.8))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(146.0, 32.0));
                            ui.add_enabled(false, btn);
                            ui.add_space(4.0);
                            ui.spinner();
                            ui.label(
                                RichText::new(format!("Applying v{}...", staged.version))
                                    .font(FontId::proportional(11.4))
                                    .color(ACCENT_EMERALD),
                            );
                        });
                    }
                    UpdaterUiState::Installing {
                        fraction, status, ..
                    } => {
                        ui.horizontal_wrapped(|ui| {
                            let btn = egui::Button::new(
                                RichText::new("Updating...")
                                    .font(font_semibold(12.0))
                                    .color(Color32::from_rgb(9, 9, 11)),
                            )
                            .fill(ACCENT_CYAN.linear_multiply(0.8))
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(146.0, 32.0));
                            ui.add_enabled(false, btn);
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(status)
                                    .font(font_tabular(11.4))
                                    .color(ACCENT_CYAN),
                            );
                        });
                        ui.add_space(8.0);
                        ui.add(
                            egui::ProgressBar::new(fraction.clamp(0.0, 1.0))
                                .desired_height(6.0)
                                .fill(ACCENT_CYAN)
                                .animate(true),
                        );
                    }
                }
                let natural_h = ui.min_rect().height();
                ui.expand_to_include_y(ui.min_rect().top() + min_inner_h);
                natural_h
            });
        (frame_out.response.rect, frame_out.inner)
    }

    /// Renders the `System & Startup` card at exactly `card_w` (outer) width and returns
    /// `(card_rect, natural_inner_content_height)`.
    fn render_settings_system_card(
        &mut self,
        ui: &mut egui::Ui,
        card_w: f32,
        min_inner_h: f32,
        dirty: &mut bool,
    ) -> (Rect, f32) {
        let frame_out = Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                let inner_w = (card_w - 34.0).max(0.0);
                ui.set_width(inner_w);
                ui.label(
                    RichText::new("System & Startup")
                        .font(font_semibold(15.0))
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(10.0);

                let mut startup_enabled = self.start_with_windows;
                if animated_toggle_row(
                    ui,
                    "toggle_start_windows",
                    &mut startup_enabled,
                    "Start with Windows",
                    "Launch quietly in the system tray on sign-in",
                ) {
                    self.start_with_windows = startup_enabled;
                    self.mutation_seq = self.mutation_seq.wrapping_add(1);
                    let _ = self.ipc_tx.send(UiIpcCmd::SetStartWithWindows {
                        seq: self.mutation_seq,
                        enabled: startup_enabled,
                    });
                }

                ui.add_space(8.0);
                if animated_toggle_row(
                    ui,
                    "toggle_mouse_reactive",
                    &mut self.local_config.mouse_reactive,
                    "Mouse Reactivity",
                    "Move the view with the pointer in supported scenes",
                ) {
                    *dirty = true;
                }

                ui.add_space(8.0);
                if animated_toggle_row(
                    ui,
                    "toggle_sync_static_wallpaper",
                    &mut self.local_config.sync_static_wallpaper,
                    "Sync Static Boot Frame",
                    "Use a still frame of your wallpaper at sign-in and unlock",
                ) {
                    *dirty = true;
                }
                ui.add_space(8.0);
                let sync_busy = self.static_sync_in_flight;
                let sync_lbl = if sync_busy {
                    "Syncing Static Frame..."
                } else {
                    "Sync Static Frame Now"
                };
                ui.horizontal(|ui| {
                    ui.add_space(48.0 + ui.spacing().item_spacing.x);
                    let sync_btn = egui::Button::new(
                        RichText::new(sync_lbl)
                            .font(font_semibold(11.8))
                            .color(if sync_busy { TEXT_MUTED } else { TEXT_PRIMARY }),
                    )
                    .fill(BG_CARD_HOVER)
                    .stroke(Stroke::new(
                        1.0,
                        if sync_busy {
                            BORDER_PANEL
                        } else {
                            BORDER_SUBTLE
                        },
                    ))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(164.0, 30.0));
                    let resp = ui
                        .add_enabled(!sync_busy, sync_btn)
                        .on_hover_text("Render current active wallpaper frame to static_sync.png and apply via Windows wallpaper API");
                    if !sync_busy && resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if resp.clicked() {
                        let active_id = self.current_active_wallpaper_id();
                        let active_name = self.wallpaper_display_name(&active_id);
                        self.trigger_static_sync_ipc(Some(active_id), active_name);
                    }
                });
                let natural_h = ui.min_rect().height();
                ui.expand_to_include_y(ui.min_rect().top() + min_inner_h);
                natural_h
            });
        (frame_out.response.rect, frame_out.inner)
    }

    fn render_settings_header(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Settings")
                .font(FontId::proportional(19.0))
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.label(
            RichText::new(
                "Manage startup, playback, automatic pauses and storage.",
            )
            .font(FontId::proportional(12.0))
            .color(TEXT_MUTED),
        );
        ui.add_space(8.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
            for (sec, lbl) in [
                (SettingsSection::General, "General"),
                (SettingsSection::Performance, "Performance"),
                (SettingsSection::PauseRules, "Pause Rules"),
                (SettingsSection::Schedule, "Schedule"),
                (SettingsSection::Hotkeys, "Hotkeys"),
                (SettingsSection::DownloadsStorage, if ui.available_width() < 630.0 { "Storage" } else { "Downloads & Storage" }),
            ] {
                // Highlight persists on the last-clicked section (the one-shot scroll target
                // below is consumed every frame, so it can't drive the highlight itself).
                if compact_segment_pill(
                    ui,
                    ("settings_jump", lbl),
                    lbl,
                    self.settings_jump_highlight == sec,
                )
                .clicked()
                {
                    self.settings_jump_target = Some(sec);
                    self.settings_jump_highlight = sec;
                }
            }
        });
        ui.add_space(10.0);
    }

    fn render_settings_stage(&mut self, ui: &mut egui::Ui) {
        let pending_jump = self.settings_jump_target.take();
        if pending_jump == Some(SettingsSection::General) {
            ui.scroll_to_cursor(Some(Align::TOP));
        }

        let mut dirty = false;
        let mut trigger_update_check = false;
        let mut trigger_update_install: Option<ReleaseInfo> = None;
        let mut trigger_apply_staged: Option<StagedUpdate> = None;

        // Top row: `Updates` + `System & Startup` sit side-by-side ONLY on wide stages
        // (>= SETTINGS_BENTO_MIN_STAGE_W, i.e. maximized) and stack vertically otherwise.
        // Each card is placed inside its own explicit top-down column via
        // `allocate_ui_with_layout`: rendering a card straight into `ui.horizontal_top` made
        // its contents inherit the row's left-to-right layout, which squeezed `Auto-Update`
        // to 1 character per line (600+ px tall card) and pushed `System & Startup` off the
        // right edge at 1180x740.
        let stage_avail = ui.available_width();
        self.last_settings_card_rects.clear();
        MIN_TOGGLE_TEXT_W.with(|c| c.set(f32::INFINITY));
        if stage_avail >= SETTINGS_BENTO_MIN_STAGE_W {
            let gap = 12.0;
            let col_w = ((stage_avail - gap - 4.0) * 0.5).floor();
            // Equalize both card heights using last frame's natural content heights.
            let min_inner_h = self.settings_bento_inner_h;
            let mut natural_max: f32 = 0.0;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                let (r_upd, n_upd) = ui
                    .allocate_ui_with_layout(
                        Vec2::new(col_w, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            self.render_settings_updates_card(
                                ui,
                                col_w,
                                min_inner_h,
                                &mut dirty,
                                &mut trigger_update_check,
                                &mut trigger_update_install,
                                &mut trigger_apply_staged,
                            )
                        },
                    )
                    .inner;
                let (r_sys, n_sys) = ui
                    .allocate_ui_with_layout(
                        Vec2::new(col_w, 0.0),
                        Layout::top_down(Align::Min),
                        |ui| self.render_settings_system_card(ui, col_w, min_inner_h, &mut dirty),
                    )
                    .inner;
                natural_max = n_upd.max(n_sys);
                self.last_settings_card_rects.push(("Updates", r_upd, col_w));
                self.last_settings_card_rects
                    .push(("System & Startup", r_sys, col_w));
            });
            if (natural_max - self.settings_bento_inner_h).abs() > 0.5 {
                self.settings_bento_inner_h = natural_max;
                ui.ctx().request_repaint();
            }
        } else {
            self.settings_bento_inner_h = 0.0;
            let full_w = (stage_avail - 4.0).max(0.0);
            let (r_upd, _) = self.render_settings_updates_card(
                ui,
                full_w,
                0.0,
                &mut dirty,
                &mut trigger_update_check,
                &mut trigger_update_install,
                &mut trigger_apply_staged,
            );
            ui.add_space(12.0);
            let (r_sys, _) = self.render_settings_system_card(ui, full_w, 0.0, &mut dirty);
            self.last_settings_card_rects.push(("Updates", r_upd, full_w));
            self.last_settings_card_rects
                .push(("System & Startup", r_sys, full_w));
        }

        if trigger_update_check {
            self.start_update_check(ui.ctx(), false);
        } else if let Some(rel) = trigger_update_install {
            self.start_update_install(ui.ctx(), rel);
        } else if let Some(staged) = trigger_apply_staged {
            self.start_apply_staged_and_relaunch(ui.ctx(), staged);
        }

        ui.add_space(12.0);

        // Card 1: Performance & FPS Cap
        let perf_frame = Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 4.0).max(0.0));
                ui.label(
                    RichText::new("Performance & FPS Cap")
                        .font(font_semibold(15.0))
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(10.0);

                dirty |= self.transition_control(ui);
                ui.add_space(5.);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Preset:").color(TEXT_MUTED).size(12.0));
                    for (cap, lbl) in [
                        (30, "30 FPS"),
                        (60, "60 FPS"),
                        (120, "120 FPS"),
                        (144, "144 FPS"),
                        (0, "Unlimited"),
                    ] {
                        if animated_pill(
                            ui,
                            ("fps_cap_pill", cap),
                            lbl,
                            self.local_config.fps_cap == cap,
                            true,
                            ACCENT_CYAN,
                        )
                        .clicked()
                        {
                            self.local_config.fps_cap = cap;
                            dirty = true;
                        }
                    }
                });

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Custom FPS Cap")
                            .font(font_semibold(12.0))
                            .color(TEXT_SECONDARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let fps_lbl = if self.local_config.fps_cap == 0 {
                            "Unlimited".to_string()
                        } else {
                            format!("{} FPS", self.local_config.fps_cap)
                        };
                        ui.label(
                            RichText::new(fps_lbl)
                                .font(font_tabular(11.6))
                                .color(ACCENT_CYAN),
                        );
                    });
                });
                ui.add_space(2.0);
                let mut fps_val = if self.local_config.fps_cap == 0 {
                    MAX_FPS_CAP as f32
                } else {
                    self.local_config.fps_cap as f32
                };
                let fps_resp = studio_slider(
                    ui,
                    "settings_fps_cap",
                    &mut fps_val,
                    MIN_FPS_CAP as f32,
                    MAX_FPS_CAP as f32,
                    Some(1.0),
                    Some(60.0),
                    ACCENT_INDIGO,
                    ACCENT_CYAN,
                );
                if fps_resp.changed {
                    let raw = fps_val.round() as u32;
                    self.local_config.fps_cap = sanitize_fps_cap(raw.max(MIN_FPS_CAP));
                    self.schedule_live_config_push(false);
                }
                if fps_resp.drag_stopped {
                    dirty = true;
                }

                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Default Video Fit:")
                            .color(TEXT_MUTED)
                            .size(12.0),
                    );
                    for mode in [VideoScaling::Fill, VideoScaling::Fit, VideoScaling::Stretch] {
                        if animated_pill(
                            ui,
                            ("settings_scaling", mode.as_u32()),
                            mode.label(),
                            self.local_config.video_scaling == mode,
                            true,
                            ACCENT_INDIGO,
                        )
                        .clicked()
                        {
                            self.local_config.video_scaling = mode;
                            dirty = true;
                        }
                    }
                });
            });
        if pending_jump == Some(SettingsSection::Performance) {
            perf_frame.response.scroll_to_me(Some(Align::TOP));
        }
        self.last_settings_card_rects
            .push(("Performance & FPS Cap", perf_frame.response.rect, stage_avail));

        ui.add_space(12.0);

        // Card 2: Smart Auto-Pause Rules (Fullscreen / Maximized / Battery / Always Run)
        let pause_frame = Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 4.0).max(0.0));
                ui.label(
                    RichText::new("Smart Auto-Pause Rules")
                        .font(font_semibold(15.0))
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Choose when covered displays stop rendering. Visible displays can keep playing.",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                ui.horizontal_wrapped(|ui| {
                    for mode in [
                        PauseMode::Fullscreen,
                        PauseMode::Maximized,
                        PauseMode::AlwaysRun,
                    ] {
                        if animated_pill(
                            ui,
                            ("settings_pause_mode", mode.label()),
                            mode.label(),
                            self.local_config.pause_mode == mode,
                            true,
                            ACCENT_CYAN,
                        )
                        .clicked()
                            && self.local_config.pause_mode != mode
                        {
                            self.local_config.pause_mode = mode;
                            self.dirty_pause_mode = true;
                            dirty = true;
                        }
                    }
                });

                ui.add_space(14.0);
                if self.local_config.pause_mode != PauseMode::AlwaysRun {
                    if animated_toggle_row(
                        ui,
                        "toggle_keep_other_displays",
                        &mut self.local_config.keep_other_displays_running,
                        "Keep other displays playing",
                        "On: only the covered display pauses. Off: one covered display pauses them all",
                    ) {
                        self.dirty_keep_other_displays = true;
                        dirty = true;
                    }
                    ui.add_space(10.0);
                }
                if animated_toggle_row(
                    ui,
                    "toggle_battery_pause",
                    &mut self.local_config.pause_on_battery,
                    "Pause automatically when on Battery / Power Saver",
                    "Halts GPU rendering on unplugged laptops or when Windows Energy Saver is active",
                ) {
                    dirty = true;
                }

                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    use crate::config::GpuPreference;
                    ui.label("GPU mode");
                    for (mode, label) in [
                        (GpuPreference::Auto, "Auto"),
                        (GpuPreference::LowPower, "Low power"),
                        (GpuPreference::HighPerformance, "High performance"),
                    ] {
                        if animated_pill(ui, ("gpu_mode", label), label,
                            self.local_config.gpu_preference == mode, true, ACCENT_CYAN).clicked()
                        {
                            self.local_config.gpu_preference = mode;
                            dirty = true;
                        }
                    }
                });
                ui.add_space(10.0);
                dirty |= animated_toggle_row(
                    ui, "oled_pixel_shift", &mut self.local_config.oled_pixel_shift,
                    "OLED pixel shift",
                    "Move the clock and system monitor one pixel every three minutes",
                );
                ui.add_space(8.0);
                if animated_toggle_row(
                    ui,
                    "oled_idle_toggle",
                    &mut self.local_config.oled_idle.enabled,
                    "OLED Idle Auto-Dim / Pure Black",
                    "Smoothly fade displays after keyboard/mouse inactivity and wake instantly on input",
                ) {
                    dirty = true;
                }
                if self.local_config.oled_idle.enabled {
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                        ui.label(RichText::new("Idle timeout:").color(TEXT_MUTED).size(11.6));
                        for mins in [5u16, 10, 15, 30] {
                            if animated_pill(
                                ui,
                                ("oled_idle_mins", mins),
                                &format!("{mins}m"),
                                self.local_config.oled_idle.timeout_mins == mins,
                                true,
                                ACCENT_CYAN,
                            )
                            .clicked()
                            {
                                self.local_config.oled_idle.timeout_mins = mins;
                                dirty = true;
                            }
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                        ui.label(RichText::new("Idle action:").color(TEXT_MUTED).size(11.6));
                        for act in [OledIdleAction::Dim, OledIdleAction::PureBlack] {
                            if animated_pill(
                                ui,
                                ("oled_idle_act", act.label()),
                                act.label(),
                                self.local_config.oled_idle.action == act,
                                true,
                                ACCENT_INDIGO,
                            )
                            .clicked()
                            {
                                self.local_config.oled_idle.action = act;
                                dirty = true;
                            }
                        }
                    });
                }

                ui.add_space(10.0);
                if animated_toggle_row(
                    ui,
                    "smart_focus_blur_toggle",
                    &mut self.local_config.focus_blur.enabled,
                    "Smart Focus Blur / Dim",
                    "Subtly blur or dim wallpapers when an app window is open on that display, restoring clarity when clear",
                ) {
                    dirty = true;
                }
                if self.local_config.focus_blur.enabled {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Focus blur")
                                .font(font_semibold(11.4))
                                .color(TEXT_SECONDARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{} px", self.local_config.focus_blur.blur_strength))
                                    .font(font_tabular(11.2))
                                    .color(ACCENT_CYAN),
                            );
                        });
                    });
                    let mut fb_blur = f32::from(self.local_config.focus_blur.blur_strength);
                    let fb_blur_resp = studio_slider(
                        ui,
                        "settings_focus_blur_px",
                        &mut fb_blur,
                        0.0,
                        10.0,
                        Some(1.0),
                        Some(4.0),
                        ACCENT_INDIGO,
                        ACCENT_CYAN,
                    );
                    if fb_blur_resp.changed {
                        self.local_config.focus_blur.blur_strength = fb_blur.round().clamp(0.0, 10.0) as u8;
                        self.schedule_live_config_push(false);
                    }
                    if fb_blur_resp.drag_stopped {
                        dirty = true;
                    }

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Focus dimming")
                                .font(font_semibold(11.4))
                                .color(TEXT_SECONDARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new(format!("{}%", self.local_config.focus_blur.dim_percent))
                                    .font(font_tabular(11.2))
                                    .color(ACCENT_CYAN),
                            );
                        });
                    });
                    let mut fb_dim = f32::from(self.local_config.focus_blur.dim_percent);
                    let fb_dim_resp = studio_slider(
                        ui,
                        "settings_focus_dim_pct",
                        &mut fb_dim,
                        0.0,
                        60.0,
                        Some(5.0),
                        Some(20.0),
                        ACCENT_INDIGO,
                        ACCENT_CYAN,
                    );
                    if fb_dim_resp.changed {
                        self.local_config.focus_blur.dim_percent = fb_dim.round().clamp(0.0, 60.0) as u8;
                        self.schedule_live_config_push(false);
                    }
                    if fb_dim_resp.drag_stopped {
                        dirty = true;
                    }
                }
                ui.add_space(8.0);
                ui.weak("Playback always pauses when Windows locks or the display turns off.");

                // Per-App Rules (`pause_apps` / `never_pause_apps`) — previously persisted in
                // config.toml and honored by the daemon, but had no UI to manage them.
                ui.add_space(14.0);
                let (line_rect, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter()
                    .rect_filled(line_rect, CornerRadius::ZERO, BORDER_SUBTLE);
                ui.add_space(12.0);
                ui.label(
                    RichText::new("Per-App Rules")
                        .font(font_semibold(13.0))
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Pause for a visible app, even in a window, or exclude it from automatic pausing. Window titles match any part of the title (at least 3 characters).",
                        )
                        .font(FontId::proportional(11.2))
                        .color(TEXT_MUTED),
                    )
                    .wrap(),
                );
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.app_rule_title, false, "Process name");
                    ui.selectable_value(&mut self.app_rule_title, true, "Window title");
                });
                let mut add_rule_to_pause: Option<bool> = None;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    let input_w = (ui.available_width() - 248.0).clamp(150.0, 340.0);
                    let resp = ui.add_sized([input_w, 28.0],
                        egui::TextEdit::singleline(&mut self.app_rule_input)
                            .id_salt("settings_app_rule_input")
                            .hint_text(if self.app_rule_title { "e.g. Project: Night Sky" } else { "e.g. blender.exe" })
                            .desired_width(input_w),
                    ).on_hover_text("Press Enter to add to Always Pause");
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
                        && !self.app_rule_input.trim().is_empty()
                    {
                        add_rule_to_pause = Some(true);
                    }
                    let has_text = !self.app_rule_input.trim().is_empty();
                    for (to_pause, lbl, tip) in [
                        (true, "+ Always Pause", "Pause the wallpaper whenever this app is open"),
                        (false, "+ Never Pause", "Keep the wallpaper running even when this app is fullscreen"),
                    ] {
                        let btn = egui::Button::new(
                            RichText::new(lbl)
                                .font(font_semibold(11.4))
                                .color(if has_text { TEXT_PRIMARY } else { TEXT_MUTED }),
                        )
                        .fill(BG_CARD_HOVER)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(118.0, 28.0));
                        if ui.add_enabled(has_text, btn).on_hover_text(tip).clicked() {
                            add_rule_to_pause = Some(to_pause);
                        }
                    }
                });
                if let Some(to_pause) = add_rule_to_pause {
                    let rule = if self.app_rule_title {
                        format!("title:{}", self.app_rule_input.trim())
                    } else {
                        self.app_rule_input.clone()
                    };
                    match crate::config::normalize_app_rule_name(&rule) {
                        Some(norm) => {
                            let cfg = &mut self.local_config;
                            let (target, other) = if to_pause {
                                (&mut cfg.pause_apps, &mut cfg.never_pause_apps)
                            } else {
                                (&mut cfg.never_pause_apps, &mut cfg.pause_apps)
                            };
                            match move_app_rule(target, other, &norm) {
                                Ok(changed) => {
                                    dirty |= changed;
                                    if !changed {
                                        self.toasts.push(ToastKind::Info, "Rule already listed");
                                    }
                                    self.app_rule_input.clear();
                                }
                                Err(()) => self.toasts.push(
                                    ToastKind::Error,
                                    format!("Rule list is full ({MAX_APP_RULES} apps)"),
                                ),
                            }
                        }
                        None => {
                            self.toasts.push(
                                ToastKind::Error,
                                if self.app_rule_title { "Enter 3 to 120 characters from the window title" } else { "Enter a valid process name such as blender.exe" },
                            );
                        }
                    }
                }
                ui.add_space(8.0);
                if let Some(idx) = app_rule_chip_row(
                    ui,
                    "pause_app_chip",
                    "Always pause:",
                    &self.local_config.pause_apps,
                    ACCENT_ROSE,
                ) && idx < self.local_config.pause_apps.len()
                {
                    self.local_config.pause_apps.remove(idx);
                    dirty = true;
                }
                ui.add_space(4.0);
                if let Some(idx) = app_rule_chip_row(
                    ui,
                    "never_pause_app_chip",
                    "Never pause:",
                    &self.local_config.never_pause_apps,
                    ACCENT_EMERALD,
                ) && idx < self.local_config.never_pause_apps.len()
                {
                    self.local_config.never_pause_apps.remove(idx);
                    dirty = true;
                }
            });
        self.last_settings_card_rects
            .push(("Smart Auto-Pause Rules", pause_frame.response.rect, stage_avail));

        ui.add_space(12.0);

        self.automation_cards(ui, pending_jump);
        ui.add_space(12.0);

        // Card 3: Smart Playlists & Auto-Cycle (named playlists, shuffle, startup rotation)
        let playlist_frame = Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 4.0).max(0.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Smart Playlists & Auto-Cycle")
                            .font(font_semibold(15.0))
                            .color(TEXT_PRIMARY),
                    );
                    if self.local_config.playlist_interval_mins > 0 && !self.local_config.schedule.enabled {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let badge = if self.local_config.playlist_interval_mins >= 1440 {
                                "Daily".to_string()
                            } else if self.local_config.playlist_interval_mins == 60 {
                                "Every 1h".to_string()
                            } else {
                                format!("Every {}m", self.local_config.playlist_interval_mins)
                            };
                            Frame::new()
                                .fill(Color32::from_rgba_unmultiplied(16, 185, 129, 24))
                                .corner_radius(CornerRadius::same(10))
                                .stroke(Stroke::new(
                                    0.9,
                                    Color32::from_rgba_unmultiplied(16, 185, 129, 100),
                                ))
                                .inner_margin(Margin::symmetric(8, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(badge)
                                            .font(font_tabular(10.5))
                                            .color(ACCENT_EMERALD),
                                    );
                                });
                        });
                    }
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        if self.local_config.schedule.enabled {
                            "On hold for Day / Night. Turn off the schedule to resume playlist rotation."
                        } else {
                            "Rotate wallpapers smoothly across Favorites, My Wallpapers, or custom Smart Playlists while respecting Auto-Pause."
                        },
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Interval:").color(TEXT_MUTED).size(12.0));
                    for (mins, lbl) in [
                        (0u32, "Off"),
                        (15, "15m"),
                        (30, "30m"),
                        (60, "1h"),
                        (1440, "Daily"),
                    ] {
                        if animated_pill(
                            ui,
                            ("playlist_interval", mins),
                            lbl,
                            self.local_config.playlist_interval_mins == mins,
                            true,
                            ACCENT_EMERALD,
                        )
                        .clicked()
                        {
                            self.local_config.playlist_interval_mins = mins;
                            dirty = true;
                        }
                    }
                });

                ui.add_space(8.0);
                dirty |= animated_toggle_row(
                    ui,
                    "playlist_shuffle_toggle",
                    &mut self.local_config.playlist_shuffle,
                    "Auto-Shuffle",
                    "Pick a non-repeating random wallpaper on each rotation",
                );
                ui.add_space(6.0);
                dirty |= animated_toggle_row(
                    ui,
                    "playlist_startup_toggle",
                    &mut self.local_config.playlist_on_startup,
                    "Rotate on Startup",
                    "Automatically switch to the next playlist wallpaper when OurWallpaper launches",
                );

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("Active Pool:").color(TEXT_MUTED).size(12.0));
                    for src in [
                        PlaylistSource::FavoritesOrMyWallpapers,
                        PlaylistSource::MyWallpapers,
                    ] {
                        let sel = self.local_config.active_playlist_id.is_none()
                            && self.local_config.playlist_source == src;
                        if animated_pill(
                            ui,
                            ("playlist_src", src.label()),
                            src.label(),
                            sel,
                            true,
                            ACCENT_INDIGO,
                        )
                        .clicked()
                        {
                            self.local_config.active_playlist_id = None;
                            self.local_config.playlist_source = src;
                            dirty = true;
                        }
                    }
                    let mut select_pl: Option<String> = None;
                    for pl in &self.local_config.playlists {
                        let sel = self.local_config.active_playlist_id.as_deref()
                            == Some(pl.id.as_str());
                        let lbl = format!("{} ({})", pl.name, pl.wallpaper_ids.len());
                        if animated_pill(
                            ui,
                            ("named_pl_pill", &pl.id),
                            &lbl,
                            sel,
                            true,
                            ACCENT_CYAN,
                        )
                        .clicked()
                        {
                            select_pl = Some(pl.id.clone());
                        }
                    }
                    if let Some(pid) = select_pl {
                        self.local_config.active_playlist_id = Some(pid);
                        dirty = true;
                    }
                });

                // Create / edit named Smart Playlists inline
                ui.add_space(10.0);
                inspector_divider(ui);
                ui.add_space(8.0);
                let mut create_pl = false;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    let input_w = (ui.available_width() - 144.0).clamp(130.0, 280.0);
                    let resp = ui.add_sized(
                        [input_w, 28.0],
                        egui::TextEdit::singleline(&mut self.playlist_name_input)
                            .id_salt("settings_new_playlist_name")
                            .hint_text("New playlist name (e.g. Chill Night)")
                            .desired_width(input_w),
                    );
                    let can_create = !self.playlist_name_input.trim().is_empty()
                        && self.local_config.playlists.len() < MAX_PLAYLISTS;
                    if can_create
                        && resp.lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                    {
                        create_pl = true;
                    }
                    let btn = egui::Button::new(
                        RichText::new("+ Create Playlist")
                            .font(font_semibold(11.4))
                            .color(if can_create { TEXT_PRIMARY } else { TEXT_MUTED }),
                    )
                    .fill(BG_CARD_HOVER)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(124.0, 28.0));
                    if ui.add_enabled(can_create, btn).clicked() {
                        create_pl = true;
                    }
                });
                if create_pl {
                    let clean_name: String = self
                        .playlist_name_input
                        .chars()
                        .filter(|c| !c.is_control())
                        .collect::<String>()
                        .trim()
                        .chars()
                        .take(48)
                        .collect();
                    if !clean_name.is_empty() {
                        let base_id = format!(
                            "pl_{}",
                            clean_name
                                .to_ascii_lowercase()
                                .chars()
                                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                                .collect::<String>()
                        );
                        let mut id = base_id.clone();
                        let mut n = 2u32;
                        while self.local_config.playlists.iter().any(|p| p.id == id) {
                            id = format!("{base_id}_{n}");
                            n += 1;
                        }
                        self.local_config.playlists.push(NamedPlaylist {
                            id: id.clone(),
                            name: clean_name,
                            wallpaper_ids: Vec::new(),
                        });
                        self.local_config.active_playlist_id = Some(id);
                        self.playlist_name_input.clear();
                        dirty = true;
                    }
                }

                // Manage items in the currently selected named playlist
                if let Some(active_pl_id) = self.local_config.active_playlist_id.clone()
                    && let Some(pl_idx) = self
                        .local_config
                        .playlists
                        .iter()
                        .position(|p| p.id == active_pl_id)
                {
                    ui.add_space(8.0);
                    let mut delete_pl = false;
                    let pl_name = self.local_config.playlists[pl_idx].name.clone();
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!("Wallpapers in '{pl_name}':"))
                                .font(font_semibold(11.6))
                                .color(TEXT_SECONDARY),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Delete Playlist")
                                            .font(font_semibold(10.8))
                                            .color(ACCENT_ROSE),
                                    )
                                    .fill(Color32::from_rgba_unmultiplied(244, 63, 94, 18))
                                    .stroke(Stroke::new(
                                        0.9,
                                        Color32::from_rgba_unmultiplied(244, 63, 94, 90),
                                    ))
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .clicked()
                            {
                                delete_pl = true;
                            }
                        });
                    });
                    if delete_pl {
                        self.local_config.playlists.remove(pl_idx);
                        self.local_config.active_playlist_id = None;
                        dirty = true;
                    } else {
                        ui.add_space(4.0);
                        let all_wps: Vec<(String, String)> = std::iter::once((
                            DEFAULT_WALLPAPER_ID.to_string(),
                            "Starfield Nebula".to_string(),
                        ))
                        .chain(
                            self.local_config
                                .custom_wallpapers
                                .iter()
                                .map(|w| (w.id.clone(), w.name.clone())),
                        )
                        .collect();
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(5.0, 5.0);
                            for (wid, wname) in all_wps {
                                let in_pl = self.local_config.playlists[pl_idx]
                                    .wallpaper_ids
                                    .iter()
                                    .any(|id| id == &wid);
                                let short: String = wname.chars().take(24).collect();
                                if animated_pill(
                                    ui,
                                    ("pl_member", &active_pl_id, &wid),
                                    &short,
                                    in_pl,
                                    true,
                                    ACCENT_CYAN,
                                )
                                .on_hover_text(&wname)
                                .clicked()
                                {
                                    let list = &mut self.local_config.playlists[pl_idx].wallpaper_ids;
                                    if let Some(pos) = list.iter().position(|id| id == &wid) {
                                        list.remove(pos);
                                    } else {
                                        list.push(wid);
                                    }
                                    dirty = true;
                                }
                            }
                        });
                    }
                }
            });
        self.last_settings_card_rects
            .push(("Auto-Cycle Playlist", playlist_frame.response.rect, stage_avail));
        if pending_jump == Some(SettingsSection::PauseRules) {
            pause_frame.response.scroll_to_me(Some(Align::TOP));
        }

        ui.add_space(12.0);

        // Card 4: Wallpaper Storage Folder with live storage stats
        let storage_frame = Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 4.0).max(0.0));
                let (vid_count, vid_bytes) = self.folder_stats;
                let stats_text = format!(
                    "{vid_count} {} · {} used",
                    if vid_count == 1 {
                        "wallpaper"
                    } else {
                        "wallpapers"
                    },
                    format_storage_bytes(vid_bytes)
                );

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Wallpaper Storage Folder")
                            .font(font_semibold(15.0))
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        Frame::new()
                            .fill(Color32::from_rgba_unmultiplied(129, 140, 248, 22))
                            .corner_radius(CornerRadius::same(12))
                            .stroke(Stroke::new(
                                1.0,
                                Color32::from_rgba_unmultiplied(129, 140, 248, 90),
                            ))
                            .inner_margin(Margin::symmetric(10, 3))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(stats_text)
                                        .font(font_semibold(11.2))
                                        .color(ACCENT_INDIGO),
                                );
                            });
                    });
                });

                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Videos, images and 3D scenes in this folder sync automatically into My Wallpapers.",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_MUTED),
                );
                ui.add_space(6.0);
                let active_dir = self.local_config.resolved_wallpapers_dir();
                let active_dir_str = if self.test_mode == UiTestMode::Stress {
                    r"C:\Wallpapers\Studio".to_owned()
                } else {
                    active_dir.display().to_string()
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(&active_dir_str)
                            .font(FontId::proportional(12.0))
                            .color(ACCENT_CYAN),
                    )
                    .wrap(),
                )
                .on_hover_text(&active_dir_str);
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    let folder_busy = self.pending_folder_pick_rx.is_some();
                    let change_btn = egui::Button::new(
                        RichText::new(if folder_busy {
                            "Choosing..."
                        } else {
                            "Change Folder..."
                        })
                        .font(font_semibold(11.8))
                        .color(if folder_busy { TEXT_MUTED } else { TEXT_PRIMARY }),
                    )
                    .fill(BG_CARD_HOVER)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(124.0, 30.0));
                    if ui.add_enabled(!folder_busy, change_btn).clicked() {
                        let (tx, rx) = mpsc::channel();
                        let ctx_clone = ui.ctx().clone();
                        let cur_dir = active_dir.clone();
                        let mut cfg_clone = self.local_config.clone();
                        self.pending_folder_pick_rx = Some(rx);
                        let _ = std::thread::Builder::new()
                            .name("ourwallpaper-folder-dialog".to_string())
                            .spawn(move || {
                                let res = rfd::FileDialog::new()
                                    .set_directory(&cur_dir)
                                    .pick_folder()
                                    .map(|folder| {
                                        cfg_clone.wallpapers_dir =
                                            Some(folder.to_string_lossy().to_string());
                                        let _ = cfg_clone.switch_wallpapers_dir(&cur_dir, &folder);
                                        let stats = cfg_clone.wallpapers_folder_stats();
                                        AsyncFolderSwitchOutcome {
                                            config: Box::new(cfg_clone),
                                            folder_stats: stats,
                                        }
                                    });
                                let _ = tx.send(res);
                                ctx_clone.request_repaint();
                            });
                    }

                    let open_btn = egui::Button::new(
                        RichText::new("Open Folder")
                            .font(font_semibold(11.8))
                            .color(TEXT_PRIMARY),
                    )
                    .fill(BG_CARD_HOVER)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(104.0, 30.0));
                    if ui.add(open_btn).clicked() {
                        open_folder_in_explorer(&active_dir);
                    }
                });

                ui.add_space(12.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new("Max Download Size:")
                            .color(TEXT_MUTED)
                            .size(12.0),
                    );
                    for (opt, lbl) in [
                        (Some(50u64), "50 MB"),
                        (Some(100), "100 MB"),
                        (Some(250), "250 MB"),
                        (Some(500), "500 MB"),
                        (None, "Unlimited"),
                    ] {
                        if animated_pill(
                            ui,
                            ("max_dl_size_pill", opt.unwrap_or(0)),
                            lbl,
                            self.local_config.max_download_size_mb == opt,
                            true,
                            ACCENT_CYAN,
                        )
                        .clicked()
                        {
                            self.local_config.max_download_size_mb = opt;
                            dirty = true;
                        }
                    }
                });

                // Download Speed Limit (`Unlimited` | `Auto 80%` | `5`..`50 MB/s`)
                ui.add_space(10.0);
                let mut trigger_auto_probe = false;
                let probe_busy = self.bandwidth_probe_rx.is_some();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    ui.label(
                        RichText::new("Download Speed Limit:")
                            .color(TEXT_MUTED)
                            .size(12.0),
                    );
                    let cur_kbps = self.local_config.download_speed_limit_kbps;
                    let is_auto = self.local_config.download_speed_auto_80 && cur_kbps > 0;

                    if animated_pill(
                        ui,
                        "settings_speed_unlimited",
                        "Unlimited",
                        cur_kbps == 0 && !probe_busy,
                        true,
                        ACCENT_CYAN,
                    )
                    .clicked()
                    {
                        self.local_config.download_speed_limit_kbps = 0;
                        self.local_config.download_speed_auto_80 = false;
                        self.bandwidth_probe_error = None;
                        dirty = true;
                    }

                    let auto_lbl = if probe_busy { "Measuring..." } else { "Auto 80%" };
                    let auto_resp = animated_pill(
                        ui,
                        "settings_speed_auto80",
                        auto_lbl,
                        is_auto || probe_busy,
                        !probe_busy,
                        ACCENT_CYAN,
                    )
                    .on_hover_text(
                        "Measures your line speed across 4 parallel streams (~2.5s) and caps downloads to 80% so browsing & gaming stay lag-free",
                    );
                    if !probe_busy && auto_resp.clicked() {
                        trigger_auto_probe = true;
                    }

                    for (kbps, lbl) in [
                        (5 * 1024u64, "5 MB/s"),
                        (15 * 1024, "15 MB/s"),
                        (25 * 1024, "25 MB/s"),
                        (50 * 1024, "50 MB/s"),
                    ] {
                        if animated_pill(
                            ui,
                            ("settings_speed_cap", kbps),
                            lbl,
                            !is_auto && !probe_busy && cur_kbps == kbps,
                            true,
                            ACCENT_CYAN,
                        )
                        .clicked()
                        {
                            self.local_config.download_speed_limit_kbps = kbps;
                            self.local_config.download_speed_auto_80 = false;
                            self.bandwidth_probe_error = None;
                            dirty = true;
                        }
                    }
                });
                if probe_busy {
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            RichText::new("Measuring multi-connection line speed (~2.5s)...")
                                .font(FontId::proportional(11.4))
                                .color(ACCENT_CYAN),
                        );
                    });
                } else if self.local_config.download_speed_auto_80
                    && self.local_config.download_speed_limit_kbps > 0
                {
                    ui.add_space(5.0);
                    let cap_txt =
                        format_speed_limit_kbps(self.local_config.download_speed_limit_kbps);
                    let summary = if let Some(mbps) = self.local_config.download_speed_measured_mbps
                    {
                        format!("Auto 80% · {cap_txt} (from {mbps} Mbps)")
                    } else {
                        format!("Auto 80% · {cap_txt}")
                    };
                    ui.label(
                        RichText::new(summary)
                            .font(font_tabular(11.4))
                            .color(ACCENT_EMERALD),
                    );
                } else if let Some(ref err) = self.bandwidth_probe_error {
                    ui.add_space(5.0);
                    ui.label(
                        RichText::new(err)
                            .font(FontId::proportional(11.4))
                            .color(ACCENT_ROSE),
                    );
                }
                if trigger_auto_probe {
                    self.start_bandwidth_probe(ui.ctx());
                }

                // Optional YouTube Browser Cookies (`Off` | `Edge` | `Chrome` | `Brave` | `Firefox`)
                ui.add_space(12.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                    ui.label(
                        RichText::new("YouTube Browser Cookies:")
                            .color(TEXT_MUTED)
                            .size(12.0),
                    );
                    for (val, lbl) in [
                        ("", "Off"),
                        ("edge", "Edge"),
                        ("chrome", "Chrome"),
                        ("brave", "Brave"),
                        ("firefox", "Firefox"),
                    ] {
                        let is_sel = self.local_config.youtube_cookies_browser.eq_ignore_ascii_case(val);
                        if animated_pill(
                            ui,
                            ("settings_yt_cookies", lbl),
                            lbl,
                            is_sel,
                            true,
                            ACCENT_INDIGO,
                        )
                        .clicked()
                            && !is_sel
                        {
                            self.local_config.youtube_cookies_browser = val.to_string();
                            set_active_youtube_cookies_browser(val);
                            dirty = true;
                        }
                    }
                });
                ui.add_space(3.0);
                ui.label(
                    RichText::new(
                        "Optional — uses signed-in browser cookies if YouTube triggers a bot-check on your IP or VPN.",
                    )
                    .font(FontId::proportional(11.0))
                    .color(TEXT_MUTED),
                );
            });
        if pending_jump == Some(SettingsSection::DownloadsStorage) {
            storage_frame.response.scroll_to_me(Some(Align::TOP));
        }
        self.last_settings_card_rects
            .push(("Wallpaper Storage Folder", storage_frame.response.rect, stage_avail));

        self.last_min_toggle_text_w = MIN_TOGGLE_TEXT_W.with(|c| c.get());
        if dirty {
            self.push_config_async();
        }
    }

    fn tick_smoke_test(&mut self, ctx: &egui::Context) {
        if self.test_mode == UiTestMode::Normal || self.smoke_done.load(Ordering::Relaxed) {
            return;
        }
        if self.test_mode == UiTestMode::Stress {
            self.tick_stress_test(ctx);
            return;
        }

        let elapsed = self.smoke_started.elapsed();
        if elapsed >= Duration::from_millis(400) {
            if let Some((hwnd, visible, left, top, right, bottom)) =
                inspect_window_by_title(panel_title(self.test_mode))
            {
                let width = right - left;
                let height = bottom - top;
                let vd = virtual_desktop_rect();
                let on_screen = right > vd.x
                    && left < vd.x + vd.width as i32
                    && bottom > vd.y
                    && top < vd.y + vd.height as i32;

                if let Ok(mut st) = self.smoke_state.lock() {
                    st.hwnd = hwnd;
                    st.rect = (left, top, right, bottom);
                    st.width = width;
                    st.height = height;
                    st.left_rect = self.last_left_rect;
                    st.center_rect = self.last_center_rect;
                    st.right_rect = self.last_right_rect;
                    st.init_ms = self.init_ms;
                    st.thumbs_loaded = BUILTIN_SHADERS
                        .iter()
                        .filter(|s| self.thumbnails.contains_key(s.id))
                        .count();

                    let panes_valid = st.left_rect.width() >= (LEFT_RAIL_W - 10.0)
                        && st.right_rect.width() >= (RIGHT_INSPECTOR_W - 10.0)
                        && st.center_rect.width() >= 500.0
                        && st.center_rect.left() >= st.left_rect.right() - 2.0
                        && st.center_rect.right() <= st.right_rect.left() + 2.0;

                    if visible && width >= 1100 && height >= 700 && on_screen && panes_valid {
                        st.verified = true;
                    } else if elapsed >= Duration::from_secs(2) {
                        st.error = Some(format!(
                            "3-pane UI check failed: visible={visible}, size={width}x{height}, on_screen={on_screen}, left={:?}, center={:?}, right={:?}",
                            st.left_rect, st.center_rect, st.right_rect
                        ));
                    }
                }
            } else if elapsed >= Duration::from_secs(2)
                && let Ok(mut st) = self.smoke_state.lock()
            {
                st.error =
                    Some("FindWindowW could not locate OurWallpaper Control Panel".to_string());
            }
        }

        if elapsed >= Duration::from_secs(2) {
            self.smoke_done.store(true, Ordering::SeqCst);
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    fn open_command_palette(&mut self) {
        self.hover_preview.cancel_nonblocking();
        self.command_palette_open = true;
        self.command_palette_query.clear();
        self.command_palette_selected = 0;
        self.command_palette_focus_requested = true;
    }

    fn render_command_palette(&mut self, ctx: &egui::Context) {
        if !self.command_palette_open {
            return;
        }

        #[derive(Clone)]
        enum PaletteExec {
            ApplyWallpaper(String),
            SwitchView(ActiveView),
            TogglePause,
            ToggleWidgets,
            NextWallpaper,
            Toggle4kOnly,
            OpenWallpapersFolder,
            ScanSteamFolders,
            ResetToDefault,
        }

        struct PaletteEntry {
            title: String,
            subtitle: String,
            category: &'static str,
            icon: StudioIcon,
            accent: Color32,
            keywords: String,
            exec: PaletteExec,
        }

        let mut all_entries: Vec<PaletteEntry> = Vec::new();
        for cw in &self.local_config.custom_wallpapers {
            let fav_kw = if self.local_config.is_favorite(&cw.id) {
                "favorite star"
            } else {
                ""
            };
            all_entries.push(PaletteEntry {
                title: cw.name.clone(),
                subtitle: cw
                    .verified_specs_badge()
                    .unwrap_or_else(|| cw.description.clone()),
                category: "WALLPAPER",
                icon: if self.local_config.is_favorite(&cw.id) {
                    StudioIcon::StarFilled
                } else {
                    StudioIcon::Play
                },
                accent: if self.local_config.is_favorite(&cw.id) {
                    STUDIO_AMBER
                } else {
                    ACCENT_CYAN
                },
                keywords: format!("apply wallpaper video 3d {fav_kw}"),
                exec: PaletteExec::ApplyWallpaper(cw.id.clone()),
            });
        }
        for sh in BUILTIN_SHADERS {
            all_entries.push(PaletteEntry {
                title: sh.name.to_string(),
                subtitle: sh.subtitle.to_string(),
                category: "WALLPAPER",
                icon: StudioIcon::Play,
                accent: ACCENT_INDIGO,
                keywords: "apply shader builtin default starfield".to_string(),
                exec: PaletteExec::ApplyWallpaper(sh.id.to_string()),
            });
        }
        for (lbl, sub, view, kw) in [
            ("Go to Library", "Browse installed wallpapers & Favorites (Ctrl+1)", ActiveView::Library, "library home collection"),
            ("Go to Discover", "Browse 4K live wallpapers online (Ctrl+2)", ActiveView::Discover, "discover browse 4k online"),
            ("Go to Add Wallpaper", "Import from URL, local file, or Steam (Ctrl+3)", ActiveView::AddWallpaper, "add import youtube steam url"),
            ("Go to Widgets · Clock & System Monitor", "Style, placement and text color (Ctrl+4)", ActiveView::Clock, "clock time date mond minimal digital overlay cpu gpu ram stats"),
            ("Go to Settings", "FPS cap, auto-pause, playlist & startup (Ctrl+5)", ActiveView::Settings, "settings preferences fps playlist"),
        ] {
            all_entries.push(PaletteEntry {
                title: lbl.to_string(),
                subtitle: sub.to_string(),
                category: "NAVIGATE",
                icon: StudioIcon::Monitor,
                accent: ACCENT_INDIGO,
                keywords: kw.to_string(),
                exec: PaletteExec::SwitchView(view),
            });
        }
        let is_paused = self
            .telemetry
            .as_ref()
            .is_some_and(|t| t.state == EngineRunState::Paused);
        all_entries.push(PaletteEntry {
            title: if is_paused {
                "Resume Wallpaper Engine".to_string()
            } else {
                "Pause Wallpaper Engine".to_string()
            },
            subtitle: "Toggle live GPU desktop rendering (Space)".to_string(),
            category: "ACTION",
            icon: if is_paused { StudioIcon::Play } else { StudioIcon::Pause },
            accent: if is_paused { ACCENT_EMERALD } else { STUDIO_AMBER },
            keywords: "pause resume stop play engine gpu space".to_string(),
            exec: PaletteExec::TogglePause,
        });
        all_entries.push(PaletteEntry {
            title: "Toggle Widgets".into(),
            subtitle: "Show or hide the clock and system monitor".into(),
            category: "ACTION",
            icon: StudioIcon::Play,
            accent: ACCENT_CYAN,
            keywords: "toggle widgets overlay show hide".into(),
            exec: PaletteExec::ToggleWidgets,
        });
        all_entries.push(PaletteEntry {
            title: "Next Wallpaper".to_string(),
            subtitle: "Cycle immediately to the next wallpaper".to_string(),
            category: "ACTION",
            icon: StudioIcon::Play,
            accent: ACCENT_CYAN,
            keywords: "next skip cycle rotate playlist".to_string(),
            exec: PaletteExec::NextWallpaper,
        });
        all_entries.push(PaletteEntry {
            title: if self.discover_quality.resolution.is_4k() {
                "Switch Discover to 1080p Mode".to_string()
            } else {
                "Switch Discover to 4K Mode".to_string()
            },
            subtitle: "Toggle strict 4K vs 1080p mode in Discover catalog".to_string(),
            category: "ACTION",
            icon: StudioIcon::Check,
            accent: ACCENT_INDIGO,
            keywords: "4k 1080p quality filter discover resolution".to_string(),
            exec: PaletteExec::Toggle4kOnly,
        });
        all_entries.push(PaletteEntry {
            title: "Open Wallpapers Folder".to_string(),
            subtitle: self
                .local_config
                .resolved_wallpapers_dir()
                .display()
                .to_string(),
            category: "ACTION",
            icon: StudioIcon::Folder,
            accent: ACCENT_CYAN,
            keywords: "open folder explorer directory storage".to_string(),
            exec: PaletteExec::OpenWallpapersFolder,
        });
        all_entries.push(PaletteEntry {
            title: "Scan Local Steam Folders".to_string(),
            subtitle: "Discover locally subscribed Steam Workshop wallpapers".to_string(),
            category: "ACTION",
            icon: StudioIcon::Download,
            accent: ACCENT_VIOLET,
            keywords: "steam workshop scan local import".to_string(),
            exec: PaletteExec::ScanSteamFolders,
        });
        all_entries.push(PaletteEntry {
            title: "Reset to Starfield Nebula".to_string(),
            subtitle: "Restore default built-in wallpaper across all displays".to_string(),
            category: "ACTION",
            icon: StudioIcon::Info,
            accent: ACCENT_EMERALD,
            keywords: "reset default fallback starfield nebula".to_string(),
            exec: PaletteExec::ResetToDefault,
        });

        let (move_down, move_up, exec_enter) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::Enter),
            )
        });
        let mut close_palette = false;
        let mut chosen_exec: Option<PaletteExec> = None;

        let screen = ctx.content_rect();
        let modal_w = 500.0f32.min((screen.width() - 48.0).max(300.0));
        let modal_x = screen.center().x - modal_w * 0.5;
        let modal_y = (screen.top() + screen.height() * 0.14).max(screen.top() + 28.0);

        egui::Area::new(egui::Id::unique("cmd_palette_backdrop"))
            .fixed_pos(screen.min)
            .order(egui::Order::Middle)
            .interactable(true)
            .show(ctx, |ui| {
                let (r, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                ui.painter().rect_filled(
                    r,
                    CornerRadius::ZERO,
                    Color32::from_rgba_unmultiplied(9, 9, 11, 178),
                );
                if resp.clicked() {
                    close_palette = true;
                }
            });

        egui::Area::new(egui::Id::unique("cmd_palette_modal"))
            .fixed_pos(pos2(modal_x, modal_y))
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(BG_CARD)
                    .corner_radius(CornerRadius::same(14))
                    .stroke(Stroke::new(
                        1.2,
                        control_edge(ACCENT_INDIGO),
                    ))
                    .inner_margin(Margin::same(12))
                    .show(ui, |ui| {
                        let reset_scroll = self.command_palette_focus_requested;
                        let mut query_changed = false;
                        let inner_w = modal_w - 24.0;
                        ui.set_width(inner_w);

                        Frame::new()
                            .fill(BG_INPUT)
                            .corner_radius(CornerRadius::same(10))
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .inner_margin(Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    let (mag_rect, _) =
                                        ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
                                    paint_search_icon(ui.painter(), mag_rect, ACCENT_CYAN);
                                    ui.add_space(4.0);
                                    let edit_w = (inner_w - 86.0).max(160.0);
                                    let edit_resp = ui.add(
                                        egui::TextEdit::singleline(&mut self.command_palette_query)
                                            .id_salt("studio_cmd_palette_input")
                                            .hint_text("Type a wallpaper name or command...")
                                            .frame(Frame::NONE)
                                            .desired_width(edit_w),
                                    );
                                    if edit_resp.changed() {
                                        query_changed = true;
                                        self.command_palette_selected = 0;
                                    }
                                    if self.command_palette_focus_requested {
                                        edit_resp.request_focus();
                                        self.command_palette_focus_requested = false;
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        Frame::new()
                                            .fill(Color32::from_rgb(24, 24, 28))
                                            .corner_radius(CornerRadius::same(5))
                                            .inner_margin(Margin::symmetric(6, 2))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new("ESC")
                                                        .font(font_tabular(9.2))
                                                        .color(TEXT_MUTED),
                                                );
                                            });
                                    });
                                });
                            });

                        ui.add_space(8.0);

                        // TextEdit consumes paste and text events in this pass. Rank afterwards
                        // so Enter cannot launch an action from the previous query.
                        let mut ranked: Vec<(i32, usize, PaletteEntry)> = all_entries
                            .into_iter()
                            .enumerate()
                            .filter_map(|(idx, e)| {
                                let score = fuzzy_score_command(
                                    &self.command_palette_query,
                                    &e.title,
                                    &e.subtitle,
                                    &e.keywords,
                                )?;
                                Some((score, idx, e))
                            })
                            .collect();
                        if !self.command_palette_query.trim().is_empty() {
                            ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
                        }
                        let result_count = ranked.len();
                        if result_count == 0 {
                            self.command_palette_selected = 0;
                        } else if self.command_palette_selected >= result_count {
                            self.command_palette_selected = result_count - 1;
                        }

                        if result_count > 0 {
                            if move_down {
                                self.command_palette_selected = (self.command_palette_selected + 1) % result_count;
                            } else if move_up {
                                self.command_palette_selected =
                                    (self.command_palette_selected + result_count - 1) % result_count;
                            }
                        }

                        if exec_enter && result_count > 0 {
                            chosen_exec = Some(ranked[self.command_palette_selected].2.exec.clone());
                        }
                        if ranked.is_empty() {
                            ui.add_space(16.0);
                            ui.vertical_centered(|ui| {
                                ui.label(
                                    RichText::new("No matching wallpapers or commands")
                                        .font(FontId::proportional(12.5))
                                        .color(TEXT_MUTED),
                                );
                            });
                            ui.add_space(16.0);
                        } else {
                            let pointer_moved =
                                ctx.input(|i| i.pointer.delta().length_sq() > 0.25);
                            studio_vertical_scroll(
                                ui,
                                "cmd_palette_results",
                                Some(palette_height(ui.spacing().item_spacing.y)),
                                6.0,
                                |ui| {
                                    let row_w = (ui.available_width() - 2.0).max(200.0);
                                    for (row_idx, (_, _, entry)) in ranked.iter().enumerate() {
                                        let is_sel = row_idx == self.command_palette_selected;
                                        let (row_rect, row_resp) = ui.allocate_exact_size(
                                            Vec2::new(row_w, 40.0),
                                            Sense::click(),
                                        );
                                        if is_sel && (move_down || move_up || query_changed || reset_scroll) {
                                            row_resp.scroll_to_me(None);
                                        }
                                        if row_resp.hovered() {
                                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                            if pointer_moved && !move_down && !move_up && !query_changed {
                                                self.command_palette_selected = row_idx;
                                            }
                                        }
                                        let fill = if is_sel {
                                            selected_surface(ACCENT_CYAN)
                                        } else {
                                            Color32::TRANSPARENT
                                        };
                                        ui.painter().rect_filled(
                                            row_rect,
                                            CornerRadius::same(8),
                                            fill,
                                        );
                                        if is_sel {
                                            ui.painter().rect_stroke(
                                                row_rect,
                                                CornerRadius::same(8),
                                                Stroke::new(
                                                    1.0,
                                                    Color32::from_rgba_unmultiplied(
                                                        125, 177, 242, 55,
                                                    ),
                                                ),
                                                StrokeKind::Inside,
                                            );
                                        }

                                        let ic_box = Rect::from_center_size(
                                            pos2(row_rect.left() + 20.0, row_rect.center().y),
                                            Vec2::splat(24.0),
                                        );
                                        ui.painter().rect_filled(
                                            ic_box,
                                            CornerRadius::same(6),
                                            Color32::from_rgba_unmultiplied(
                                                entry.accent.r(),
                                                entry.accent.g(),
                                                entry.accent.b(),
                                                28,
                                            ),
                                        );
                                        paint_studio_icon(
                                            ui.painter(),
                                            ic_box.shrink(5.5),
                                            entry.icon,
                                            entry.accent,
                                        );

                                        let cat_rect = Rect::from_center_size(
                                            pos2(row_rect.right() - 42.0, row_rect.center().y),
                                            Vec2::new(66.0, 18.0),
                                        );
                                        ui.painter().rect_filled(
                                            cat_rect,
                                            CornerRadius::same(5),
                                            Color32::from_rgb(21, 21, 24),
                                        );
                                        ui.painter().text(
                                            cat_rect.center(),
                                            Align2::CENTER_CENTER,
                                            entry.category,
                                            font_semibold(8.4),
                                            if is_sel { ACCENT_CYAN } else { TEXT_MUTED },
                                        );

                                        let txt_rect = Rect::from_min_max(
                                            pos2(row_rect.left() + 40.0, row_rect.top() + 4.0),
                                            pos2(row_rect.right() - 82.0, row_rect.bottom() - 4.0),
                                        );
                                        let mut txt_ui = ui.new_child(
                                            egui::UiBuilder::new()
                                                .max_rect(txt_rect)
                                                .layout(Layout::top_down(Align::Min)),
                                        );
                                        txt_ui.spacing_mut().item_spacing.y = 0.0;
                                        txt_ui.add(
                                            egui::Label::new(
                                                RichText::new(&entry.title)
                                                    .font(font_semibold(12.2))
                                                    .color(if is_sel {
                                                        Color32::WHITE
                                                    } else {
                                                        TEXT_PRIMARY
                                                    }),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );
                                        txt_ui.add(
                                            egui::Label::new(
                                                RichText::new(&entry.subtitle)
                                                    .font(FontId::proportional(10.2))
                                                    .color(TEXT_MUTED),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );

                                        if row_resp.clicked() {
                                            chosen_exec = Some(entry.exec.clone());
                                        }
                                    }
                                });
                        }

                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("↑↓ Navigate  ·  ↵ Select  ·  ESC Close")
                                    .font(font_tabular(9.6))
                                    .color(TEXT_MUTED),
                            );
                        });
                    });
            });

        if let Some(exec) = chosen_exec {
            self.command_palette_open = false;
            match exec {
                PaletteExec::ApplyWallpaper(id) => self.apply_wallpaper_async(&id),
                PaletteExec::SwitchView(v) => self.view = v,
                PaletteExec::TogglePause => self.toggle_pause_async(),
                PaletteExec::ToggleWidgets => {
                    self.mutation_seq = self.mutation_seq.wrapping_add(1);
                    let _ = self.ipc_tx.send(UiIpcCmd::ToggleWidgets { seq: self.mutation_seq });
                }
                PaletteExec::NextWallpaper => self.next_wallpaper_async(),
                PaletteExec::Toggle4kOnly => {
                    let next_res = if self.discover_quality.resolution.is_4k() {
                        DiscoverResolution::Hd1080p
                    } else {
                        DiscoverResolution::Uhd4k
                    };
                    self.discover_quality.resolution = next_res;
                    self.discover_search_input.clear();
                    self.discover_active_query.clear();
                    self.view = ActiveView::Discover;
                    let url = self
                        .discover_category
                        .page_url_with_4k_filter(1, next_res.is_4k());
                    self.request_discover_page(ctx, url, false);
                    self.toasts.push(
                        ToastKind::Info,
                        if next_res.is_4k() {
                            "Discover set to strict 4K mode"
                        } else {
                            "Discover set to 1080p mode"
                        },
                    );
                }
                PaletteExec::OpenWallpapersFolder => {
                    open_folder_in_explorer(&self.local_config.resolved_wallpapers_dir());
                }
                PaletteExec::ScanSteamFolders => {
                    self.view = ActiveView::AddWallpaper;
                    self.start_local_steam_scan(ctx);
                }
                PaletteExec::ResetToDefault => {
                    self.apply_wallpaper_to_target(DEFAULT_WALLPAPER_ID, None);
                }
            }
        } else if close_palette {
            self.command_palette_open = false;
        }
    }

    fn tick_stress_test(&mut self, ctx: &egui::Context) {
        // 16 deterministic layout steps: 3 window sizes × 5 tabs + Command Palette (`Ctrl+K`) open!
        type StressStep = (&'static str, Option<[f32; 2]>, bool, ActiveView, &'static str, bool);
        let schedule: [StressStep; 16] = [
            ("960x640", Some([960.0, 640.0]), false, ActiveView::Library, "Library", false),
            ("960x640", None, false, ActiveView::Discover, "Discover", false),
            ("960x640", None, false, ActiveView::AddWallpaper, "AddWallpaper", false),
            ("960x640", None, false, ActiveView::Clock, "Clock", false),
            ("960x640", None, false, ActiveView::Settings, "Settings", false),
            ("1180x740", Some([1180.0, 740.0]), false, ActiveView::Library, "Library", false),
            ("1180x740", None, false, ActiveView::Discover, "Discover", false),
            ("1180x740", None, false, ActiveView::AddWallpaper, "AddWallpaper", false),
            ("1180x740", None, false, ActiveView::Clock, "Clock", false),
            ("1180x740", None, false, ActiveView::Settings, "Settings", false),
            ("1180x740", None, false, ActiveView::Library, "CtrlKPalette", true),
            ("Maximized", None, true, ActiveView::Library, "Library", false),
            ("Maximized", None, true, ActiveView::Discover, "Discover", false),
            ("Maximized", None, true, ActiveView::AddWallpaper, "AddWallpaper", false),
            ("Maximized", None, true, ActiveView::Clock, "Clock", false),
            ("Maximized", None, true, ActiveView::Settings, "Settings", false),
        ];

        if self.stress_step >= schedule.len() {
            self.command_palette_open = false;
            if let Ok(mut st) = self.smoke_state.lock() {
                st.verified = true;
            }
            self.smoke_done.store(true, Ordering::SeqCst);
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }

        let (size_lbl, req_size, want_max, target_view, tab_lbl, open_palette) =
            schedule[self.stress_step];
        let step_elapsed = self.stress_step_started.elapsed();

        if !self.stress_step_inited {
            self.stress_step_inited = true;
            if let Some(sz) = req_size {
                ctx.send_viewport_cmd(ViewportCommand::Maximized(false));
                ctx.send_viewport_cmd(ViewportCommand::InnerSize(Vec2::new(sz[0], sz[1])));
            } else if want_max {
                ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
            }
            self.view = target_view;
            self.command_palette_open = open_palette;
            if open_palette {
                self.command_palette_query = "star".to_string();
            } else {
                self.command_palette_query.clear();
            }
            if self.stress_step == 0 {
                self.confirm_delete_id = Some("stress_custom_1".to_string());
            }
            self.stress_step_started = Instant::now();
            return;
        }

        let settle_ms = if req_size.is_some() || (want_max && target_view == ActiveView::Library) {
            700
        } else {
            220
        };
        if step_elapsed < Duration::from_millis(settle_ms) {
            return;
        }

        let center_w = self.last_center_rect.width();
        let size_ok = match size_lbl {
            "960x640" => (center_w - 450.0).abs() <= 24.0,
            "1180x740" => (center_w - 670.0).abs() <= 24.0,
            _ => center_w >= 900.0,
        };

        let panes_ok = self.last_left_rect.width() >= (LEFT_RAIL_W - 8.0)
            && self.last_right_rect.width() >= (RIGHT_INSPECTOR_W - 8.0)
            && self.last_center_rect.left() >= self.last_left_rect.right() - 2.0
            && self.last_center_rect.right() <= self.last_right_rect.left() + 2.0;
        let overflow_px = (self.last_stage_content_right - self.last_stage_viewport_right).max(0.0);
        let summary = format!(
            "[{:02}/{}] {:<9} | {:<12} | center={:.0}px | content_overflow={:.1}px | panes_ok={}",
            self.stress_step + 1,
            schedule.len(),
            size_lbl,
            tab_lbl,
            self.last_center_rect.width(),
            overflow_px,
            panes_ok
        );

        if let Ok(mut st) = self.smoke_state.lock() {
            st.stress_checks.push(summary);
            if target_view == ActiveView::Settings {
                if self.last_min_toggle_text_w < STRESS_MIN_TOGGLE_TEXT_W {
                    st.stress_failures.push(format!(
                        "{size_lbl}: narrow toggle text ({:.1}px)",
                        self.last_min_toggle_text_w
                    ));
                }
                for (name, rect, width) in &self.last_settings_card_rects {
                    let top_card = matches!(*name, "Updates" | "System & Startup");
                    if rect.width() > width + 1.0
                        || rect.right() > self.last_stage_viewport_right + 1.0
                        || (top_card && rect.height() > STRESS_MAX_TOP_CARD_H)
                    {
                        st.stress_failures
                            .push(format!("{size_lbl}/{name} outside bounds: {rect:?}"));
                    }
                }
            }
            if !size_ok {
                st.stress_failures.push(format!(
                    "{size_lbl}/{tab_lbl}: window size not applied (center stage {center_w:.0}px)"
                ));
            }
            if !panes_ok {
                st.stress_failures.push(format!(
                    "{size_lbl}/{tab_lbl}: pane overlap or collapse (left={:.0}, center={:.0}, right={:.0})",
                    self.last_left_rect.width(),
                    self.last_center_rect.width(),
                    self.last_right_rect.width()
                ));
            }
            if overflow_px > 6.0 {
                st.stress_failures.push(format!(
                    "{size_lbl}/{tab_lbl}: horizontal clipping/overflow of {overflow_px:.1}px beyond center stage right edge!"
                ));
            }
            if self.stress_step == 1 && self.confirm_delete_id.is_some() {
                st.stress_failures.push(
                    "Inline confirm_delete_id stayed stuck after switching away from Library!"
                        .to_string(),
                );
            }
        }

        self.stress_step += 1;
        self.stress_step_inited = false;
        self.stress_step_started = Instant::now();
    }
}

// The control panel is a separate process. Its worker would otherwise be
// terminated with queued mutations as soon as the window closes.
fn flush_ipc_before_exit(tx: &Sender<UiIpcCmd>) {
    let (done, ack) = mpsc::channel();
    if tx.send(UiIpcCmd::Flush(done)).is_ok()
        && ack.recv_timeout(Duration::from_secs(2)).is_err()
    {
        log::warn!("Studio closed before the IPC worker confirmed pending changes");
    }
}

impl Drop for ControlPanelApp {
    fn drop(&mut self) {
        if self.test_mode == UiTestMode::Normal {
            if self.pending_config_push {
                self.push_config_async();
            }
            if self.mutation_seq != 0 {
                flush_ipc_before_exit(&self.ipc_tx);
            }
        }
        self.hover_preview
            .stop_with_timeout(Duration::from_millis(450));
        match &self.url_flow {
            VideoUrlFlowState::Probing { cancel, .. }
            | VideoUrlFlowState::Downloading { cancel, .. } => {
                cancel.store(true, Ordering::SeqCst);
            }
            _ => {}
        }
        for task in self.discover_downloads.values() {
            task.cancel.store(true, Ordering::SeqCst);
        }
        self.discover_pool_shutdown.store(true, Ordering::SeqCst);
        self.discover_thumb_gen.fetch_add(1, Ordering::Relaxed);
        if self.test_mode == UiTestMode::Normal
            && !self.updater_relaunching
            && let Some(staged) = self
                .updater_state
                .staged_update()
                .cloned()
                .or_else(find_pending_staged_update)
            && let Err(err) = apply_staged_update(&staged, false, false)
        {
            log::warn!("Deferred staged update on UI exit failed: {err}");
        }
    }
}

fn workspace_shortcut(events: &[egui::Event], editing: bool) -> Option<ActiveView> {
    use egui::Key::*;
    [
        (Num1, ActiveView::Library),
        (Num2, ActiveView::Discover),
        (Num3, ActiveView::AddWallpaper),
        (Num4, ActiveView::Clock),
        (Num5, ActiveView::Settings),
    ].into_iter().find_map(|(key, view)| studio_shortcut(events, key, editing).then_some(view))
}

// Use modifiers from the press event. Frame-end modifiers can already have changed.
fn studio_shortcut(events: &[egui::Event], target: egui::Key, editing: bool) -> bool {
    !editing && events.iter().any(|event| {
        matches!(event, egui::Event::Key {
            key, pressed: true, repeat: false, modifiers, ..
        } if *key == target
            && !modifiers.alt && !modifiers.shift
            && (modifiers.command || modifiers.ctrl) == (target != egui::Key::Space))
    })
}

impl eframe::App for ControlPanelApp {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.chrome.attach(frame, ui.ctx());
        if !self.focused_once {
            // eframe sets cpu_usage after post_rendering, never on a layout-only pass.
            if frame.info().cpu_usage.is_none() {
                ui.ctx().request_repaint();
            } else {
                self.focused_once = true;
                apply_dark_titlebar_to_window(panel_title(self.test_mode));
                if let Err(err) = crate::platform::win32_desktop::signal_studio_ready(frame) {
                    log::error!("Studio readiness notification failed: {err:#}");
                    ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                } else if self.test_mode == UiTestMode::Normal
                    && !request_studio_activation(CONTROL_PANEL_TITLE)
                {
                    log::warn!("Windows deferred initial Studio activation");
                }
            }
        }

        // Global Power-User Keyboard Shortcuts (`Ctrl+K`, `Ctrl+F`, `Ctrl+1..5`, guarded `Space`, `Esc`)
        let focused = ui.ctx().memory(|memory| memory.focused());
        let editing = !self.command_palette_open
            && focused.is_some_and(|id| egui::TextEdit::load_state(ui.ctx(), id).is_some());
        let (esc, ctrl_k, ctrl_f, workspace, space_pressed, has_mods) =
            ui.input(|i| {
                let shortcut = |key| studio_shortcut(&i.events, key, editing);
                (
                    i.key_pressed(egui::Key::Escape),
                    shortcut(egui::Key::K),
                    shortcut(egui::Key::F),
                    workspace_shortcut(&i.events, editing),
                    shortcut(egui::Key::Space),
                    i.modifiers.ctrl || i.modifiers.alt || i.modifiers.command,
                )
            });

        let any_popup_open = egui::Popup::is_any_open(ui.ctx());
        if esc {
            self.command_palette_open = false;
            self.confirm_delete_id = None;
            self.inspector_confirm_delete_id = None;
            self.discover_confirm_delete_id = None;
            self.renaming_wallpaper = None;
            self.rename_focus_requested = false;
            self.error_banner = None;
            egui::Popup::close_all(ui.ctx());
        } else if ctrl_k {
            self.renaming_wallpaper = None;
            self.rename_focus_requested = false;
            egui::Popup::close_all(ui.ctx());
            if self.command_palette_open {
                self.command_palette_open = false;
            } else {
                self.open_command_palette();
            }
        } else if ctrl_f {
            self.command_palette_open = false;
            self.renaming_wallpaper = None;
            self.rename_focus_requested = false;
            egui::Popup::close_all(ui.ctx());
            if !matches!(self.view, ActiveView::Library | ActiveView::Discover) {
                self.view = ActiveView::Library;
            }
            self.focus_search_requested = true;
        } else if let Some(view) = workspace {
            self.command_palette_open = false;
            self.renaming_wallpaper = None;
            self.rename_focus_requested = false;
            egui::Popup::close_all(ui.ctx());
            self.view = view;
        } else if space_pressed
            && should_trigger_space_pause(
                ui.ctx().egui_wants_keyboard_input(),
                self.command_palette_open || self.renaming_wallpaper.is_some() || any_popup_open,
                has_mods,
            )
        {
            self.toggle_pause_async();
        }

        self.frame_hovered_preview = None;

        // Global OS Drag-and-Drop import anywhere on the Control Panel window
        let (hovered_drop_count, dropped_paths): (usize, Vec<std::path::PathBuf>) =
            ui.ctx().input(|i| {
                let hovered = i.raw.hovered_files.len();
                let dropped = i
                    .raw
                    .dropped_files
                    .iter()
                    .map(|f| f.path().to_path_buf())
                    .collect();
                (hovered, dropped)
            });
        let had_drop = !dropped_paths.is_empty();
        if had_drop {
            egui::Popup::close_all(ui.ctx());
            self.handle_dropped_files(dropped_paths);
        }

        // Tab switches (sidebar, empty-state CTAs, post-download jumps) must never leave a stale
        // inline `Confirm Delete` overlay or floating popup armed on a view the user left.
        if self.view != self.last_seen_view {
            self.hover_preview.cancel_nonblocking();
            egui::Popup::close_all(ui.ctx());
            clear_stale_delete_confirmations(
                &mut self.confirm_delete_id,
                &mut self.discover_confirm_delete_id,
            );
            self.inspector_confirm_delete_id = None;
            self.last_seen_view = self.view;
        }

        self.poll_ipc_events(ui.ctx());
        self.poll_delete_and_dialog_events();
        self.flush_pending_config_push(ui.input(|i| i.pointer.primary_down()));
        self.poll_thumbnails(ui.ctx());
        self.posters.hovered = None;
        self.poll_video_url_flow();
        self.poll_discover_events(ui.ctx());
        self.poll_local_steam_events();
        self.poll_updater_events(ui.ctx());
        self.poll_bandwidth_probe();
        if !self.updater_startup_checked {
            self.updater_startup_checked = true;
            if self.test_mode == UiTestMode::Normal {
                if let Some(staged) = find_pending_staged_update() {
                    self.updater_banner_dismissed = false;
                    self.updater_state = UpdaterUiState::Staged {
                        staged,
                        error: None,
                    };
                } else if self.local_config.auto_update {
                    self.start_update_check(ui.ctx(), true);
                }
            }
        }
        self.tick_smoke_test(ui.ctx());

        let poll_interval = if self.view == ActiveView::Library {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(2000)
        };
        if self.test_mode != UiTestMode::Stress && self.last_poll.elapsed() >= poll_interval {
            self.request_async_poll(self.view == ActiveView::Library);
        }

        let discover_has_pending_thumbs = self.view == ActiveView::Discover
            && self.discover_thumbs_queued.iter().any(|id| {
                !self.discover_thumbs.contains_key(id)
                    && !self.discover_thumbs_failed.contains(id)
            });

        let repaint_ms = if self.hover_preview.is_busy() {
            45
        } else if self.is_url_busy()
            || self.pending_config_push
            || self.test_mode != UiTestMode::Normal
            || self.thumbnails.len() < BUILTIN_THUMB_COUNT
            || self.discover_loading
            || self.discover_loading_more
            || discover_has_pending_thumbs
            || !self.discover_downloads.is_empty()
            || !self.deleting_wallpapers.is_empty()
            || self.pending_file_pick_rx.is_some()
            || self.pending_folder_pick_rx.is_some()
            || !self.toasts.is_empty()
            || self.steam_scan_loading
            || self.steam_importing_id.is_some()
            || self.updater_state.is_busy()
        {
            60
        } else {
            400
        };
        ui.ctx()
            .request_repaint_after(Duration::from_millis(repaint_ms));

        // Minimize to tray by exiting the disposable Studio process. Active jobs
        // and staged updates must survive a normal minimize.
        let exit_to_tray = self.test_mode == UiTestMode::Normal
            && !self.is_url_busy() && self.discover_downloads.is_empty()
            && self.deleting_wallpapers.is_empty() && self.steam_import_rx.is_none()
            && self.updater_state.staged_update().is_none()
            && !self.updater_state.is_busy() && !self.updater_relaunching;
        let emblem = self.brand_icon_tex.get_or_insert_with(|| {
            let (rgba, w, h) = load_app_icon_rgba();
            let icon = ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            ui.ctx().load_texture("studio_emblem", icon, TextureOptions::LINEAR)
        });
        chrome::draw(ui, emblem, exit_to_tray);

        let left_resp = egui::Panel::left("ourwallpaper_left_rail")
            .exact_size(LEFT_RAIL_W)
            .resizable(false)
            .show_separator_line(true)
            .frame(
                Frame::new()
                    .fill(BG_LEFT_RAIL)
                    .inner_margin(Margin::symmetric(14, 16))
                    .stroke(Stroke::NONE),
            )
            .show(ui, |ui| {
                self.render_left_sidebar(ui);
            });
        self.last_left_rect = left_resp.response.rect;

        let current = self.selected_monitor.as_deref()
            .map(|monitor| self.local_config.wallpaper_for_monitor(monitor))
            .unwrap_or(&self.local_config.active_wallpaper);
        let art = self.thumbnails.get(current).filter(|_| find_builtin(current).is_none());
        self.ambient.update(ui.ctx(), art);

        // 2. Right inspector scales with the available workspace.
        let right_resp = egui::Panel::right("ourwallpaper_right_inspector")
            .exact_size(inspector_width(ui.ctx().content_rect().width()))
            .resizable(false)
            .show_separator_line(true)
            .frame(
                Frame::new()
                    .fill(BG_INSPECTOR)
                    .inner_margin(Margin {
                        left: 16,
                        right: 8,
                        top: 16,
                        bottom: 16,
                    })
                    .stroke(Stroke::NONE),
            )
            .show(ui, |ui| {
                self.ambient.paint(ui, true);
                self.render_right_inspector(ui);
            });
        self.last_right_rect = right_resp.response.rect;

        // Add the center stage after the docked inspector.
        let center_resp = egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG_STAGE)
                    .inner_margin(Margin {
                        left: 20,
                        right: 10,
                        top: 16,
                        bottom: 16,
                    }),
            )
            .show(ui, |ui| {
                self.ambient.paint(ui, false);
                let mut restart_staged_now: Option<StagedUpdate> = None;
                let mut dismiss_staged_banner = false;
                if !self.updater_banner_dismissed
                    && let Some(staged) = self.updater_state.staged_update().cloned()
                {
                    Frame::new()
                        .fill(Color32::from_rgb(14, 14, 16))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, ACCENT_EMERALD))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width().max(200.0));
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Update v{} downloaded — Restart Now",
                                        staged.version
                                    ))
                                    .font(font_semibold(12.2))
                                    .color(ACCENT_EMERALD),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if vector_icon_button(
                                        ui,
                                        "staged_banner_close",
                                        StudioIcon::Close,
                                        18.0,
                                        TEXT_MUTED,
                                        TEXT_PRIMARY,
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                                        "Apply later on exit",
                                    )
                                    .clicked()
                                    {
                                        dismiss_staged_banner = true;
                                    }
                                    ui.add_space(4.0);
                                    let restart_btn = egui::Button::new(
                                        RichText::new("Restart Now")
                                            .font(font_semibold(11.3))
                                            .color(Color32::from_rgb(9, 9, 11)),
                                    )
                                    .fill(ACCENT_EMERALD)
                                    .corner_radius(CornerRadius::same(6))
                                    .min_size(Vec2::new(88.0, 24.0));
                                    if ui.add(restart_btn).clicked() {
                                        restart_staged_now = Some(staged);
                                    }
                                });
                            });
                        });
                    ui.add_space(10.0);
                }
                if dismiss_staged_banner {
                    self.updater_banner_dismissed = true;
                }
                if let Some(staged) = restart_staged_now {
                    self.start_apply_staged_and_relaunch(ui.ctx(), staged);
                }

                let mut dismiss_error = false;
                if let Some(ref err_msg) = self.error_banner {
                    Frame::new()
                        .fill(Color32::from_rgb(24, 14, 22))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, ACCENT_ROSE))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            let bw = ui.available_width().max(200.0);
                            ui.set_width(bw);
                            ui.horizontal(|ui| {
                                let msg_w = (bw - 28.0).max(140.0);
                                ui.allocate_ui_with_layout(
                                    Vec2::new(msg_w, 0.0),
                                    Layout::top_down(Align::Min),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(err_msg)
                                                    .color(ACCENT_ROSE)
                                                    .size(12.2),
                                            )
                                            .wrap(),
                                        );
                                    },
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if vector_icon_button(
                                        ui,
                                        "err_banner_close",
                                        StudioIcon::Close,
                                        18.0,
                                        TEXT_MUTED,
                                        TEXT_PRIMARY,
                                        Color32::from_rgba_unmultiplied(255, 255, 255, 24),
                                        "Dismiss",
                                    )
                                    .clicked()
                                    {
                                        dismiss_error = true;
                                    }
                                });
                            });
                        });
                    ui.add_space(10.0);
                }
                if dismiss_error {
                    self.error_banner = None;
                }

                if self.view == ActiveView::Settings {
                    self.render_settings_header(ui);
                }
                if self.view != ActiveView::Clock {
                    self.clock_hex = Default::default();
                    self.clock_preview = None;
                }
                let scroll_out = studio_vertical_scroll(ui, self.view, None, 8.0, |ui| {
                    match self.view {
                        ActiveView::Library => self.render_library_stage(ui),
                        ActiveView::Discover => self.render_discover_stage(ui),
                        ActiveView::AddWallpaper => self.render_add_wallpaper_stage(ui),
                        ActiveView::Clock => self.render_clock_stage(ui),
                        ActiveView::Settings => {
                            let width = ui.available_width();
                            ui.allocate_ui_with_layout(
                                Vec2::new(width, 0.0),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_width(width);
                                    self.render_settings_stage(ui);
                                },
                            );
                        }
                    }
                    ui.min_rect().right()
                });
                self.last_stage_content_right = scroll_out.inner;
                self.last_stage_viewport_right = scroll_out.inner_rect.right();
            });
        self.last_center_rect = center_resp.response.rect;

        // Sleek inline Rename modal overlay when triggered from a card's right-click context menu
        if let Some((ren_id, mut draft_name)) = self.renaming_wallpaper.take() {
            let mut keep_open = true;
            let mut commit_rename = false;
            let screen = ui.ctx().content_rect();
            let modal_w = 380.0f32.min((screen.width() - 40.0).max(260.0));
            let modal_h = 132.0;
            let modal_pos = pos2(
                screen.center().x - modal_w * 0.5,
                screen.center().y - modal_h * 0.5,
            );

            // Subtle backdrop scrim
            egui::Area::new(egui::Id::unique("rename_backdrop"))
                .fixed_pos(screen.min)
                .order(egui::Order::Middle)
                .interactable(true)
                .show(ui.ctx(), |ui| {
                    let (r, resp) = ui.allocate_exact_size(screen.size(), Sense::click());
                    ui.painter().rect_filled(
                        r,
                        CornerRadius::ZERO,
                        Color32::from_rgba_unmultiplied(9, 9, 11, 165),
                    );
                    if resp.clicked() {
                        keep_open = false;
                    }
                });

            egui::Area::new(egui::Id::unique("rename_dialog_card"))
                .fixed_pos(modal_pos)
                .order(egui::Order::Foreground)
                .interactable(true)
                .show(ui.ctx(), |ui| {
                    Frame::new()
                        .fill(Color32::from_rgb(16, 16, 18))
                        .corner_radius(CornerRadius::same(12))
                        .stroke(Stroke::new(1.2, ACCENT_CYAN.linear_multiply(0.85)))
                        .inner_margin(Margin::same(18))
                        .show(ui, |ui| {
                            ui.set_width(modal_w - 36.0);
                            ui.horizontal(|ui| {
                                let (ic_rect, _) =
                                    ui.allocate_exact_size(Vec2::splat(15.0), Sense::hover());
                                paint_studio_icon(
                                    ui.painter(),
                                    ic_rect,
                                    StudioIcon::Edit,
                                    ACCENT_CYAN,
                                );
                                ui.label(
                                    RichText::new("Rename Wallpaper")
                                        .font(font_semibold(14.5))
                                        .color(TEXT_PRIMARY),
                                );
                            });
                            ui.add_space(10.0);
                            let edit_resp = ui.add(
                                egui::TextEdit::singleline(&mut draft_name)
                                    .id_salt("studio_rename_input")
                                    .desired_width(modal_w - 40.0)
                                    .margin(Margin::symmetric(10, 7)),
                            );
                            if self.rename_focus_requested {
                                edit_resp.request_focus();
                                self.rename_focus_requested = false;
                            }
                            if !self.command_palette_open && edit_resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                commit_rename = true;
                            }
                            ui.add_space(12.0);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let save_btn = egui::Button::new(
                                    RichText::new("Save Name")
                                        .font(font_semibold(12.0))
                                        .color(Color32::from_rgb(9, 9, 11)),
                                )
                                .fill(ACCENT_CYAN)
                                .corner_radius(CornerRadius::same(8))
                                .min_size(Vec2::new(96.0, 30.0));
                                if ui.add(save_btn).clicked() {
                                    commit_rename = true;
                                }
                                let cancel_btn = egui::Button::new(
                                    RichText::new("Cancel").size(12.0).color(TEXT_PRIMARY),
                                )
                                .fill(Color32::from_rgb(30, 30, 35))
                                .corner_radius(CornerRadius::same(8))
                                .min_size(Vec2::new(76.0, 30.0));
                                if ui.add(cancel_btn).clicked() {
                                    keep_open = false;
                                }
                            });
                        });
                });

            if commit_rename && keep_open {
                if !self.commit_rename_wallpaper_async(ren_id.clone(), draft_name.clone()) {
                    self.renaming_wallpaper = Some((ren_id, draft_name));
                }
            } else if keep_open {
                self.renaming_wallpaper = Some((ren_id, draft_name));
            }
        }

        // Advance live hover motion preview engine (strictly suspended while modals/popups/scrolling/stress run)
        let scroll_active = ui.input(|i| i.smooth_scroll_delta.length_sq() > 0.5);
        let modal_open = self.command_palette_open
            || self.renaming_wallpaper.is_some()
            || hovered_drop_count > 0
            || egui::Popup::is_any_open(ui.ctx());
        let next_hover = if self.test_mode != UiTestMode::Normal || modal_open || scroll_active {
            None
        } else {
            self.frame_hovered_preview.take()
        };
        self.hover_preview.tick(ui.ctx(), next_hover);
        self.live_previews.end_frame(ui.ctx());

        // Sleek Raycast/Linear `Ctrl+K` Command Palette overlay
        self.render_command_palette(ui.ctx());

        // Translucent glowing drag-and-drop overlay whenever files hover over the window
        if hovered_drop_count > 0 && !had_drop {
            paint_dnd_overlay(ui.ctx(), hovered_drop_count);
        }

        // Non-blocking bottom-right stacked toast notifications
        let toast_anchor = if self.last_center_rect.width() > 200.0 {
            self.last_center_rect
        } else {
            ui.ctx().content_rect()
        };
        self.toasts.render(ui.ctx(), toast_anchor);
    }
}

/// Send an IPC request to the running daemon; if the daemon isn't running yet, automatically
/// spawn `ourwallpaper.exe --daemon`, wait briefly for IPC readiness, and retry the request.
fn send_or_autostart_daemon(req: IpcRequest) -> Result<IpcResponse> {
    if let Ok(resp) = send_request(req.clone()) {
        return Ok(resp);
    }

    log::info!("Daemon not reachable from UI; auto-starting ourwallpaper.exe --daemon...");
    let exe = std::env::current_exe()?;
    let _ = Command::new(&exe)
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()?;

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(120));
        if matches!(send_request(IpcRequest::Ping), Ok(IpcResponse::Ok)) {
            return send_request(req);
        }
    }

    send_request(req)
}

fn windows_root_exe(name: &str) -> std::path::PathBuf {
    let root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
    root.join(name)
}

fn open_steam_workshop_page(item_id: &str) {
    let trimmed = item_id.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return;
    }
    let url = format!("steam://url/CommunityFilePage/{trimmed}");
    let wide_url: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    let wide_open: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = windows::Win32::UI::Shell::ShellExecuteW(
            None,
            windows::core::PCWSTR(wide_open.as_ptr()),
            windows::core::PCWSTR(wide_url.as_ptr()),
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::null(),
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
    }
}

fn open_folder_in_explorer(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    let _ = Command::new(windows_root_exe("explorer.exe")).arg(path).spawn();
}

fn reveal_file_in_explorer(path: &Path) {
    if path.exists() {
        let arg = format!("/select,\"{}\"", path.display());
        let _ = Command::new(windows_root_exe("explorer.exe")).raw_arg(arg).spawn();
    } else if let Some(parent) = path.parent() {
        open_folder_in_explorer(parent);
    }
}

fn compact_download_metric(status: &str, progress: f32) -> String {
    let pct = (progress.clamp(0.0, 1.0) * 100.0).round() as u32;
    // Extract `XX.X MB/s` token if present so the sidebar readout stays ultra-compact and tabular
    if let Some(mbs_end) = status.find("MB/s") {
        let prefix = &status[..mbs_end];
        if let Some(speed_num) = prefix.split_whitespace().last() {
            return format!("{pct:>3}% · {speed_num} MB/s");
        }
    }
    if pct > 0 {
        format!("{pct:>3}% · Downloading...")
    } else {
        status.to_string()
    }
}

/// Sleek vector-icon menu row used inside right-click card context menus.
fn context_menu_item(
    ui: &mut egui::Ui,
    icon: StudioIcon,
    label: &str,
    accent: Color32,
) -> bool {
    let desired = Vec2::new(ui.available_width().clamp(210.0, 256.0), 28.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(6),
            Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 28),
        );
    }
    let ic_rect = Rect::from_center_size(pos2(rect.left() + 14.0, rect.center().y), Vec2::splat(13.0));
    paint_studio_icon(
        ui.painter(),
        ic_rect,
        icon,
        if resp.hovered() { accent } else { TEXT_SECONDARY },
    );
    let text_clip = Rect::from_min_max(
        pos2(rect.left() + 28.0, rect.top()),
        pos2(rect.right() - 8.0, rect.bottom()),
    );
    ui.painter().with_clip_rect(text_clip).text(
        pos2(rect.left() + 28.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        if resp.hovered() { Color32::WHITE } else { TEXT_PRIMARY },
    );
    let clicked = resp.clicked();
    if clicked {
        ui.close();
    }
    clicked
}

// =============================================================================
// CUSTOM VECTOR ICONS & STUDIO WIDGETS
// =============================================================================

#[derive(Clone, Copy)]
enum NavIconKind {
    LibraryGrid,
    DiscoverCompass,
    AddCloud,
    Clock,
    Sliders,
}

fn paint_nav_icon(painter: &egui::Painter, rect: Rect, kind: NavIconKind, color: Color32) {
    let c = rect.center();
    match kind {
        NavIconKind::LibraryGrid => {
            let s = 5.2;
            let g = 2.0;
            for dx in [-1.0, 1.0] {
                for dy in [-1.0, 1.0] {
                    let cell = Rect::from_center_size(
                        pos2(c.x + dx * (s * 0.5 + g * 0.5), c.y + dy * (s * 0.5 + g * 0.5)),
                        Vec2::splat(s),
                    );
                    painter.rect_stroke(
                        cell,
                        CornerRadius::same(1),
                        Stroke::new(1.3, color),
                        StrokeKind::Inside,
                    );
                }
            }
        }
        NavIconKind::DiscoverCompass => {
            let r = 6.2;
            painter.circle_stroke(c, r, Stroke::new(1.3, color));
            // Stylized compass needle pointing NE / SW
            let ne = pos2(c.x + 2.8, c.y - 2.8);
            let sw = pos2(c.x - 2.8, c.y + 2.8);
            let nw = pos2(c.x - 1.2, c.y - 1.2);
            let se = pos2(c.x + 1.2, c.y + 1.2);
            painter.line_segment([sw, ne], Stroke::new(1.35, color));
            painter.line_segment([nw, ne], Stroke::new(1.1, color));
            painter.line_segment([se, ne], Stroke::new(1.1, color));
            painter.circle_filled(c, 1.3, color);
        }
        NavIconKind::AddCloud => {
            let r = 6.2;
            painter.circle_stroke(c, r, Stroke::new(1.3, color));
            painter.line_segment(
                [pos2(c.x - 3.2, c.y), pos2(c.x + 3.2, c.y)],
                Stroke::new(1.5, color),
            );
            painter.line_segment(
                [pos2(c.x, c.y - 3.2), pos2(c.x, c.y + 3.2)],
                Stroke::new(1.5, color),
            );
        }
        NavIconKind::Clock => {
            let stroke = Stroke::new(1.4, color);
            painter.circle_stroke(c, 6.5, stroke);
            painter.line_segment([c, c - Vec2::new(0., 4.)], stroke);
            painter.line_segment([c, c + Vec2::new(3.2, 1.6)], stroke);
        }
        NavIconKind::Sliders => {
            let w = 6.2;
            for (row_idx, knob_x) in [(-4.0, -1.8), (0.0, 2.2), (4.0, -0.5)] {
                let y = c.y + row_idx;
                painter.line_segment(
                    [pos2(c.x - w, y), pos2(c.x + w, y)],
                    Stroke::new(1.2, color),
                );
                painter.circle_filled(pos2(c.x + knob_x, y), 2.1, color);
            }
        }
    }
}

fn paint_search_icon(painter: &egui::Painter, rect: Rect, color: Color32) {
    let c = pos2(rect.center().x - 1.2, rect.center().y - 1.2);
    painter.circle_stroke(c, 4.4, Stroke::new(1.3, color));
    painter.line_segment(
        [pos2(c.x + 3.2, c.y + 3.2), pos2(c.x + 6.4, c.y + 6.4)],
        Stroke::new(1.5, color),
    );
}

fn sidebar_nav_item(
    ui: &mut egui::Ui,
    compact: bool,
    id_salt: &str,
    label: &str,
    icon: NavIconKind,
    selected: bool,
) -> bool {
    let w = ui.available_width().max(150.0);
    let h = if compact { 26.0 } else { 36.0 };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
    let id = ui.scope_id().with(id_salt);
    let sel_t = ui.ctx().animate_bool_with_time(id, selected, 0.14);
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(id.with("hov"), resp.hovered() && !selected, 0.12);

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let base_fill = lerp_color(
        Color32::TRANSPARENT,
        BG_CARD,
        hov_t,
    );
    let active_fill = Color32::from_rgb(39, 39, 45);
    let fill = lerp_color(base_fill, active_fill, sel_t);
    let border = lerp_color(
        Color32::TRANSPARENT,
        Color32::from_white_alpha(12),
        sel_t,
    );
    let fg = lerp_color(lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t), ACCENT_CYAN, sel_t);

    ui.painter().rect_filled(rect, CornerRadius::same(8), fill);
    if border.a() > 2 {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
    }

    // Left vertical glowing indicator bar
    if sel_t > 0.02 {
        let bar_h = 18.0 * sel_t;
        let bar = Rect::from_center_size(
            pos2(rect.left() + 3.0, rect.center().y),
            Vec2::new(3.0, bar_h.max(4.0)),
        );
        ui.painter().rect_filled(bar, CornerRadius::same(2), ACCENT_CYAN);
    }

    let icon_rect = Rect::from_center_size(
        pos2(rect.left() + 20.0, rect.center().y),
        Vec2::splat(16.0),
    );
    paint_nav_icon(ui.painter(), icon_rect, icon, fg);

    ui.painter().text(
        pos2(rect.left() + 36.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.0),
        fg,
    );

    resp.clicked()
}

fn sidebar_filter_row(
    ui: &mut egui::Ui,
    compact: bool,
    id_salt: &str,
    label: &str,
    count: usize,
    selected: bool,
    accent: Color32,
) -> bool {
    let w = ui.available_width().max(150.0);
    let h = if compact { 21.0 } else { 27.0 };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::click());
    let id = ui.scope_id().with(id_salt);
    let sel_t = ui.ctx().animate_bool_with_time(id, selected, 0.14);
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(id.with("hov"), resp.hovered() && !selected, 0.12);

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let fill = lerp_color(
        lerp_color(Color32::TRANSPARENT, BG_INPUT, hov_t),
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 20),
        sel_t,
    );
    let text_col = lerp_color(lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t), TEXT_PRIMARY, sel_t);
    let dot_col = lerp_color(BORDER_SUBTLE, accent, sel_t.max(hov_t * 0.5));

    ui.painter().rect_filled(rect, CornerRadius::same(7), fill);
    ui.painter()
        .circle_filled(pos2(rect.left() + 12.0, rect.center().y), 3.2, dot_col);
    ui.painter().text(
        pos2(rect.left() + 24.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.2),
        text_col,
    );

    // Count pill on right
    let badge_rect = Rect::from_center_size(
        pos2(rect.right() - 18.0, rect.center().y),
        Vec2::new(26.0, 18.0),
    );
    let badge_fill = lerp_color(
        Color32::from_rgb(17, 17, 19),
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 36),
        sel_t,
    );
    let badge_text = lerp_color(TEXT_MUTED, accent, sel_t);
    ui.painter()
        .rect_filled(badge_rect, CornerRadius::same(9), badge_fill);
    ui.painter().text(
        badge_rect.center(),
        Align2::CENTER_CENTER,
        count.to_string(),
        font_tabular(10.0),
        badge_text,
    );

    resp.clicked()
}

fn sidebar_mode_segment(
    ui: &mut egui::Ui,
    id_salt: &str,
    label: &str,
    width: f32,
    selected: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::click());
    let id = ui.scope_id().with(id_salt);
    let sel_t = ui.ctx().animate_bool_with_time(id, selected, 0.14);
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(id.with("hov"), resp.hovered() && !selected, 0.12);

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let fill = lerp_color(
        lerp_color(Color32::TRANSPARENT, Color32::from_rgb(24, 24, 28), hov_t),
        Color32::from_rgb(47, 47, 55),
        sel_t,
    );
    let border = lerp_color(Color32::TRANSPARENT, BORDER_HOVER, sel_t);
    let text_col = lerp_color(lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t), TEXT_PRIMARY, sel_t);

    ui.painter().rect_filled(rect, CornerRadius::same(7), fill);
    if border.a() > 2 {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(7),
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
    }
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font_semibold(11.0),
        text_col,
    );
    resp.clicked()
}

fn inspector_divider(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
    ui.painter().line_segment(
        [pos2(rect.left(), rect.center().y), pos2(rect.right(), rect.center().y)],
        Stroke::new(1.0, BORDER_PANEL),
    );
}

/// Exact width metrics for the atomic `[ 4K ] [ 1080p ]  |  [ Best Quality ]` Discover quality bar.
struct DiscoverQualityBarLayout {
    w_4k: f32,
    w_1080p: f32,
    seg_w: f32,
    div_w: f32,
    best_w: f32,
    total_w: f32,
}

fn measure_discover_quality_bar(ui: &egui::Ui, best_quality: bool) -> DiscoverQualityBarLayout {
    let g_4k = ui.painter().layout_no_wrap(
        DiscoverResolution::Uhd4k.label().to_string(),
        font_semibold(11.6),
        TEXT_PRIMARY,
    );
    let g_1080 = ui.painter().layout_no_wrap(
        DiscoverResolution::Hd1080p.label().to_string(),
        font_semibold(11.6),
        TEXT_PRIMARY,
    );
    let g_best = ui.painter().layout_no_wrap(
        "Best Quality".to_string(),
        FontId::proportional(11.8),
        TEXT_PRIMARY,
    );
    let w_4k = (g_4k.size().x + 20.0).max(42.0);
    let w_1080p = (g_1080.size().x + 20.0).max(56.0);
    let seg_w = 3.0 + w_4k + 3.0 + w_1080p + 3.0;
    let div_w = 14.0;
    let best_icon_pad = if best_quality { 15.0 } else { 0.0 };
    let best_w = (g_best.size().x + 22.0 + best_icon_pad).max(88.0);
    let total_w = seg_w + div_w + best_w;
    DiscoverQualityBarLayout {
        w_4k,
        w_1080p,
        seg_w,
        div_w,
        best_w,
        total_w,
    }
}

fn discover_quality_bar_width(ui: &egui::Ui, best_quality: bool) -> f32 {
    measure_discover_quality_bar(ui, best_quality).total_w
}

/// Atomic single-allocation Discover quality bar: `[ 4K ] [ 1080p ]  |  [ Best Quality ]`.
/// Allocates one exact rect so `ui.horizontal_wrapped` wraps the entire bar cleanly with 0.0px overflow.
fn discover_quality_bar(
    ui: &mut egui::Ui,
    quality: DiscoverQuality,
) -> (Option<DiscoverResolution>, bool) {
    let m = measure_discover_quality_bar(ui, quality.best_quality);
    let (bar_rect, _) = ui.allocate_exact_size(Vec2::new(m.total_w, 28.0), Sense::hover());

    let mut new_res: Option<DiscoverResolution> = None;
    let mut toggled_best = false;

    // 1. Segmented `[ 4K ] [ 1080p ]` capsule
    let seg_rect = Rect::from_min_size(bar_rect.min, Vec2::new(m.seg_w, 28.0));
    ui.painter()
        .rect_filled(seg_rect, CornerRadius::same(14), Color32::from_rgb(14, 14, 16));
    ui.painter().rect_stroke(
        seg_rect,
        CornerRadius::same(14),
        Stroke::new(1.0, BORDER_SUBTLE),
        StrokeKind::Inside,
    );

    let r_4k = Rect::from_min_size(
        pos2(seg_rect.left() + 3.0, seg_rect.top() + 2.0),
        Vec2::new(m.w_4k, 24.0),
    );
    let r_1080 = Rect::from_min_size(
        pos2(r_4k.right() + 3.0, seg_rect.top() + 2.0),
        Vec2::new(m.w_1080p, 24.0),
    );

    for res in DiscoverResolution::ALL {
        let (rect, accent) = match res {
            DiscoverResolution::Uhd4k => (r_4k, ACCENT_CYAN),
            DiscoverResolution::Hd1080p => (r_1080, ACCENT_EMERALD),
        };
        let selected = quality.resolution == res;
        let id = ui.scope_id().with("disc_seg").with(res);
        let resp = ui.interact(rect, id, Sense::click());
        let sel_t = ui.ctx().animate_bool_with_time(id.with("sel"), selected, 0.14);
        let hov_t = ui.ctx().animate_bool_with_time(
            id.with("hov"),
            resp.hovered() && !selected,
            0.12,
        );
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }

        let fill = lerp_color(
            lerp_color(Color32::TRANSPARENT, BG_CARD_HOVER, hov_t),
            selected_surface(accent),
            sel_t,
        );
        let stroke = lerp_color(Color32::TRANSPARENT, control_edge(accent), sel_t);
        let text = lerp_color(lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t), accent, sel_t);

        ui.painter().rect_filled(rect, CornerRadius::same(11), fill);
        if stroke.a() > 2 {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(11),
                Stroke::new(1.1, stroke),
                StrokeKind::Inside,
            );
        }
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            res.label(),
            font_semibold(11.6),
            text,
        );
        if resp.on_hover_text(res.helper_text()).clicked() && !selected {
            new_res = Some(res);
        }
    }

    // 2. Thin vertical divider `|`
    let div_x = seg_rect.right() + m.div_w * 0.5;
    ui.painter().line_segment(
        [pos2(div_x, bar_rect.top() + 5.0), pos2(div_x, bar_rect.bottom() - 5.0)],
        Stroke::new(1.0, BORDER_SUBTLE),
    );

    // 3. Independent `[ Best Quality ]` toggle pill
    let best_rect = Rect::from_min_size(
        pos2(seg_rect.right() + m.div_w, bar_rect.top()),
        Vec2::new(m.best_w, 28.0),
    );
    let best_id = ui.scope_id().with("discover_best_quality_toggle");
    let best_resp = ui.interact(best_rect, best_id, Sense::click());
    let sel_t = ui
        .ctx()
        .animate_bool_with_time(best_id.with("sel"), quality.best_quality, 0.14);
    let hov_t = ui.ctx().animate_bool_with_time(
        best_id.with("hov"),
        best_resp.hovered() && !quality.best_quality,
        0.12,
    );
    if best_resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let accent = ACCENT_INDIGO;
    let fill = lerp_color(
        lerp_color(BG_INPUT, BG_CARD_HOVER, hov_t),
        selected_surface(accent),
        sel_t,
    );
    let stroke = lerp_color(
        lerp_color(BORDER_SUBTLE, BORDER_HOVER, hov_t),
        control_edge(accent),
        sel_t,
    );
    let text = lerp_color(lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t), accent, sel_t);

    ui.painter()
        .rect_filled(best_rect, CornerRadius::same(14), fill);
    ui.painter().rect_stroke(
        best_rect,
        CornerRadius::same(14),
        Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    if sel_t > 0.1 {
        let ic_rect = Rect::from_center_size(
            pos2(best_rect.left() + 14.0, best_rect.center().y),
            Vec2::splat(11.0),
        );
        paint_studio_icon(ui.painter(), ic_rect, StudioIcon::Check, text);
        ui.painter().text(
            pos2(best_rect.left() + 24.0, best_rect.center().y),
            Align2::LEFT_CENTER,
            "Best Quality",
            FontId::proportional(11.8),
            text,
        );
    } else {
        ui.painter().text(
            best_rect.center(),
            Align2::CENTER_CENTER,
            "Best Quality",
            FontId::proportional(11.8),
            text,
        );
    }
    if best_resp
        .on_hover_text(
            "ON: always downloads the highest-bitrate master stream for your selected resolution · OFF: prefers a lighter, faster stream",
        )
        .clicked()
    {
        toggled_best = true;
    }

    (new_res, toggled_best)
}

fn fixed_width_pill(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    width: f32,
    selected: bool,
    accent: Color32,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::click());
    let id = ui.scope_id().with("fw_pill").with(id_salt);
    let sel_t = ui.ctx().animate_bool_with_time(id, selected, 0.14);
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(id.with("hov"), resp.hovered() && !selected, 0.12);

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let fill = lerp_color(
        lerp_color(BG_INPUT, BG_CARD_HOVER, hov_t),
        Color32::from_rgb(47, 47, 55),
        sel_t,
    );
    let border = lerp_color(Color32::TRANSPARENT, BORDER_HOVER, sel_t.max(hov_t));
    let text_col = lerp_color(lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t), TEXT_PRIMARY, sel_t);

    ui.painter().rect_filled(rect, CornerRadius::same(7), fill);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(7),
        Stroke::new(1.0, if resp.has_focus() { accent } else { border }),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font_semibold(11.0),
        text_col,
    );
    resp.clicked()
}

fn animated_pill(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    selected: bool,
    enabled: bool,
    accent: Color32,
) -> egui::Response {
    let id = ui.scope_id().with("anim_pill").with(id_salt);
    let sel_t = ui
        .ctx()
        .animate_bool_with_time(id, selected && enabled, 0.14);

    let text_galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(12.0),
        TEXT_PRIMARY,
    );
    let desired = Vec2::new((text_galley.size().x + 22.0).max(56.0), 28.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(desired, sense);
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(id.with("hov"), enabled && resp.hovered() && !selected, 0.12);

    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let (fill, stroke_col, text_col) = if !enabled {
        (
            Color32::from_rgb(14, 14, 16),
            Color32::from_rgb(27, 27, 31),
            Color32::from_rgb(74, 74, 81),
        )
    } else {
        let idle_fill = lerp_color(BG_INPUT, BG_CARD_HOVER, hov_t);
        let sel_fill = selected_surface(accent);
        let fill = lerp_color(idle_fill, sel_fill, sel_t);

        let idle_stroke = lerp_color(BORDER_SUBTLE, BORDER_HOVER, hov_t);
        let stroke = lerp_color(idle_stroke, control_edge(accent), sel_t);

        let text = lerp_color(lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t), accent, sel_t);
        (fill, stroke, text)
    };

    ui.painter().rect_filled(rect, CornerRadius::same(14), fill);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(14),
        Stroke::new(1.0, if resp.has_focus() { accent } else { stroke_col }),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(12.0),
        text_col,
    );

    resp
}

fn compact_segment_pill(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    label: &str,
    selected: bool,
) -> egui::Response {
    let id = ui.scope_id().with("seg_pill").with(id_salt);
    let sel_t = ui.ctx().animate_bool_with_time(id, selected, 0.14);

    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(10.8),
        TEXT_PRIMARY,
    );
    let desired = Vec2::new((galley.size().x + 14.0).max(38.0), 21.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(id.with("hov"), resp.hovered() && !selected, 0.12);

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let fill = lerp_color(
        lerp_color(BG_INPUT, BG_CARD_HOVER, hov_t),
        selected_surface(ACCENT_CYAN),
        sel_t,
    );
    let border = lerp_color(BORDER_SUBTLE, control_edge(ACCENT_CYAN), sel_t);
    let text = lerp_color(
        lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t),
        ACCENT_CYAN,
        sel_t,
    );

    ui.painter().rect_filled(rect, CornerRadius::same(10), fill);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(10),
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font_semibold(10.8),
        text,
    );
    resp
}

fn animated_switch(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    value: &mut bool,
) -> egui::Response {
    let id = ui.scope_id().with(id_salt);
    let anim = ui.ctx().animate_bool_with_time(id, *value, 0.14);
    let switch_size = Vec2::new(34.0, 18.0);
    let (rect, mut resp) = ui.allocate_exact_size(switch_size, Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if resp.clicked() {
        *value = !*value;
        resp.mark_changed();
    }

    let track_off = Color32::from_rgb(61, 61, 70);
    let track_on = Color32::from_rgb(100, 112, 232);
    let track_col = lerp_color(track_off, track_on, anim);
    let border_col = if resp.has_focus() || resp.hovered() { ACCENT_CYAN } else { track_col };

    ui.painter()
        .rect_filled(rect, CornerRadius::same(9), track_col);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(9),
        Stroke::new(1.0, border_col),
        StrokeKind::Inside,
    );

    let radius = 6.5;
    let x_off = rect.left() + radius + 2.5;
    let x_on = rect.right() - radius - 2.5;
    let knob_x = x_off + (x_on - x_off) * anim;
    let knob_col = lerp_color(Color32::from_rgb(194, 194, 203), Color32::WHITE, anim);
    ui.painter()
        .circle_filled(pos2(knob_x, rect.center().y), radius, knob_col);
    resp
}

fn inspector_collapsible_card(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    title: &str,
    collapsed_hint: &str,
    active: bool,
    add_body: impl FnOnce(&mut egui::Ui),
) {
    let mem_id = ui.scope_id().with(&id_salt).with("card_open");
    let mut is_open = ui
        .ctx()
        .data_mut(|d| d.get_temp::<bool>(mem_id).unwrap_or(false));

    let border_col = if active {
        control_edge(ACCENT_CYAN)
    } else if is_open {
        Color32::from_rgb(59, 59, 66)
    } else {
        BORDER_SUBTLE
    };

    Frame::new()
        .fill(BG_CARD)
        .corner_radius(CornerRadius::same(9))
        .stroke(Stroke::new(1.0, border_col))
        .inner_margin(Margin::symmetric(10, 5))
        .show(ui, |ui| {
            let hdr_w = ui.available_width().max(180.0);
            let hdr_h = if is_open { 20.0 } else { 29.0 };
            let (hdr_rect, hdr_resp) =
                ui.allocate_exact_size(Vec2::new(hdr_w, hdr_h), Sense::click());
            if hdr_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if hdr_resp.clicked() {
                is_open = !is_open;
                ui.ctx().data_mut(|d| d.insert_temp(mem_id, is_open));
            }

            let chevron = if is_open { "▾" } else { "▸" };
            let title_col = if active {
                ACCENT_CYAN
            } else if hdr_resp.hovered() || is_open {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY
            };
            let title_y = if is_open {
                hdr_rect.center().y
            } else {
                hdr_rect.top() + 8.0
            };
            let chev_galley = ui.painter().layout_no_wrap(
                chevron.to_string(),
                font_semibold(11.0),
                if active { ACCENT_CYAN } else { TEXT_MUTED },
            );
            ui.painter().galley(
                pos2(hdr_rect.left(), title_y - chev_galley.size().y * 0.5),
                chev_galley,
                if active { ACCENT_CYAN } else { TEXT_MUTED },
            );

            let title_galley = ui.painter().layout_no_wrap(
                title.to_string(),
                font_semibold(11.8),
                title_col,
            );
            ui.painter().galley(
                pos2(hdr_rect.left() + 14.0, title_y - title_galley.size().y * 0.5),
                title_galley,
                title_col,
            );

            if active {
                let act_galley = ui.painter().layout_no_wrap(
                    "Active".to_string(),
                    font_semibold(9.8),
                    ACCENT_CYAN,
                );
                let pill_w = act_galley.size().x + 12.0;
                let pill_rect = Rect::from_min_size(
                    pos2(hdr_rect.right() - pill_w, title_y - 8.5),
                    Vec2::new(pill_w, 17.0),
                );
                ui.painter().rect_filled(
                    pill_rect,
                    CornerRadius::same(8),
                    Color32::from_rgba_unmultiplied(56, 189, 248, 24),
                );
                ui.painter().galley(
                    pos2(
                        pill_rect.center().x - act_galley.size().x * 0.5,
                        pill_rect.center().y - act_galley.size().y * 0.5,
                    ),
                    act_galley,
                    ACCENT_CYAN,
                );
            }

            if !is_open {
                let hint_galley = ui.painter().layout_no_wrap(
                    collapsed_hint.to_string(),
                    FontId::proportional(10.4),
                    TEXT_MUTED,
                );
                ui.painter().galley(
                    pos2(
                        hdr_rect.left() + 14.0,
                        hdr_rect.bottom() - hint_galley.size().y - 1.0,
                    ),
                    hint_galley,
                    TEXT_MUTED,
                );
            }

            if is_open {
                ui.add_space(6.0);
                add_body(ui);
            }
        });
}

fn palette_height(gap: f32) -> f32 {
    // Align the viewport with the bottom of a complete command row.
    7.0 * 40.0 + 6.0 * gap
}

fn animated_toggle_row(
    ui: &mut egui::Ui,
    id_salt: &str,
    value: &mut bool,
    title: &str,
    subtitle: &str,
) -> bool {
    let mut changed = false;
    let id = ui.scope_id().with(id_salt);
    let anim = ui.ctx().animate_bool_with_time(id, *value, 0.15);

    ui.horizontal_top(|ui| {
        let switch_size = Vec2::new(40.0, 22.0);
        let (rect, resp) = ui.allocate_exact_size(switch_size, Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if resp.clicked() {
            *value = !*value;
            changed = true;
        }

        let track_off = Color32::from_rgb(61, 61, 70);
        let track_on = Color32::from_rgb(100, 112, 232);
        let track_col = lerp_color(track_off, track_on, anim);
        let border_col = if resp.has_focus() || resp.hovered() { ACCENT_CYAN } else { track_col };

        ui.painter()
            .rect_filled(rect, CornerRadius::same(11), track_col);
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(11),
            Stroke::new(1.0, border_col),
            StrokeKind::Inside,
        );

        let radius = 8.0;
        let x_off = rect.left() + radius + 3.0;
        let x_on = rect.right() - radius - 3.0;
        let knob_x = x_off + (x_on - x_off) * anim;
        let knob_col = lerp_color(Color32::from_rgb(194, 194, 203), Color32::WHITE, anim);
        ui.painter()
            .circle_filled(pos2(knob_x, rect.center().y), radius, knob_col);

        ui.add_space(8.0);
        // Explicit width-constrained text column. An unconstrained `ui.vertical` inside
        // `ui.horizontal` gets whatever sliver of width is left on the row, which collapsed
        // `Auto-Update` to 1 character per line. Reserve the full remaining row width instead
        // so the title + description always wrap naturally across the card.
        let avail_text_w = ui.available_width();
        MIN_TOGGLE_TEXT_W.with(|c| c.set(c.get().min(avail_text_w)));
        let text_w = avail_text_w.max(TOGGLE_TEXT_MIN_W);
        ui.allocate_ui_with_layout(
            Vec2::new(text_w, 0.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(text_w);
                ui.spacing_mut().item_spacing.y = 2.0;
                let lbl_resp = ui.add(
                    egui::Label::new(
                        RichText::new(title)
                            .font(FontId::proportional(13.0))
                            .strong()
                            .color(TEXT_PRIMARY),
                    )
                    .wrap()
                    .sense(Sense::click()),
                );
                if lbl_resp.hovered() {
                    ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                }
                if lbl_resp.clicked() {
                    *value = !*value;
                    changed = true;
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(subtitle)
                            .font(FontId::proportional(11.2))
                            .color(TEXT_MUTED),
                    )
                    .wrap(),
                );
            },
        );
    });

    changed
}

// Check capacity before removing the previous rule. A failed move must be a no-op.
fn move_app_rule(
    target: &mut Vec<String>,
    other: &mut Vec<String>,
    name: &str,
) -> Result<bool, ()> {
    let insert = !target.iter().any(|entry| entry == name);
    if insert {
        if target.len() >= MAX_APP_RULES {
            return Err(());
        }
        target.push(name.to_owned());
    }
    let old_len = other.len();
    other.retain(|entry| entry != name);
    Ok(insert || other.len() != old_len)
}

fn app_rule_chip_row(
    ui: &mut egui::Ui,
    id_salt: &str,
    label: &str,
    items: &[String],
    accent: Color32,
) -> Option<usize> {
    let mut remove = None;
    let max_w = ui.available_width().min(270.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
        ui.label(RichText::new(label).color(TEXT_MUTED).size(12.0));
        if items.is_empty() {
            ui.label(RichText::new("None").size(11.4).color(TEXT_MUTED));
        }
        for (i, name) in items.iter().enumerate() {
            let display = name
                .strip_prefix("title:")
                .map_or_else(|| name.clone(), |t| format!("Title • {t}"));
            let font = font_tabular(11.0);
            let galley = ui.painter().layout_no_wrap(display, font, accent);
            let size = Vec2::new((galley.size().x + 34.0).min(max_w), 24.0);
            let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
            let resp = ui.interact(rect, ui.scope_id().with((id_salt, i)), Sense::click());
            ui.painter().rect_filled(
                rect,
                10,
                accent.gamma_multiply(if resp.hovered() { 0.21 } else { 0.1 }),
            );
            let mut clip = rect;
            clip.max.x -= 24.0;
            ui.painter().with_clip_rect(clip).galley(
                pos2(rect.left() + 8.0, rect.center().y - galley.size().y * 0.5),
                galley,
                accent,
            );
            ui.painter().text(
                pos2(rect.right() - 12.0, rect.center().y),
                egui::Align2::CENTER_CENTER,
                "×",
                FontId::proportional(15.0),
                accent,
            );
            if resp
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(format!("Remove {name}"))
                .clicked()
            {
                remove = Some(i);
            }
        }
    });
    remove
}

fn discover_subtitle(ui: &mut egui::Ui, subtitle: &str, narrow: bool, sources: &str) {
    // Reserve the search controls before laying out an arbitrarily long query.
    let reserve = if narrow { 0.0 } else { 340.0 };
    let width = (ui.available_width() - reserve).max(1.0);
    let resp = ui.allocate_ui_with_layout(
        Vec2::new(width, 18.0),
        Layout::left_to_right(Align::Center),
        |ui| ui.add(
            egui::Label::new(
                RichText::new(format!("· {subtitle}"))
                    .font(FontId::proportional(12.0))
                    .color(TEXT_MUTED),
            ).truncate(),
        ),
    ).inner;
    if !sources.is_empty() {
        resp.on_hover_text(sources);
    }
}

fn responsive_grid_columns(avail_width: f32) -> usize {
    ((avail_width / 340.0).floor() as usize).clamp(2, 4)
}

fn placeholder_gradient_colors(id: &str) -> (Color32, Color32) {
    match id {
        "starfield_nebula" => (Color32::from_rgb(16, 16, 18), Color32::from_rgb(56, 20, 48)),
        _ => (Color32::from_rgb(17, 17, 19), Color32::from_rgb(26, 26, 30)),
    }
}

// =============================================================================
// WALLPAPER ENGINE-STYLE FULL-BLEED 16:9 CARDS WITH BOTTOM GRADIENT SCRIM
// =============================================================================

/// Paint full-bleed 16:9 artwork clipped mathematically to `rounding` with subtle top glass sheen.
fn paint_fullbleed_thumbnail(
    painter: &egui::Painter,
    rect: Rect,
    thumb: Option<&TextureHandle>,
    grad_a: Color32,
    grad_b: Color32,
    fallback_label: &str,
    rounding: CornerRadius,
) {
    if let Some(tex) = thumb {
        paint_rounded_image(painter, rect, tex.id(), rounding, Color32::WHITE);
    } else {
        painter.rect_filled(rect, rounding, grad_a);
        let right_half = Rect::from_min_max(pos2(rect.center().x, rect.top()), rect.max);
        painter.rect_filled(right_half, rounding, grad_b.gamma_multiply(0.78));
        painter.text(
            pos2(rect.center().x, rect.center().y - 10.0),
            Align2::CENTER_CENTER,
            fallback_label,
            FontId::proportional(11.0),
            TEXT_MUTED,
        );
    }
    paint_top_glass_highlight(painter, rect, rounding);
}

/// Smooth vertex-colored GPU gradient scrim clipped to card's bottom corners (zero banding).
fn paint_bottom_scrim(painter: &egui::Painter, rect: Rect) {
    paint_smooth_bottom_scrim(painter, rect, CornerRadius::same(12));
}

fn status_chip(painter: &egui::Painter, rect: Rect, label: &str, dot: Color32) {
    let text = painter.layout_no_wrap(label.to_owned(), font_semibold(9.5), Color32::WHITE);
    let chip = Rect::from_min_size(rect.min + Vec2::splat(9.), Vec2::new(text.size().x + 26., 20.));
    painter.rect_filled(chip, 10., Color32::from_black_alpha(180));
    painter.rect_stroke(chip, 10., Stroke::new(1., Color32::from_white_alpha(53)), StrokeKind::Inside);
    painter.circle_filled(pos2(chip.left() + 9., chip.center().y), 2.6, dot);
    painter.galley(pos2(chip.left() + 16., chip.center().y - text.size().y / 2.), text, Color32::WHITE);
}

fn paint_active_badge(painter: &egui::Painter, rect: Rect) {
    status_chip(painter, rect, "ACTIVE", ACCENT_EMERALD);
}

fn poster_edge(painter: &egui::Painter, rect: Rect, hover: f32, active: f32, accent: Color32) {
    let edge = lerp_color(BORDER_SUBTLE, Color32::from_white_alpha(108), hover);
    painter.rect_stroke(rect, 12., Stroke::new(1., lerp_color(edge, accent, active * 0.72)), StrokeKind::Inside);
    if hover > 0.01 {
        painter.rect_stroke(rect.shrink(1.), 11., Stroke::new(1., Color32::from_white_alpha((hover * 34.) as u8)), StrokeKind::Inside);
    }
}

fn poster_meta(ui: &mut egui::Ui, tier: &str, detail: &str, accent: Color32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.;
        ui.label(RichText::new(tier).font(font_semibold(10.)).color(lerp_color(accent, Color32::WHITE, 0.6)));
        if !detail.is_empty() {
            ui.add(egui::Label::new(
                RichText::new(format!("·  {detail}")).font(FontId::proportional(10.8))
                    .color(Color32::from_gray(224))
            ).truncate().selectable(false)).on_hover_text(detail);
        }
    });
}

enum ShaderCardAction {
    None,
    Apply,
    ApplyToMonitor(Option<String>),
    ToggleFavorite,
    SyncStaticFrame,
}

/// Full-bleed 16:9 Studio card for the built-in shader with smooth GPU scrim, rounded clipping,
/// favorite star toggle & right-click context menu.
fn draw_studio_shader_card(
    ui: &mut egui::Ui,
    shader: &BuiltinShader,
    thumb: Option<&TextureHandle>,
    card_w: f32,
    is_active: bool,
    is_favorite: bool,
    monitors: &[MonitorDesc],
) -> ShaderCardAction {
    let card_h = (card_w * (THUMB_HEIGHT as f32 / THUMB_WIDTH as f32)).round();
    let (g1, g2) = placeholder_gradient_colors(shader.id);
    let rounding = CornerRadius::same(12);

    let mut action = ShaderCardAction::None;

    ui.allocate_ui_with_layout(
        Vec2::new(card_w, card_h),
        Layout::top_down(Align::Min),
        |ui| {
            let (card_rect, card_resp) =
                ui.allocate_exact_size(Vec2::new(card_w, card_h), Sense::click());

            let fav_size = 24.0;
            let fav_rect = Rect::from_min_size(
                pos2(card_rect.right() - fav_size - 8.0, card_rect.top() + 8.0),
                Vec2::splat(fav_size),
            );
            let fav_resp = ui.interact(
                fav_rect,
                ui.scope_id().with("fav_shader").with(shader.id),
                Sense::click(),
            );
            let fav_hovered = fav_resp.hovered();
            let hovered = card_resp.hovered() && !fav_hovered;
            if hovered || fav_hovered {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if fav_resp.clicked() {
                action = ShaderCardAction::ToggleFavorite;
            } else if card_resp.clicked() {
                action = ShaderCardAction::Apply;
            }
            card_resp.context_menu(|ui| {
                ui.set_width(244.0);
                if context_menu_item(ui, StudioIcon::Play, "Apply to All Displays", ACCENT_CYAN) {
                    action = ShaderCardAction::ApplyToMonitor(None);
                }
                for m in monitors {
                    let lbl = format!("Apply to Display {} ({}×{})", m.index + 1, m.width, m.height);
                    if context_menu_item(ui, StudioIcon::Monitor, &lbl, ACCENT_INDIGO) {
                        action = ShaderCardAction::ApplyToMonitor(Some(m.device_name.clone()));
                    }
                }
                ui.separator();
                let fav_lbl = if is_favorite {
                    "Remove from Favorites"
                } else {
                    "Add to Favorites"
                };
                if context_menu_item(
                    ui,
                    if is_favorite {
                        StudioIcon::StarFilled
                    } else {
                        StudioIcon::Star
                    },
                    fav_lbl,
                    STUDIO_AMBER,
                ) {
                    action = ShaderCardAction::ToggleFavorite;
                }
                if context_menu_item(
                    ui,
                    StudioIcon::Monitor,
                    "Sync as Static Boot Frame",
                    ACCENT_CYAN,
                ) {
                    action = ShaderCardAction::SyncStaticFrame;
                }
            });

            let anim_id = ui.scope_id().with("studio_shader_card").with(shader.id);
            let hov_t = ui.ctx().animate_bool_with_time(anim_id, hovered, 0.14);
            let act_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("act"), is_active, 0.16);
            let fav_hov_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("fav"), fav_hovered, 0.12);

            let card_rect = card_rect.translate(Vec2::new(0., -1.5 * hov_t));
            let glow = (hov_t * 0.60).max(act_t);
            if glow > 0.02 {
                let glow_col = Color32::from_rgba_unmultiplied(
                    ACCENT_CYAN.r(),
                    ACCENT_CYAN.g(),
                    ACCENT_CYAN.b(),
                    (glow * 32.0) as u8,
                );
                ui.painter().rect_stroke(
                    card_rect.expand(1.5),
                    CornerRadius::same(13),
                    Stroke::new(1.4, glow_col),
                    StrokeKind::Outside,
                );
            }

            paint_fullbleed_thumbnail(
                ui.painter(),
                card_rect,
                thumb,
                g1,
                g2,
                "Loading preview...",
                rounding,
            );
            paint_bottom_scrim(ui.painter(), card_rect);

            poster_edge(ui.painter(), card_rect, hov_t, act_t, ACCENT_CYAN);

            if is_active {
                paint_active_badge(ui.painter(), card_rect);
            }

            // Top-right Favorite Star button (always visible if favorited, smooth fade on hover)
            let fav_vis = if is_favorite {
                1.0
            } else {
                hov_t.max(fav_hov_t)
            };
            if fav_vis > 0.04 {
                let bg_alpha = (fav_vis * 205.0) as u8;
                let fav_bg = if is_favorite {
                    Color32::from_rgba_unmultiplied(36, 26, 10, bg_alpha)
                } else {
                    Color32::from_rgba_unmultiplied(9, 9, 11, bg_alpha)
                };
                let fav_stroke = if is_favorite || fav_hovered {
                    Color32::from_rgba_unmultiplied(
                        STUDIO_AMBER.r(),
                        STUDIO_AMBER.g(),
                        STUDIO_AMBER.b(),
                        (fav_vis * 210.0) as u8,
                    )
                } else {
                    Color32::from_rgba_unmultiplied(255, 255, 255, (fav_vis * 48.0) as u8)
                };
                ui.painter()
                    .rect_filled(fav_rect, CornerRadius::same(6), fav_bg);
                ui.painter().rect_stroke(
                    fav_rect,
                    CornerRadius::same(6),
                    Stroke::new(1.0, fav_stroke),
                    StrokeKind::Inside,
                );
                let star_col = if is_favorite || fav_hovered {
                    Color32::from_rgba_unmultiplied(
                        STUDIO_AMBER.r(),
                        STUDIO_AMBER.g(),
                        STUDIO_AMBER.b(),
                        (fav_vis * 255.0) as u8,
                    )
                } else {
                    Color32::from_rgba_unmultiplied(226, 232, 240, (fav_vis * 235.0) as u8)
                };
                paint_studio_icon(
                    ui.painter(),
                    fav_rect.shrink(5.5),
                    if is_favorite {
                        StudioIcon::StarFilled
                    } else {
                        StudioIcon::Star
                    },
                    star_col,
                );
            }
            fav_resp.on_hover_text(if is_favorite {
                "Remove from Favorites"
            } else {
                "Add to Favorites"
            });

            // Overlay title + concise subtitle cleanly over bottom-left scrim
            let text_rect = Rect::from_min_max(
                pos2(card_rect.left() + 12.0, card_rect.bottom() - 44.0),
                pos2(card_rect.right() - 12., card_rect.bottom() - 5.),
            );
            let mut text_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(text_rect)
                    .layout(Layout::top_down(Align::Min)),
            );
            text_ui.spacing_mut().item_spacing.y = 1.0;
            text_ui.add(
                egui::Label::new(
                    RichText::new(shader.name)
                        .font(font_semibold(14.0))
                        .color(Color32::WHITE),
                )
                .truncate()
                .selectable(false),
            );
            poster_meta(&mut text_ui, "SHADER", shader.subtitle, ACCENT_INDIGO);
        },
    );

    action
}

enum VideoCardAction {
    Retry,
    None,
    Apply,
    ApplyToMonitor(Option<String>),
    ToggleFavorite,
    Rename,
    ShowInExplorer,
    SyncStaticFrame,
    RequestDelete,
    ConfirmDelete,
    CancelDelete,
}

/// Full-bleed 16:9 Studio card for user videos/3D scenes with smooth GPU scrim, rounded clipping,
/// live hover motion preview indicator, favorite star toggle, right-click context menu,
/// and crisp vector close button revealing inline Recycle Bin confirmation.
#[allow(clippy::too_many_arguments)]
fn draw_studio_video_card(
    ui: &mut egui::Ui,
    cw: &CustomWallpaper,
    thumb: Option<&TextureHandle>,
    failed: bool,
    card_w: f32,
    is_active: bool,
    is_favorite: bool,
    is_confirming_delete: bool,
    managed: bool,
    is_deleting: bool,
    hover_preview_active: bool,
    hover_preview_playing: bool,
    time_secs: f64,
    monitors: &[MonitorDesc],
) -> (VideoCardAction, bool) {
    let card_h = (card_w * (THUMB_HEIGHT as f32 / THUMB_WIDTH as f32)).round();
    let (g1, g2) = placeholder_gradient_colors(&cw.id);
    let rounding = CornerRadius::same(12);

    let mut action = VideoCardAction::None;
    let mut wants_preview = false;

    ui.allocate_ui_with_layout(
        Vec2::new(card_w, card_h),
        Layout::top_down(Align::Min),
        |ui| {
            let blocked = is_confirming_delete || is_deleting;
            let (card_rect, card_resp) = ui.allocate_exact_size(
                Vec2::new(card_w, card_h),
                if blocked {
                    Sense::hover()
                } else {
                    Sense::click()
                },
            );

            let del_size = 24.0;
            let del_rect = Rect::from_min_size(
                pos2(card_rect.right() - del_size - 8.0, card_rect.top() + 8.0),
                Vec2::splat(del_size),
            );
            let fav_rect = Rect::from_min_size(
                pos2(del_rect.left() - del_size - 6.0, card_rect.top() + 8.0),
                Vec2::splat(del_size),
            );
            let (del_resp, fav_resp) = if !blocked {
                (
                    Some(ui.interact(
                        del_rect,
                        ui.scope_id().with("del_wp").with(&cw.id),
                        Sense::click(),
                    )),
                    Some(ui.interact(
                        fav_rect,
                        ui.scope_id().with("fav_wp").with(&cw.id),
                        Sense::click(),
                    )),
                )
            } else {
                (None, None)
            };

            let del_hovered = del_resp.as_ref().is_some_and(|r| r.hovered());
            let fav_hovered = fav_resp.as_ref().is_some_and(|r| r.hovered());
            let card_hovered = !blocked && card_resp.hovered() && !del_hovered && !fav_hovered;
            wants_preview = card_hovered;

            if let Some(ref r) = del_resp
                && r.clicked()
            {
                action = VideoCardAction::RequestDelete;
            } else if let Some(ref r) = fav_resp
                && r.clicked()
            {
                action = VideoCardAction::ToggleFavorite;
            } else if !blocked && card_resp.clicked() {
                action = VideoCardAction::Apply;
            }

            if !blocked {
                card_resp.context_menu(|ui| {
                    ui.set_width(244.0);
                    if context_menu_item(ui, StudioIcon::Play, "Apply to All Displays", ACCENT_CYAN)
                    {
                        action = VideoCardAction::ApplyToMonitor(None);
                    }
                    for m in monitors {
                        let lbl = format!(
                            "Apply to Display {} ({}×{})",
                            m.index + 1,
                            m.width,
                            m.height
                        );
                        if context_menu_item(ui, StudioIcon::Monitor, &lbl, ACCENT_INDIGO) {
                            action = VideoCardAction::ApplyToMonitor(Some(m.device_name.clone()));
                        }
                    }
                    ui.separator();
                    let fav_lbl = if is_favorite {
                        "Remove from Favorites"
                    } else {
                        "Add to Favorites"
                    };
                    if context_menu_item(
                        ui,
                        if is_favorite {
                            StudioIcon::StarFilled
                        } else {
                            StudioIcon::Star
                        },
                        fav_lbl,
                        STUDIO_AMBER,
                    ) {
                        action = VideoCardAction::ToggleFavorite;
                    }
                    if context_menu_item(ui, StudioIcon::Edit, "Rename...", ACCENT_CYAN) {
                        action = VideoCardAction::Rename;
                    }
                    if context_menu_item(ui, StudioIcon::Folder, "Show in Explorer", ACCENT_CYAN) {
                        action = VideoCardAction::ShowInExplorer;
                    }
                    if context_menu_item(
                        ui,
                        StudioIcon::Monitor,
                        "Sync as Static Boot Frame",
                        ACCENT_CYAN,
                    ) {
                        action = VideoCardAction::SyncStaticFrame;
                    }
                    ui.separator();
                    if context_menu_item(
                        ui,
                        StudioIcon::Trash,
                        "Remove from library…",
                        ACCENT_ROSE,
                    ) {
                        action = VideoCardAction::RequestDelete;
                    }
                });
            }

            if del_hovered || fav_hovered || card_hovered {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }

            let anim_id = ui.scope_id().with("studio_video_card").with(&cw.id);
            let hov_t = ui.ctx().animate_bool_with_time(anim_id, card_hovered, 0.14);
            let act_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("act"), is_active, 0.16);
            let del_hov_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("del"), del_hovered, 0.12);
            let fav_hov_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("fav"), fav_hovered, 0.12);

            let card_rect = card_rect.translate(Vec2::new(0., -1.5 * hov_t));
            let glow = (hov_t * 0.60).max(act_t);
            if glow > 0.02 && !blocked {
                let glow_col = Color32::from_rgba_unmultiplied(
                    ACCENT_CYAN.r(),
                    ACCENT_CYAN.g(),
                    ACCENT_CYAN.b(),
                    (glow * 32.0) as u8,
                );
                ui.painter().rect_stroke(
                    card_rect.expand(1.5),
                    CornerRadius::same(13),
                    Stroke::new(1.4, glow_col),
                    StrokeKind::Outside,
                );
            }

            let loading_hint = match cw.kind {
                CustomWallpaperKind::Scene3D | CustomWallpaperKind::Parallax3D => {
                    "Rendering 3D preview..."
                }
                CustomWallpaperKind::Web3D => "Loading 3D Web preview...",
                CustomWallpaperKind::Image => "Loading image...",
                _ => "Loading video frame...",
            };
            paint_fullbleed_thumbnail(
                ui.painter(),
                card_rect,
                thumb,
                g1,
                g2,
                if failed { "" } else { loading_hint },
                rounding,
            );

            if is_deleting {
                ui.painter().rect_filled(
                    card_rect,
                    rounding,
                    Color32::from_rgba_unmultiplied(9, 9, 11, 228),
                );
                ui.painter().rect_stroke(
                    card_rect,
                    rounding,
                    Stroke::new(1.3, ACCENT_ROSE.linear_multiply(0.65)),
                    StrokeKind::Inside,
                );
                let overlay_rect = card_rect.shrink(12.0);
                let mut ov = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(overlay_rect)
                        .layout(Layout::top_down(Align::Center)),
                );
                let top_pad = ((overlay_rect.height() - 44.0) * 0.5).max(4.0);
                ov.add_space(top_pad);
                ov.spinner();
                ov.add_space(6.0);
                ov.label(
                    RichText::new("Removing wallpaper...")
                        .font(font_semibold(11.8))
                        .color(TEXT_SECONDARY),
                );
            } else if is_confirming_delete {
                ui.painter().rect_filled(
                    card_rect,
                    rounding,
                    Color32::from_rgba_unmultiplied(9, 9, 11, 238),
                );
                ui.painter().rect_stroke(
                    card_rect,
                    rounding,
                    Stroke::new(1.6, ACCENT_ROSE),
                    StrokeKind::Inside,
                );

                let compact_ov = card_rect.height() < 135.0;
                let overlay_rect = card_rect.shrink(if compact_ov { 8.0 } else { 12.0 });
                let mut overlay_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(overlay_rect)
                        .layout(Layout::top_down(Align::Center)),
                );
                let top_pad = ((overlay_rect.height() - if compact_ov { 64.0 } else { 78.0 }) * 0.5)
                    .max(4.0);
                overlay_ui.add_space(top_pad);
                overlay_ui.label(
                    RichText::new(removal_prompt(managed).0)
                    .font(font_semibold(if compact_ov { 11.2 } else { 12.2 }))
                    .color(TEXT_PRIMARY),
                );
                let del_meta = card_delete_context(cw, is_active);
                overlay_ui.add(
                    egui::Label::new(
                        RichText::new(del_meta)
                            .font(FontId::proportional(if compact_ov { 9.5 } else { 10.2 }))
                            .color(TEXT_MUTED),
                    )
                    .truncate()
                    .selectable(false),
                );
                overlay_ui.add_space(if compact_ov { 6.0 } else { 10.0 });
                overlay_ui.horizontal(|ui| {
                    let avail = overlay_rect.width();
                    let spacing = 6.0;
                    let confirm_w = ((avail - spacing) * 0.58).floor().clamp(72.0, 110.0);
                    let cancel_w = ((avail - spacing) * 0.38).floor().clamp(50.0, 68.0);
                    let btns_w = confirm_w + cancel_w + spacing;
                    let left_pad = ((ui.available_width() - btns_w) * 0.5).max(0.0);
                    ui.add_space(left_pad);
                    ui.spacing_mut().item_spacing.x = spacing;

                    let confirm_lbl = removal_prompt(managed).1;
                    let confirm_btn = egui::Button::new(
                        RichText::new(confirm_lbl)
                            .font(font_semibold(11.0))
                            .color(Color32::WHITE),
                    )
                    .fill(ACCENT_ROSE)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(confirm_w, 26.0));

                    if ui.add(confirm_btn).clicked() {
                        action = VideoCardAction::ConfirmDelete;
                    }

                    let cancel_btn = egui::Button::new(
                        RichText::new("Cancel").size(11.0).color(TEXT_PRIMARY),
                    )
                    .fill(Color32::from_rgb(32, 32, 37))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(cancel_w, 26.0));

                    if ui.add(cancel_btn).clicked() {
                        action = VideoCardAction::CancelDelete;
                    }
                });
            } else {
                paint_bottom_scrim(ui.painter(), card_rect);

                poster_edge(ui.painter(), card_rect, hov_t, act_t, ACCENT_CYAN);

                if is_active {
                    paint_active_badge(ui.painter(), card_rect);
                }

                let badge_lbl = cw
                    .verified_tier_tag()
                    .unwrap_or_else(|| cw.kind.badge_label().to_string());
                let kind_col = match badge_lbl.as_str() {
                    "TRUE 4K" | "4K" => ACCENT_CYAN,
                    "2K" => ACCENT_INDIGO,
                    s if s.ends_with('p') => ACCENT_EMERALD,
                    _ => match cw.kind {
                        CustomWallpaperKind::YouTubeVideo => ACCENT_CYAN,
                        CustomWallpaperKind::Video | CustomWallpaperKind::Image => ACCENT_EMERALD,
                        CustomWallpaperKind::Scene3D | CustomWallpaperKind::Parallax3D => {
                            ACCENT_VIOLET
                        }
                        CustomWallpaperKind::Web3D => ACCENT_CYAN,
                    },
                };

                // Crisp top-right Favorite Star button (just left of the Close/Delete button)
                let fav_vis = if is_favorite {
                    1.0
                } else {
                    hov_t.max(fav_hov_t).max(del_hov_t * 0.85)
                };
                if let Some(r) = fav_resp {
                    if fav_vis > 0.04 {
                        let bg_alpha = (fav_vis * 205.0) as u8;
                        let fav_bg = if is_favorite {
                            Color32::from_rgba_unmultiplied(36, 26, 10, bg_alpha)
                        } else {
                            Color32::from_rgba_unmultiplied(9, 9, 11, bg_alpha)
                        };
                        let fav_stroke = if is_favorite || fav_hovered {
                            Color32::from_rgba_unmultiplied(
                                STUDIO_AMBER.r(),
                                STUDIO_AMBER.g(),
                                STUDIO_AMBER.b(),
                                (fav_vis * 210.0) as u8,
                            )
                        } else {
                            Color32::from_rgba_unmultiplied(255, 255, 255, (fav_vis * 48.0) as u8)
                        };
                        ui.painter()
                            .rect_filled(fav_rect, CornerRadius::same(6), fav_bg);
                        ui.painter().rect_stroke(
                            fav_rect,
                            CornerRadius::same(6),
                            Stroke::new(1.0, fav_stroke),
                            StrokeKind::Inside,
                        );
                        let star_col = if is_favorite || fav_hovered {
                            Color32::from_rgba_unmultiplied(
                                STUDIO_AMBER.r(),
                                STUDIO_AMBER.g(),
                                STUDIO_AMBER.b(),
                                (fav_vis * 255.0) as u8,
                            )
                        } else {
                            Color32::from_rgba_unmultiplied(226, 232, 240, (fav_vis * 235.0) as u8)
                        };
                        paint_studio_icon(
                            ui.painter(),
                            fav_rect.shrink(5.5),
                            if is_favorite {
                                StudioIcon::StarFilled
                            } else {
                                StudioIcon::Star
                            },
                            star_col,
                        );
                    }
                    r.on_hover_text(if is_favorite {
                        "Remove from Favorites"
                    } else {
                        "Add to Favorites"
                    });
                }

                // Crisp top-right vector close/delete button (reveals smoothly on hover so artwork breathes)
                let del_vis = hov_t.max(del_hov_t).max(fav_hov_t * 0.85);
                if del_vis > 0.04 {
                    let del_bg = lerp_color(
                        Color32::from_rgba_unmultiplied(9, 9, 11, (del_vis * 205.0) as u8),
                        Color32::from_rgba_unmultiplied(244, 63, 94, (del_vis * 240.0) as u8),
                        del_hov_t,
                    );
                    let del_stroke = lerp_color(
                        Color32::from_rgba_unmultiplied(255, 255, 255, (del_vis * 48.0) as u8),
                        Color32::from_rgba_unmultiplied(
                            ACCENT_ROSE.r(),
                            ACCENT_ROSE.g(),
                            ACCENT_ROSE.b(),
                            (del_vis * 255.0) as u8,
                        ),
                        del_hov_t,
                    );
                    ui.painter()
                        .rect_filled(del_rect, CornerRadius::same(6), del_bg);
                    ui.painter().rect_stroke(
                        del_rect,
                        CornerRadius::same(6),
                        Stroke::new(1.0, del_stroke),
                        StrokeKind::Inside,
                    );
                    let ic_col = lerp_color(TEXT_PRIMARY, Color32::WHITE, del_hov_t);
                    paint_studio_icon(
                        ui.painter(),
                        del_rect.shrink(6.0),
                        StudioIcon::Close,
                        Color32::from_rgba_unmultiplied(
                            ic_col.r(),
                            ic_col.g(),
                            ic_col.b(),
                            (del_vis * 255.0) as u8,
                        ),
                    );
                }
                if let Some(r) = del_resp {
                    r.on_hover_text("Remove from library. Managed files go to the Recycle Bin.");
                }

                // Overlay title (+ subtle 6px breathing cyan preview dot) + verified specs over bottom-left scrim
                let text_rect = Rect::from_min_max(
                    pos2(card_rect.left() + 12.0, card_rect.bottom() - 44.0),
                    pos2(card_rect.right() - 12., card_rect.bottom() - 5.),
                );
                let mut text_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(text_rect)
                        .layout(Layout::top_down(Align::Min)),
                );
                text_ui.spacing_mut().item_spacing.y = 1.0;
                text_ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if hover_preview_active {
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                        paint_preview_breathing_dot(
                            ui.painter(),
                            dot_rect.center(),
                            hover_preview_playing,
                            time_secs,
                        );
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(&cw.name)
                                .font(font_semibold(14.0))
                                .color(Color32::WHITE),
                        )
                        .truncate()
                        .selectable(false),
                    )
                    .on_hover_text(&cw.name);
                });
                let mut details = Vec::new();
                if let Some(fps) = cw.video_fps.filter(|&n| n > 0) {
                    details.push(format!("{fps} FPS"));
                }
                if let Some(size) = cw.file_size_bytes.filter(|&n| n > 0) {
                    details.push(format_storage_bytes(size));
                }
                if details.is_empty() {
                    details.push(cw.description.clone());
                }
                poster_meta(&mut text_ui, &badge_lbl, &details.join(" · "), kind_col);
                if failed && thumb.is_none() {
                    let center = card_rect.center() - Vec2::new(0., 7.);
                    ui.painter().text(center - Vec2::new(23., 0.), Align2::CENTER_CENTER,
                        "Preview unavailable", FontId::proportional(11.), TEXT_MUTED);
                    let retry = Rect::from_center_size(center + Vec2::new(56., 0.), Vec2::new(44., 20.));
                    let response = ui.interact(retry, ui.make_persistent_id(("retry", &cw.id)), Sense::click())
                        .on_hover_cursor(CursorIcon::PointingHand);
                    ui.painter().rect_filled(retry, 5., if response.hovered() { BG_CARD_HOVER } else { BG_CARD });
                    ui.painter().text(retry.center(), Align2::CENTER_CENTER, "Retry", font_semibold(11.), ACCENT_CYAN);
                    if response.clicked() { action = VideoCardAction::Retry; }
                }
            }
        },
    );

    (action, wants_preview)
}

fn paint_installed_badge(painter: &egui::Painter, rect: Rect) {
    status_chip(painter, rect, "SAVED", ACCENT_CYAN);
}

fn paint_skeleton_placeholder(
    painter: &egui::Painter,
    rect: Rect,
    rounding: CornerRadius,
    time_secs: f64,
) {
    let pulse = ((time_secs * 2.4).sin() as f32 * 0.5 + 0.5).clamp(0.0, 1.0);
    let bg = lerp_color(
        Color32::from_rgb(17, 17, 19),
        Color32::from_rgb(26, 26, 30),
        pulse,
    );
    painter.rect_filled(rect, rounding, bg);
    painter.rect_stroke(
        rect,
        rounding,
        Stroke::new(1.0, BORDER_PANEL),
        StrokeKind::Inside,
    );

}

enum DiscoverCardAction {
    None,
    DownloadAndApply,
    ApplyInstalled,
    ApplyInstalledToMonitor(Option<String>),
    ToggleFavoriteInstalled,
    RenameInstalled,
    ShowInstalledInExplorer,
    SyncStaticFrameInstalled,
    CancelDownload,
    RequestDelete,
    ConfirmDelete,
    CancelDelete,
}

#[allow(clippy::too_many_arguments)]
fn draw_discover_card(
    ui: &mut egui::Ui,
    item: &DiscoverItem,
    thumb: Option<&TextureHandle>,
    card_w: f32,
    installed: Option<&CustomWallpaper>,
    is_active: bool,
    is_favorite: bool,
    is_confirming_delete: bool,
    managed: bool,
    is_deleting: bool,
    hover_preview_active: bool,
    hover_preview_playing: bool,
    selected_quality: DiscoverQuality,
    downloading: Option<(f32, &str)>,
    time_secs: f64,
    monitors: &[MonitorDesc],
) -> (DiscoverCardAction, bool) {
    let is_installed = installed.is_some();
    let card_h = (card_w * (THUMB_HEIGHT as f32 / THUMB_WIDTH as f32)).round();
    let rounding = CornerRadius::same(12);
    let mut action = DiscoverCardAction::None;
    let mut wants_preview = false;

    ui.allocate_ui_with_layout(
        Vec2::new(card_w, card_h),
        Layout::top_down(Align::Min),
        |ui| {
            let is_downloading = downloading.is_some();
            let blocked = is_downloading || is_confirming_delete || is_deleting;
            let sense = if blocked {
                Sense::hover()
            } else {
                Sense::click()
            };
            let (card_rect, card_resp) = ui.allocate_exact_size(Vec2::new(card_w, card_h), sense);

            // Crisp top-right vector close/delete + favorite star buttons on already-installed Discover cards
            let del_size = 24.0;
            let del_rect = Rect::from_min_size(
                pos2(card_rect.right() - del_size - 8.0, card_rect.top() + 8.0),
                Vec2::splat(del_size),
            );
            let fav_rect = Rect::from_min_size(
                pos2(del_rect.left() - del_size - 6.0, card_rect.top() + 8.0),
                Vec2::splat(del_size),
            );
            let (del_resp, fav_resp) = if is_installed && !blocked {
                (
                    Some(ui.interact(
                        del_rect,
                        ui.scope_id().with("del_disc").with(&item.id),
                        Sense::click(),
                    )),
                    Some(ui.interact(
                        fav_rect,
                        ui.scope_id().with("fav_disc").with(&item.id),
                        Sense::click(),
                    )),
                )
            } else {
                (None, None)
            };

            let del_hovered = del_resp.as_ref().is_some_and(|r| r.hovered());
            let fav_hovered = fav_resp.as_ref().is_some_and(|r| r.hovered());
            let hovered = !blocked && card_resp.hovered() && !del_hovered && !fav_hovered;
            wants_preview = hovered;

            if del_hovered || fav_hovered || hovered {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if let Some(ref r) = del_resp
                && r.clicked()
            {
                action = DiscoverCardAction::RequestDelete;
            } else if let Some(ref r) = fav_resp
                && r.clicked()
            {
                action = DiscoverCardAction::ToggleFavoriteInstalled;
            } else if !blocked && card_resp.clicked() {
                action = if is_installed {
                    DiscoverCardAction::ApplyInstalled
                } else {
                    DiscoverCardAction::DownloadAndApply
                };
            }

            if is_installed && !blocked {
                card_resp.context_menu(|ui| {
                    ui.set_width(244.0);
                    if context_menu_item(ui, StudioIcon::Play, "Apply to All Displays", ACCENT_CYAN)
                    {
                        action = DiscoverCardAction::ApplyInstalledToMonitor(None);
                    }
                    for m in monitors {
                        let lbl = format!(
                            "Apply to Display {} ({}×{})",
                            m.index + 1,
                            m.width,
                            m.height
                        );
                        if context_menu_item(ui, StudioIcon::Monitor, &lbl, ACCENT_INDIGO) {
                            action = DiscoverCardAction::ApplyInstalledToMonitor(Some(
                                m.device_name.clone(),
                            ));
                        }
                    }
                    ui.separator();
                    let fav_lbl = if is_favorite {
                        "Remove from Favorites"
                    } else {
                        "Add to Favorites"
                    };
                    if context_menu_item(
                        ui,
                        if is_favorite {
                            StudioIcon::StarFilled
                        } else {
                            StudioIcon::Star
                        },
                        fav_lbl,
                        STUDIO_AMBER,
                    ) {
                        action = DiscoverCardAction::ToggleFavoriteInstalled;
                    }
                    if context_menu_item(ui, StudioIcon::Edit, "Rename...", ACCENT_CYAN) {
                        action = DiscoverCardAction::RenameInstalled;
                    }
                    if context_menu_item(ui, StudioIcon::Folder, "Show in Explorer", ACCENT_CYAN) {
                        action = DiscoverCardAction::ShowInstalledInExplorer;
                    }
                    if context_menu_item(
                        ui,
                        StudioIcon::Monitor,
                        "Sync as Static Boot Frame",
                        ACCENT_CYAN,
                    ) {
                        action = DiscoverCardAction::SyncStaticFrameInstalled;
                    }
                    ui.separator();
                    if context_menu_item(
                        ui,
                        StudioIcon::Trash,
                        "Remove from library…",
                        ACCENT_ROSE,
                    ) {
                        action = DiscoverCardAction::RequestDelete;
                    }
                });
            }

            let anim_id = ui.scope_id().with("discover_card").with(&item.id);
            let hov_t = ui.ctx().animate_bool_with_time(anim_id, hovered, 0.14);
            let act_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("act"), is_active, 0.16);
            let del_hov_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("del"), del_hovered, 0.12);
            let fav_hov_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("fav"), fav_hovered, 0.12);

            let card_rect = card_rect.translate(Vec2::new(0., -1.5 * hov_t));
            let glow = (hov_t * 0.60).max(act_t);
            if glow > 0.02 && !blocked {
                let glow_base = if is_installed && !is_active {
                    ACCENT_EMERALD
                } else {
                    ACCENT_CYAN
                };
                let glow_col = Color32::from_rgba_unmultiplied(
                    glow_base.r(),
                    glow_base.g(),
                    glow_base.b(),
                    (glow * 54.0) as u8,
                );
                ui.painter().rect_stroke(
                    card_rect.expand(1.5),
                    CornerRadius::same(13),
                    Stroke::new(1.4, glow_col),
                    StrokeKind::Outside,
                );
            }

            // Rounded-clipped full-bleed thumbnail or smooth animated skeleton while fetching
            if let Some(tex) = thumb {
                paint_rounded_image(ui.painter(), card_rect, tex.id(), rounding, Color32::WHITE);
                paint_top_glass_highlight(ui.painter(), card_rect, rounding);
            } else {
                paint_skeleton_placeholder(ui.painter(), card_rect, rounding, time_secs);
            }

            if is_deleting {
                ui.painter().rect_filled(
                    card_rect,
                    rounding,
                    Color32::from_rgba_unmultiplied(9, 9, 11, 228),
                );
                ui.painter().rect_stroke(
                    card_rect,
                    rounding,
                    Stroke::new(1.3, ACCENT_ROSE.linear_multiply(0.65)),
                    StrokeKind::Inside,
                );
                let overlay_rect = card_rect.shrink(12.0);
                let mut ov = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(overlay_rect)
                        .layout(Layout::top_down(Align::Center)),
                );
                let top_pad = ((overlay_rect.height() - 44.0) * 0.5).max(4.0);
                ov.add_space(top_pad);
                ov.spinner();
                ov.add_space(6.0);
                ov.label(
                    RichText::new("Removing wallpaper...")
                        .font(font_semibold(11.8))
                        .color(TEXT_SECONDARY),
                );
            } else if is_confirming_delete {
                ui.painter().rect_filled(
                    card_rect,
                    rounding,
                    Color32::from_rgba_unmultiplied(9, 9, 11, 238),
                );
                ui.painter().rect_stroke(
                    card_rect,
                    rounding,
                    Stroke::new(1.6, ACCENT_ROSE),
                    StrokeKind::Inside,
                );

                let compact_ov = card_rect.height() < 135.0;
                let overlay_rect = card_rect.shrink(if compact_ov { 8.0 } else { 12.0 });
                let mut overlay_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(overlay_rect)
                        .layout(Layout::top_down(Align::Center)),
                );
                let top_pad = ((overlay_rect.height() - if compact_ov { 64.0 } else { 78.0 }) * 0.5)
                    .max(4.0);
                overlay_ui.add_space(top_pad);
                overlay_ui.label(
                    RichText::new(removal_prompt(managed).0)
                        .font(font_semibold(if compact_ov { 11.2 } else { 12.2 }))
                        .color(TEXT_PRIMARY),
                );
                if let Some(cw) = installed {
                    let del_meta = card_delete_context(cw, is_active);
                    overlay_ui.add(
                        egui::Label::new(
                            RichText::new(del_meta)
                                .font(FontId::proportional(if compact_ov { 9.5 } else { 10.2 }))
                                .color(TEXT_MUTED),
                        )
                        .truncate()
                        .selectable(false),
                    );
                }
                overlay_ui.add_space(if compact_ov { 6.0 } else { 10.0 });
                overlay_ui.horizontal(|ui| {
                    let avail = overlay_rect.width();
                    let spacing = 6.0;
                    let confirm_w = ((avail - spacing) * 0.58).floor().clamp(72.0, 110.0);
                    let cancel_w = ((avail - spacing) * 0.38).floor().clamp(50.0, 68.0);
                    let btns_w = confirm_w + cancel_w + spacing;
                    let left_pad = ((ui.available_width() - btns_w) * 0.5).max(0.0);
                    ui.add_space(left_pad);
                    ui.spacing_mut().item_spacing.x = spacing;

                    let confirm_lbl = removal_prompt(managed).1;
                    let confirm_btn = egui::Button::new(
                        RichText::new(confirm_lbl)
                            .font(font_semibold(11.0))
                            .color(Color32::WHITE),
                    )
                    .fill(ACCENT_ROSE)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(confirm_w, 26.0));

                    if ui.add(confirm_btn).clicked() {
                        action = DiscoverCardAction::ConfirmDelete;
                    }

                    let cancel_btn = egui::Button::new(
                        RichText::new("Cancel").size(11.0).color(TEXT_PRIMARY),
                    )
                    .fill(Color32::from_rgb(32, 32, 37))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(cancel_w, 26.0));

                    if ui.add(cancel_btn).clicked() {
                        action = DiscoverCardAction::CancelDelete;
                    }
                });
            } else if let Some((progress, status)) = downloading {
                // Live in-card download overlay with tabular MB + MB/s progress and Cancel button
                ui.painter().rect_filled(
                    card_rect,
                    rounding,
                    Color32::from_rgba_unmultiplied(8, 12, 22, 224),
                );
                ui.painter().rect_stroke(
                    card_rect,
                    rounding,
                    Stroke::new(1.5, ACCENT_CYAN),
                    StrokeKind::Inside,
                );

                let compact_ov = card_rect.height() < 135.0;
                let overlay_rect = card_rect.shrink(if compact_ov { 8.0 } else { 14.0 });
                let mut ov = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(overlay_rect)
                        .layout(Layout::top_down(Align::Center)),
                );
                let top_pad = ((overlay_rect.height() - if compact_ov { 74.0 } else { 88.0 }) * 0.5)
                    .max(2.0);
                ov.add_space(top_pad);
                ov.add(
                    egui::Label::new(
                        RichText::new(&item.title)
                            .font(font_semibold(if compact_ov { 11.5 } else { 12.5 }))
                            .color(Color32::WHITE),
                    )
                    .truncate()
                    .selectable(false),
                );
                ov.add_space(if compact_ov { 4.0 } else { 6.0 });
                ov.add(
                    egui::ProgressBar::new(progress.clamp(0.0, 1.0))
                        .desired_height(6.0)
                        .fill(ACCENT_CYAN)
                        .animate(true),
                );
                ov.add_space(if compact_ov { 4.0 } else { 6.0 });
                ov.add(
                    egui::Label::new(
                        RichText::new(status)
                            .font(font_tabular(10.0))
                            .color(ACCENT_CYAN),
                    )
                    .truncate()
                    .selectable(false),
                );
                ov.add_space(if compact_ov { 5.0 } else { 8.0 });
                let cancel_btn = egui::Button::new(
                    RichText::new("Cancel")
                        .font(font_semibold(11.0))
                        .color(ACCENT_ROSE),
                )
                .fill(Color32::from_rgb(28, 20, 30))
                .stroke(Stroke::new(1.0, ACCENT_ROSE.linear_multiply(0.8)))
                .corner_radius(CornerRadius::same(6))
                .min_size(Vec2::new(78.0, 24.0));
                if ov.add(cancel_btn).clicked() {
                    action = DiscoverCardAction::CancelDownload;
                }
            } else {
                paint_bottom_scrim(ui.painter(), card_rect);

                let border_target = if is_installed && !is_active {
                    ACCENT_EMERALD
                } else {
                    ACCENT_CYAN
                };
                poster_edge(ui.painter(), card_rect, hov_t, act_t, border_target);

                // Single top-left status pill only (`ACTIVE` or `INSTALLED`) — zero stacked pills!
                if is_active {
                    paint_active_badge(ui.painter(), card_rect);
                } else if is_installed {
                    paint_installed_badge(ui.painter(), card_rect);
                }

                // Crisp top-right Favorite Star button on installed Discover cards
                if let Some(r) = fav_resp {
                    let fav_vis = if is_favorite {
                        1.0
                    } else {
                        hov_t.max(fav_hov_t).max(del_hov_t * 0.85)
                    };
                    if fav_vis > 0.04 {
                        let bg_alpha = (fav_vis * 205.0) as u8;
                        let fav_bg = if is_favorite {
                            Color32::from_rgba_unmultiplied(36, 26, 10, bg_alpha)
                        } else {
                            Color32::from_rgba_unmultiplied(9, 9, 11, bg_alpha)
                        };
                        let fav_stroke = if is_favorite || fav_hovered {
                            Color32::from_rgba_unmultiplied(
                                STUDIO_AMBER.r(),
                                STUDIO_AMBER.g(),
                                STUDIO_AMBER.b(),
                                (fav_vis * 210.0) as u8,
                            )
                        } else {
                            Color32::from_rgba_unmultiplied(255, 255, 255, (fav_vis * 48.0) as u8)
                        };
                        ui.painter()
                            .rect_filled(fav_rect, CornerRadius::same(6), fav_bg);
                        ui.painter().rect_stroke(
                            fav_rect,
                            CornerRadius::same(6),
                            Stroke::new(1.0, fav_stroke),
                            StrokeKind::Inside,
                        );
                        let star_col = if is_favorite || fav_hovered {
                            Color32::from_rgba_unmultiplied(
                                STUDIO_AMBER.r(),
                                STUDIO_AMBER.g(),
                                STUDIO_AMBER.b(),
                                (fav_vis * 255.0) as u8,
                            )
                        } else {
                            Color32::from_rgba_unmultiplied(226, 232, 240, (fav_vis * 235.0) as u8)
                        };
                        paint_studio_icon(
                            ui.painter(),
                            fav_rect.shrink(5.5),
                            if is_favorite {
                                StudioIcon::StarFilled
                            } else {
                                StudioIcon::Star
                            },
                            star_col,
                        );
                    }
                    r.on_hover_text(if is_favorite {
                        "Remove from Favorites"
                    } else {
                        "Add to Favorites"
                    });
                }

                // Crisp top-right vector close/delete button on installed Discover cards (hover-only)
                if let Some(r) = del_resp {
                    let del_vis = hov_t.max(del_hov_t).max(fav_hov_t * 0.85);
                    if del_vis > 0.04 {
                        let del_bg = lerp_color(
                            Color32::from_rgba_unmultiplied(9, 9, 11, (del_vis * 205.0) as u8),
                            Color32::from_rgba_unmultiplied(244, 63, 94, (del_vis * 240.0) as u8),
                            del_hov_t,
                        );
                        let del_stroke = lerp_color(
                            Color32::from_rgba_unmultiplied(255, 255, 255, (del_vis * 48.0) as u8),
                            Color32::from_rgba_unmultiplied(
                                ACCENT_ROSE.r(),
                                ACCENT_ROSE.g(),
                                ACCENT_ROSE.b(),
                                (del_vis * 255.0) as u8,
                            ),
                            del_hov_t,
                        );
                        ui.painter()
                            .rect_filled(del_rect, CornerRadius::same(6), del_bg);
                        ui.painter().rect_stroke(
                            del_rect,
                            CornerRadius::same(6),
                            Stroke::new(1.0, del_stroke),
                            StrokeKind::Inside,
                        );
                        let ic_col = lerp_color(TEXT_PRIMARY, Color32::WHITE, del_hov_t);
                        paint_studio_icon(
                            ui.painter(),
                            del_rect.shrink(6.0),
                            StudioIcon::Close,
                            Color32::from_rgba_unmultiplied(
                                ic_col.r(),
                                ic_col.g(),
                                ic_col.b(),
                                (del_vis * 255.0) as u8,
                            ),
                        );
                    }
                    r.on_hover_text("Remove from library. Managed files go to the Recycle Bin.");
                }

                // Installed cards display real verified ground-truth specs (`TRUE 4K` / `2K` / `{h}p`);
                // uninstalled cards dynamically reflect the active Download Quality target (`4K` vs `1080p`).
                let (card_badge, card_badge_col) = if let Some(cw) = installed {
                    let lbl = cw
                        .verified_tier_tag()
                        .unwrap_or_else(|| item.quality_badge.clone());
                    let col = match lbl.as_str() {
                        "TRUE 4K" | "4K" => ACCENT_CYAN,
                        "2K" => ACCENT_INDIGO,
                        _ => ACCENT_EMERALD,
                    };
                    (lbl, col)
                } else if !selected_quality.resolution.is_4k() {
                    ("1080p".to_string(), ACCENT_EMERALD)
                } else if item.has_4k {
                    ("4K".to_string(), ACCENT_CYAN)
                } else if item.has_2k {
                    ("2K".to_string(), ACCENT_INDIGO)
                } else {
                    ("1080p".to_string(), ACCENT_EMERALD)
                };

                // Smooth hover pill (`Download & Apply` with vector icon, or `Apply Now`).
                // When a live motion preview is actively playing, soften opacity slightly so
                // the user can enjoy the moving artwork cleanly while keeping click-to-apply clear.
                if hov_t > 0.04 {
                    let pill_label = if is_active {
                        "Active Wallpaper"
                    } else if is_installed {
                        "Apply Now"
                    } else {
                        "Download & Apply"
                    };
                    let pill_w = if is_active {
                        128.0
                    } else if is_installed {
                        112.0
                    } else {
                        150.0
                    };
                    let pill_y = if card_rect.height() < 128. {
                        card_rect.center().y - 7.
                    } else if hover_preview_playing {
                        card_rect.bottom() - 63.0
                    } else {
                        card_rect.center().y - 8.0
                    };
                    let pill_rect = Rect::from_center_size(
                        pos2(card_rect.center().x, pill_y),
                        Vec2::new(pill_w, 28.0),
                    );
                    let a = (hov_t * if hover_preview_playing { 210.0 } else { 242.0 }) as u8;
                    if is_installed {
                        ui.painter().rect_filled(
                            pill_rect,
                            CornerRadius::same(14),
                            Color32::from_rgba_unmultiplied(8, 22, 20, a),
                        );
                        ui.painter().rect_stroke(
                            pill_rect,
                            CornerRadius::same(14),
                            Stroke::new(
                                1.2,
                                Color32::from_rgba_unmultiplied(
                                    ACCENT_EMERALD.r(),
                                    ACCENT_EMERALD.g(),
                                    ACCENT_EMERALD.b(),
                                    a,
                                ),
                            ),
                            StrokeKind::Inside,
                        );
                        let fg = Color32::from_rgba_unmultiplied(
                            ACCENT_EMERALD.r(),
                            ACCENT_EMERALD.g(),
                            ACCENT_EMERALD.b(),
                            a,
                        );
                        ui.painter().text(
                            pill_rect.center(),
                            Align2::CENTER_CENTER,
                            pill_label,
                            font_semibold(11.4),
                            fg,
                        );
                    } else {
                        ui.painter().rect_filled(
                            pill_rect,
                            CornerRadius::same(14),
                            Color32::from_rgba_unmultiplied(
                                ACCENT_CYAN.r(),
                                ACCENT_CYAN.g(),
                                ACCENT_CYAN.b(),
                                a,
                            ),
                        );
                        let dark_fg = Color32::from_rgba_unmultiplied(9, 9, 11, a);
                        let cta_galley = ui.painter().layout_no_wrap(
                            pill_label.to_string(),
                            font_semibold(11.4),
                            dark_fg,
                        );
                        let icon_sz = 13.0;
                        let gap = 6.0;
                        let group_w = icon_sz + gap + cta_galley.size().x;
                        let start_x = pill_rect.center().x - group_w * 0.5;
                        let dl_ic = Rect::from_center_size(
                            pos2(start_x + icon_sz * 0.5, pill_rect.center().y),
                            Vec2::splat(icon_sz),
                        );
                        paint_studio_icon(ui.painter(), dl_ic, StudioIcon::Download, dark_fg);
                        ui.painter().galley(
                            pos2(
                                start_x + icon_sz + gap,
                                pill_rect.center().y - cta_galley.size().y * 0.5,
                            ),
                            cta_galley,
                            dark_fg,
                        );
                    }
                }

                // Bottom-left title (+ subtle 6px breathing cyan preview dot) + honest specs over scrim
                let text_rect = Rect::from_min_max(
                    pos2(card_rect.left() + 12.0, card_rect.bottom() - 44.0),
                    pos2(card_rect.right() - 12., card_rect.bottom() - 5.),
                );
                let mut text_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(text_rect)
                        .layout(Layout::top_down(Align::Min)),
                );
                text_ui.spacing_mut().item_spacing.y = 1.0;
                text_ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if hover_preview_active {
                        let (dot_rect, _) =
                            ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
                        paint_preview_breathing_dot(
                            ui.painter(),
                            dot_rect.center(),
                            hover_preview_playing,
                            time_secs,
                        );
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(&item.title)
                                .font(font_semibold(14.0))
                                .color(Color32::WHITE),
                        )
                        .truncate()
                        .selectable(false),
                    )
                    .on_hover_text(&item.title);
                });
                let sub = if let Some(cw) = installed {
                    cw.verified_specs_badge()
                        .unwrap_or_else(|| "Saved in My Wallpapers · Click to apply".to_string())
                } else if !selected_quality.resolution.is_4k() {
                    if item.size_1080p_mb > 0.1 {
                        format!(
                            "1080p · {} FPS · {:.1} MB · {}",
                            item.fps, item.size_1080p_mb, item.category
                        )
                    } else {
                        format!("1080p Full HD · {} FPS · {}", item.fps, item.category)
                    }
                } else if item.has_4k {
                    if item.size_4k_mb > 0.1 {
                        format!(
                            "4K UHD · {} FPS · {:.1} MB · {}",
                            item.fps, item.size_4k_mb, item.category
                        )
                    } else {
                        format!("4K UHD · {} FPS · {}", item.fps, item.category)
                    }
                } else {
                    format!("1080p · {} FPS · {}", item.fps, item.category)
                };
                let specs = sub.split_once(" · ").map_or(sub.as_str(), |(_, tail)| tail);
                let compact = discover_specs(&sub, text_rect.width());
                let visible = if installed.is_none() && compact != sub { compact } else { specs };
                poster_meta(&mut text_ui, &card_badge, visible, card_badge_col);
            }
        },
    );

    (action, wants_preview)
}

/// Safely read Unicode text from the Windows clipboard (trimmed, bounded by `GlobalSize`, max 4096 UTF-16 code units).
fn read_windows_clipboard_text() -> Option<String> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_UNICODETEXT: u32 = 13;
    const MAX_CHARS: usize = 4096;

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseClipboard();
            }
        }
    }

    struct GlobalLockGuard(HGLOBAL);
    impl Drop for GlobalLockGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = GlobalUnlock(self.0);
            }
        }
    }

    unsafe {
        if OpenClipboard(None).is_err() {
            return None;
        }
        let _guard = ClipboardGuard;
        let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
        if handle.is_invalid() || handle.0.is_null() {
            return None;
        }
        let hglobal = HGLOBAL(handle.0);
        let byte_size = GlobalSize(hglobal);
        if byte_size < 2 {
            return None;
        }
        let max_u16 = (byte_size / 2).min(MAX_CHARS);
        let ptr = GlobalLock(hglobal) as *const u16;
        if ptr.is_null() {
            return None;
        }
        let _lock_guard = GlobalLockGuard(hglobal);
        let mut len = 0usize;
        while len < max_u16 && *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        let cleaned = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_string();
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    }
}

fn clear_stale_delete_confirmations(
    library_confirm: &mut Option<String>,
    discover_confirm: &mut Option<String>,
) {
    *library_confirm = None;
    *discover_confirm = None;
}

fn inspector_wallpaper<'a>(
    config: &'a AppConfig,
    selected: Option<&str>,
    live: Option<(&AppConfig, &'a [(String, String)])>,
) -> &'a str {
    let target = match config.monitor_layout {
        MonitorLayout::SpanAll => Some("SpanAll"),
        MonitorLayout::PerMonitor => selected,
    };
    let requested = target.map_or(config.active_wallpaper.as_str(), |m| config.wallpaper_for_monitor(m));
    let Some((reported, surfaces)) = live else { return requested };
    if config.monitor_layout != reported.monitor_layout {
        return requested;
    }
    // Keep a newer local choice visible until the daemon acknowledges it.
    if let Some(name) = target {
        if reported.wallpaper_for_monitor(name) == requested
            && let Some((_, id)) = surfaces.iter().find(|(m, _)| m == name)
        {
            return id;
        }
    } else if let Some((_, first)) = surfaces.first()
        && surfaces.iter().all(|(m, id)| id == first
            && config.wallpaper_for_monitor(m) == reported.wallpaper_for_monitor(m))
    {
        return first;
    }
    requested
}

fn prune_stale_selected_monitor(selected: &mut Option<String>, monitors: &[MonitorDesc]) {
    if let Some(ref sel) = *selected
        && !monitors.iter().any(|m| m.device_name == *sel)
    {
        *selected = None;
    }
}

fn matches_library_query(query_lower: &str, title: &str, subtitle: &str) -> bool {
    if query_lower.is_empty() {
        return true;
    }
    title.to_lowercase().contains(query_lower) || subtitle.to_lowercase().contains(query_lower)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::youtube::TierAvailability;

    fn sample_probe_info() -> VideoProbeInfo {
        VideoProbeInfo {
            url: "https://www.youtube.com/watch?v=demo123".to_string(),
            title: "Demo Wallpaper".to_string(),
            tiers: [
                TierAvailability {
                    tier: QualityTier::P480,
                    available: true,
                    has_60fps: false,
                    size_30fps_bytes: 20 * 1024 * 1024,
                    size_30fps_estimated: false,
                    size_60fps_bytes: 0,
                    size_60fps_estimated: false,
                },
                TierAvailability {
                    tier: QualityTier::P720,
                    available: true,
                    has_60fps: true,
                    size_30fps_bytes: 40 * 1024 * 1024,
                    size_30fps_estimated: false,
                    size_60fps_bytes: 60 * 1024 * 1024,
                    size_60fps_estimated: false,
                },
                TierAvailability {
                    tier: QualityTier::P1080,
                    available: true,
                    has_60fps: true,
                    size_30fps_bytes: 90 * 1024 * 1024,
                    size_30fps_estimated: false,
                    size_60fps_bytes: 140 * 1024 * 1024,
                    size_60fps_estimated: false,
                },
                TierAvailability::unavailable(QualityTier::P1440),
                TierAvailability::unavailable(QualityTier::P2160),
            ],
            default_tier: QualityTier::P1080,
            default_fps: 60,
            duration_secs: Some(30.0),
            steam_workshop: None,
            direct_streams: HashMap::new(),
            yt_streams: HashMap::new(),
        }
    }

    #[test]
    fn failed_poster_retries_only_after_change_or_explicit_request() {
        let path = std::env::temp_dir().join(format!("ow_poster_{}.png", std::process::id()));
        std::fs::write(&path, b"bad").unwrap();
        let cw: CustomWallpaper = serde_json::from_value(serde_json::json!({
            "id":"file", "kind":"image", "name":"file", "path":path,
        })).unwrap();
        let (tx, rx) = mpsc::channel();
        let sender = spawn_custom_thumb_pool(egui::Context::default(), None, tx);
        let mut posters = PosterCache::default();
        let request = |p: &mut PosterCache| {
            p.request(&cw, &HashMap::new(), &sender);
            let (id, pixels, source) = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let (token, stamp) = source.unwrap();
            let success = p.complete(&id, token, stamp, pixels.is_some());
            assert!(p.video_thumb_in_flight.is_empty());
            success
        };
        assert!(!request(&mut posters));
        assert!(posters.failed.contains_key("file"));
        posters.forget("file");
        assert!(!request(&mut posters));
        let (stamp, last) = posters.failed.get_mut("file").unwrap();
        let old = *stamp;
        *last -= Duration::from_secs(3);
        image::RgbaImage::new(32, 16).save(&path).unwrap();
        assert_ne!(old, thumb_stamp(&cw.path));
        assert!(request(&mut posters));
        assert!(posters.failed.is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn gallery_virtualizes_large_libraries_and_pins_active_and_hovered() {
        let ctx = egui::Context::default();
        let mut cache = PosterCache { hovered: Some("1".into()), ..Default::default() };
        let config = AppConfig { active_wallpaper: "0".into(), ..Default::default() };
        let mut textures = HashMap::new();
        let (tx, _rx) = mpsc::channel();
        for i in 0..1000 {
            let id = i.to_string();
            let handle = ctx.load_texture(&id, ColorImage::filled([1, 1], Color32::WHITE), TextureOptions::LINEAR);
            if i == 64 { cache.touch("2"); }
            cache.insert(id, handle, &mut textures, &config);
            if i == 64 { assert!(!textures.contains_key("3")); }
            assert!(textures.len() <= 64);
            let cw: CustomWallpaper = serde_json::from_value(serde_json::json!({
                "id":format!("pending{i}"), "kind":"image", "name":"file", "path":"fake",
            })).unwrap();
            cache.request(&cw, &textures, &tx);
        }
        assert_eq!(cache.video_thumb_in_flight.len(), THUMB_JOBS);
        assert!(textures.contains_key("0") && textures.contains_key("1"));
        let clip = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1180., 740.));
        for count in [100, 500, 1000] {
            let rows = count / 2;
            assert_eq!(visible_rows(clip, -1500., 150., rows), 10..15);
            assert_eq!(visible_rows(clip, 800., 150., rows), 0..0);
            assert_eq!(visible_rows(clip, -150000., 150., rows), rows..rows);
        }
    }

    // Run alone with --ignored --nocapture for process-private memory and UI timing.
    #[test]
    #[ignore = "isolated gallery timing, no GPU painter"]
    fn studio_gallery_budget() {
        use crate::platform::win32_desktop::process_resource_snapshot;
        let ctx = egui::Context::default();
        apply_studio_theme(&ctx);
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            UiTestMode::Stress, new_smoke_state(), Arc::new(AtomicBool::new(true)),
        );
        let template = app.local_config.custom_wallpapers[0].clone();
        let (tx, rx) = mpsc::channel();
        app.thumb_rx = rx;
        for count in [100, 500, 1000] {
            app.local_config.custom_wallpapers = (0..count).map(|i| CustomWallpaper {
                id: format!("bench-{i}"), name: format!("Gallery {i} 🌙"),
                ..template.clone()
            }).collect();
            app.refresh_gallery();
            let mut times = Vec::new();
            let mut extent = 0.0_f32;
            let mut peak = 0.0_f64;
            for tick in 0..150 {
                if tick < 24 {
                    for n in 0..THUMB_UPLOADS {
                        let id = format!("bench-{}", tick * THUMB_UPLOADS + n);
                        tx.send((id, Some(vec![128; (THUMB_WIDTH * THUMB_HEIGHT * 4) as usize]), None)).unwrap();
                    }
                }
                let input = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(620., 680.))),
                    ..Default::default()
                };
                let start = Instant::now();
                let mut out = ctx.run_ui(input, |ui| {
                    app.poll_thumbnails(&ctx);
                    let offset = extent * ((tick % 60) as f32 / 60.);
                    let area = egui::ScrollArea::vertical().vertical_scroll_offset(offset)
                        .show(ui, |ui| app.render_library_stage(ui));
                    if tick > 4 {
                        assert!((extent - area.content_size.y).abs() < 3., "unstable scroll height {extent} -> {}", area.content_size.y);
                    }
                    extent = area.content_size.y;
                });
                if tick > 29 { times.push(start.elapsed().as_secs_f64() * 1000.); }
                if tick == 0 && count == 100 {
                    assert_eq!(app.thumbnails.len(), THUMB_UPLOADS);
                }
                out.textures_delta.clear();
                peak = peak.max(process_resource_snapshot(std::process::id()).unwrap().private_mb);
                assert!(app.thumbnails.len() <= THUMB_LIMIT);
            }
            assert_eq!(app.gallery.ids.len(), count);
            assert_eq!(app.thumbnails.len(), THUMB_LIMIT);
            times.sort_by(f64::total_cmp);
            println!("gallery {count}: median {:.3} ms p95 {:.3} ms peak private {:.1} MiB textures {}", times[60], times[114], peak, app.thumbnails.len());
        }
    }

    #[test]
    fn layout_handles_scaled_unicode_and_empty_views() {
        use eframe::App;
        let ctx = egui::Context::default();
        apply_studio_theme(&ctx);
        let mut frame = eframe::Frame::_new_kittest();
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            UiTestMode::Stress,
            new_smoke_state(),
            Arc::new(AtomicBool::new(true)),
        );
        app.focused_once = true;
        let render = |app: &mut ControlPanelApp, frame: &mut eframe::Frame, scale, size| {
            let mut input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
                ..Default::default()
            };
            input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().native_pixels_per_point = Some(scale);
            let mut output = ctx.run_ui(input, |ui| app.ui(ui, frame));
            // This geometry test has no GPU painter to consume texture updates.
            output.textures_delta.clear();
            assert!(!output.shapes.is_empty());
            assert!((ctx.pixels_per_point() - scale).abs() < 0.01);
        };
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for (w, h) in [(960.0, 640.0), (1180.0, 740.0), (2560.0, 1440.0), (3840.0, 1080.0)] {
                for (view, filter, query) in [
                    (ActiveView::Library, LibraryFilter::All, ""),
                    (ActiveView::Library, LibraryFilter::Favorites, ""),
                    (ActiveView::Library, LibraryFilter::All, "空🌌لايوجد"),
                    (ActiveView::Discover, LibraryFilter::All, ""),
                    (ActiveView::AddWallpaper, LibraryFilter::All, ""),
                    (ActiveView::Clock, LibraryFilter::All, ""),
                    (ActiveView::Settings, LibraryFilter::All, ""),
                ] {
                    app.view = view;
                    app.library_filter = filter;
                    app.search_query = query.to_string();
                    for _ in 0..3 {
                        render(&mut app, &mut frame, scale, Vec2::new(w, h));
                    }
                    let overflow = app.last_stage_content_right - app.last_stage_viewport_right;
                    assert!(overflow <= 6.0, "{view:?}/{filter:?} {w} at {scale}: overflow {overflow}");
                    assert!(app.last_center_rect.left() >= app.last_left_rect.right() - 2.0);
                    assert!(app.last_center_rect.right() <= app.last_right_rect.left() + 2.0);
                    if view == ActiveView::Settings {
                        assert!(app.last_min_toggle_text_w >= STRESS_MIN_TOGGLE_TEXT_W);
                        assert!(!app.last_settings_card_rects.is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn test_windows_do_not_match_the_live_panel() {
        assert_eq!(panel_title(UiTestMode::Normal), CONTROL_PANEL_TITLE);
        assert_ne!(panel_title(UiTestMode::Smoke), CONTROL_PANEL_TITLE);
        assert_ne!(panel_title(UiTestMode::Stress), CONTROL_PANEL_TITLE);
        assert_ne!(panel_title(UiTestMode::Smoke), panel_title(UiTestMode::Stress));
    }

    #[test]
    fn inspector_grows_without_squeezing_small_windows() {
        assert_eq!(inspector_width(960.0), 300.0);
        assert_eq!(inspector_width(1180.0), 320.0);
        assert_eq!(inspector_width(2560.0), 360.0);
    }

    #[test]
    fn disconnected_studio_worker_clears_busy_flags_and_bounds_retries() {
        let ctx = egui::Context::default();
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            UiTestMode::Stress, new_smoke_state(), Arc::new(AtomicBool::new(true)),
        );
        app.ipc_tx = mpsc::channel().0;
        app.ipc_rx = mpsc::channel().1;
        app.request_async_poll(false);
        assert!(!app.poll_in_flight);
        app.ipc_restarts = 3;
        app.poll_in_flight = true;
        app.static_sync_in_flight = true;
        app.poll_ipc_events(&ctx);
        assert!(!app.poll_in_flight && !app.static_sync_in_flight);
        assert_eq!(app.ipc_restarts, 3);
        assert!(app.error_banner.is_some());
    }

    #[test]
    fn audit_offline_and_late_polls_clear_stale_hud_and_shortcut_state() {
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(egui::Context::default()),
            UiTestMode::Stress, new_smoke_state(), Arc::new(AtomicBool::new(true)),
        );
        let (tx, rx) = mpsc::channel();
        app.ipc_rx = rx;
        app.mutation_seq = 5;
        let stale = || UiIpcEvent::Telemetry {
            seq: 4, folder_stats: (99, 999),
            telemetry: Box::new(serde_json::from_value(serde_json::json!({
                "ram_mb":1.0, "fps":60.0, "state":"rendering", "pause_reason":"",
                "active_wallpaper":"test", "vram_mode":"active", "attach_mode":"ClassicWorkerW",
                "monitors":[], "last_error":null, "start_with_windows":false,
                "shortcut_issues":[true,false,false], "widgets_hidden":true,
                "config":AppConfig::default()
            })).unwrap()),
        };
        if let UiIpcEvent::Telemetry { telemetry, .. } = stale() {
            app.telemetry = Some(*telemetry);
        }
        tx.send(UiIpcEvent::OfflineConfig {
            seq: 5, folder_stats: (1, 2), config: Box::default(),
        }).unwrap();
        tx.send(stale()).unwrap();
        app.poll_ipc_events(&egui::Context::default());
        assert!(app.telemetry.is_none());
        assert_eq!(app.folder_stats, (1, 2));
    }

    #[test]
    fn audit_close_waits_for_ordered_settings_delivery() {
        let (tx, rx) = mpsc::channel();
        let applied = Arc::new(AtomicBool::new(false));
        let flag = applied.clone();
        let worker = std::thread::spawn(move || {
            assert!(matches!(rx.recv(), Ok(UiIpcCmd::UpdateConfig { seq: 42, .. })));
            let UiIpcCmd::Flush(done) = rx.recv().unwrap() else { panic!("missing barrier") };
            flag.store(true, Ordering::Release);
            done.send(()).unwrap();
        });
        tx.send(UiIpcCmd::UpdateConfig {
            seq: 42,
            config: Box::default(),
            pause_rules: crate::ipc::PauseRulesMask::default(),
        })
        .unwrap();
        flush_ipc_before_exit(&tx);
        assert!(applied.load(Ordering::Acquire));
        worker.join().unwrap();
    }

    #[test]
    fn studio_push_mask_preserves_unedited_tray_pause_rules() {
        use crate::ipc::PauseRulesMask;

        let ctx = egui::Context::default();
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(ctx),
            UiTestMode::Stress,
            new_smoke_state(),
            Arc::new(AtomicBool::new(true)),
        );
        let (tx, rx) = mpsc::channel();
        app.ipc_tx = tx;

        // 1. Unrelated config change (e.g. OLED pixel shift) emits false/false pause_rules mask.
        app.local_config.oled_pixel_shift = true;
        app.push_config_async();
        let UiIpcCmd::UpdateConfig { pause_rules, .. } = rx.try_recv().unwrap() else {
            panic!("expected UpdateConfig");
        };
        assert_eq!(
            pause_rules,
            PauseRulesMask {
                pause_mode: false,
                keep_other_displays: false,
            }
        );

        // 2. Editing only keep_other_displays sets only that mask bit and resets after push.
        app.local_config.keep_other_displays_running = true;
        app.dirty_keep_other_displays = true;
        app.push_config_async();
        let UiIpcCmd::UpdateConfig { pause_rules, .. } = rx.try_recv().unwrap() else {
            panic!("expected UpdateConfig");
        };
        assert_eq!(
            pause_rules,
            PauseRulesMask {
                pause_mode: false,
                keep_other_displays: true,
            }
        );
        assert!(!app.dirty_keep_other_displays);
        assert!(!app.dirty_pause_mode);
    }

    #[test]
    fn offline_display_keeps_assignments_and_success_waits_for_ipc() {
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(egui::Context::default()),
            UiTestMode::Stress, new_smoke_state(), Arc::new(AtomicBool::new(true)),
        );
        let (tx, rx) = mpsc::channel();
        app.ipc_tx = tx;
        let previous = app.local_config.per_monitor_wallpapers.clone();
        let count = app.toasts.len();
        app.apply_wallpaper_to_target("example", Some("unplugged".into()));
        assert!(app.error_banner.is_some());
        assert_eq!(previous, app.local_config.per_monitor_wallpapers);
        assert!(rx.try_recv().is_err());
        app.apply_wallpaper_to_target("example", None);
        assert_eq!(app.toasts.len(), count);
        assert!(matches!(rx.try_recv(), Ok(UiIpcCmd::SetWallpaper { .. })));
    }

    #[test]
    fn studio_prefers_configured_hardware_then_falls_back() {
        use crate::config::GpuPreference::*;
        use wgpu::DeviceType::*;
        assert!(adapter_rank(LowPower, IntegratedGpu) < adapter_rank(LowPower, DiscreteGpu));
        assert!(adapter_rank(HighPerformance, DiscreteGpu) < adapter_rank(HighPerformance, IntegratedGpu));
        assert!(adapter_rank(Auto, DiscreteGpu) < adapter_rank(Auto, Cpu));
    }

    #[test]
    fn studio_centers_in_logical_work_area_even_with_taskbar_or_small_screen() {
        let size = [1180., 740.];
        assert_eq!(studio_bounds([0, 0, 3840, 2080], 192, size), ([370., 150.], size));
        assert_eq!(studio_bounds([-1500, 60, 0, 900], 144, size), ([-1000., 40.], [1000., 560.]));
    }

    #[test]
    fn audit_stress_starts_at_first_measured_window_size() {
        let viewport = build_native_options(UiTestMode::Stress).viewport;
        assert_eq!(viewport.inner_size, Some(Vec2::new(960., 640.)));
        let normal = build_native_options(UiTestMode::Normal).viewport;
        let (work, dpi) = primary_work_area();
        let (_, size) = studio_bounds(work, dpi, [DEFAULT_WIN_W, DEFAULT_WIN_H]);
        assert_eq!(normal.inner_size, Some(size.into()));
    }

    #[test]
    fn palette_height_fits_seven_complete_commands() {
        assert_eq!(palette_height(4.0), 304.0);
        assert_eq!(palette_height(6.0), 316.0);
    }

    #[test]
    fn palette_uses_paste_before_enter_in_the_same_frame() {
        let ctx = egui::Context::default();
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            UiTestMode::Stress,
            new_smoke_state(),
            Arc::new(AtomicBool::new(true)),
        );
        let (tx, rx) = mpsc::channel();
        app.ipc_tx = tx;
        app.open_command_palette();
        for i in 0..4 {
            let mut input = egui::RawInput::default();
            if i == 3 {
                input.events.push(egui::Event::Paste("Clock".into()));
                input.events.push(egui::Event::Key {
                    key: egui::Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut output = ctx.run_ui(input, |_| app.render_command_palette(&ctx));
            output.textures_delta.clear();
        }
        assert_eq!(app.view, ActiveView::Clock);
        assert!(!app.command_palette_open);
        assert!(rx.try_recv().is_err(), "a stale wallpaper action reached IPC");
    }

    #[test]
    fn rejected_renames_keep_the_draft_and_do_not_send_ipc() {
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(egui::Context::default()),
            UiTestMode::Stress,
            new_smoke_state(),
            Arc::new(AtomicBool::new(true)),
        );
        let (tx, rx) = mpsc::channel();
        app.ipc_tx = tx;
        for name in ["\u{7}", "missing 🌌"] {
            app.renaming_wallpaper = Some(("gone".into(), name.into()));
            assert!(!app.commit_rename_wallpaper_async("gone".into(), name.into()));
            assert!(app.renaming_wallpaper.is_some());
            assert!(app.rename_focus_requested);
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn short_sidebar_download_and_long_discover_query_fit() {
        let ctx = egui::Context::default();
        apply_studio_theme(&ctx);
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            UiTestMode::Stress,
            new_smoke_state(),
            Arc::new(AtomicBool::new(true)),
        );
        let (_tx, rx) = mpsc::channel();
        app.url_flow = VideoUrlFlowState::Probing {
            cancel: Arc::new(AtomicBool::new(false)), rx, status: "Inspecting".into(), progress: None,
        };
        app.discover_loaded_once = true;
        use eframe::App;
        let mut frame = eframe::Frame::_new_kittest();
        app.focused_once = true;
        app.view = ActiveView::Discover;
        app.discover_active_query = "خلفية 🌌 壁紙 ".repeat(60);
        app.discover_search_input = app.discover_active_query.clone();
        for (width, height) in [(960., 580.), (960., 640.), (1180., 740.), (2560., 1440.)] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(width, height))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                app.ui(ui, &mut frame);
                assert!(app.last_left_rect.bottom() <= height + 1., "{height} {:?}", app.last_left_rect);
                assert!(app.last_stage_content_right <= app.last_stage_viewport_right + 6.,
                    "Discover overflow at {width}x{height}");
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn global_shortcuts_leave_text_input_and_ignore_repeats_and_altgr() {
        for key in [egui::Key::K, egui::Key::F, egui::Key::Num1, egui::Key::Space] {
            let press = |repeat, alt| egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat,
                modifiers: egui::Modifiers {
                    ctrl: key != egui::Key::Space,
                    alt,
                    ..Default::default()
                },
            };
            assert!(studio_shortcut(&[press(false, false)], key, false));
            assert!(!studio_shortcut(&[press(false, false)], key, true));
            assert!(!studio_shortcut(&[press(true, false)], key, false));
            assert!(!studio_shortcut(&[press(false, true)], key, false));
        }
    }

    #[test]
    fn url_edit_clears_error_and_resets_selecting_to_idle() {
        let mut flow = VideoUrlFlowState::Selecting {
            info: sample_probe_info(),
            custom_name: "Demo Wallpaper".to_string(),
            selected_tier: QualityTier::P1080,
            selected_fps: 60,
            use_clip: false,
            clip_start_input: "00:00".to_string(),
            clip_end_input: "00:30".to_string(),
        };
        let mut err = Some("Previous network error".to_string());

        apply_url_input_edit(&mut flow, &mut err);

        assert!(err.is_none());
        assert!(matches!(flow, VideoUrlFlowState::Idle));
    }

    #[test]
    fn url_flow_auto_resets_cleanly_after_download() {
        let mut input = "https://www.youtube.com/watch?v=demo123".to_string();
        let mut flow = VideoUrlFlowState::Selecting {
            info: sample_probe_info(),
            custom_name: "Custom Name".to_string(),
            selected_tier: QualityTier::P1080,
            selected_fps: 60,
            use_clip: false,
            clip_start_input: "00:00".to_string(),
            clip_end_input: "00:30".to_string(),
        };
        let mut err = Some("Stale error".to_string());

        reset_url_flow_after_download(&mut input, &mut flow, &mut err);

        assert!(input.is_empty());
        assert!(err.is_none());
        assert!(matches!(flow, VideoUrlFlowState::Idle));
    }

    #[test]
    fn responsive_grid_scales_cleanly_from_2_to_4_columns() {
        assert_eq!(responsive_grid_columns(620.0), 2);
        assert_eq!(responsive_grid_columns(1050.0), 3);
        assert_eq!(responsive_grid_columns(1400.0), 4);
        assert_eq!(responsive_grid_columns(2040.0), 4);
    }

    #[test]
    fn unicode_library_search_matches_non_ascii_case_insensitively() {
        assert!(matches_library_query(
            &"привет".to_lowercase(),
            "ПРИВЕТ Космос",
            ""
        ));
        assert!(matches_library_query(
            &"über".to_lowercase(),
            "ÜBER Cyber City",
            ""
        ));
        assert!(matches_library_query(
            "العربية",
            "خلفية العربية 4K",
            "Discover"
        ));
        assert!(!matches_library_query("anime", "Starfield Nebula", "Shader"));
    }

    #[test]
    fn inspector_tracks_fallback_without_rolling_back_newer_local_edits() {
        let mut config = AppConfig { monitor_layout: MonitorLayout::PerMonitor, ..Default::default() };
        config.per_monitor_wallpapers.insert("secondary".into(), "missing".into());
        let reported = config.clone();
        let screens = [("primary".into(), "studio".into()), ("secondary".into(), "safe".into())];
        let live = Some((&reported, screens.as_slice()));
        assert_eq!(inspector_wallpaper(&config, Some("secondary"), live), "safe");
        assert_eq!(inspector_wallpaper(&config, None, live), config.active_wallpaper);
        assert_eq!(inspector_wallpaper(&config, None, Some((&reported, &screens[1..]))), "safe");
        config.per_monitor_wallpapers.insert("secondary".into(), "new".into());
        assert_eq!(inspector_wallpaper(&config, Some("secondary"), live), "new");
        config.monitor_layout = MonitorLayout::SpanAll;
        assert_eq!(inspector_wallpaper(&config, Some("secondary"), live), config.active_wallpaper);
    }

    #[test]
    fn stale_selected_monitor_resets_when_unplugged() {
        let monitors = vec![MonitorDesc {
            interface_id: String::new(),
            device_name: r"\\.\DISPLAY1".to_string(),
            index: 0,
            is_primary: true,
            x: 0,
            y: 0,
            width: 2560,
            height: 1440,
        }];
        let mut selected = Some(r"\\.\DISPLAY2".to_string());
        prune_stale_selected_monitor(&mut selected, &monitors);
        assert!(selected.is_none());

        let mut still_connected = Some(r"\\.\DISPLAY1".to_string());
        prune_stale_selected_monitor(&mut still_connected, &monitors);
        assert_eq!(still_connected.as_deref(), Some(r"\\.\DISPLAY1"));
    }

    #[test]
    fn switching_views_clears_inline_delete_confirmations() {
        let mut lib = Some("file_1".to_string());
        let mut disc = Some("disc_2".to_string());
        clear_stale_delete_confirmations(&mut lib, &mut disc);
        assert!(lib.is_none());
        assert!(disc.is_none());
    }

    #[test]
    fn narrow_discover_cards_keep_size_and_fps() {
        let specs = "4K UHD · 60 FPS · 68.4 MB · Landscape";
        assert_eq!(discover_specs(specs, 126.0), "60 FPS · 68.4 MB");
        assert_eq!(discover_specs(specs, 240.0), specs);
        assert_eq!(discover_specs("1080p · Nature", 130.0), "1080p · Nature");
    }

    #[test]
    fn removal_wording_distinguishes_external_files() {
        assert_eq!(removal_prompt(false), ("Remove and keep file?", "Remove"));
        assert_eq!(removal_prompt(true), ("Move to Recycle Bin?", "Recycle"));
    }

    #[test]
    fn pause_badge_and_delete_context_helpers_format_cleanly() {
        assert_eq!(
            compact_pause_badge_line("Exclusive D3D fullscreen (VALORANT)"),
            "Fullscreen · VALORANT"
        );
        assert_eq!(
            compact_pause_badge_line("Running on Battery power"),
            "On Battery · 0% GPU"
        );
        assert_eq!(
            compact_pause_badge_line("Windows Power Saver active"),
            "Power Saver · 0% GPU"
        );
        assert_eq!(
            compact_pause_badge_line("App pause rule (blender.exe)"),
            "Rule · blender.exe"
        );

        let cw = CustomWallpaper {
            id: "file_alps".to_string(),
            name: "Alps".to_string(),
            kind: CustomWallpaperKind::YouTubeVideo,
            path: "C:\\alps.mp4".to_string(),
            description: String::new(),
            video_width: Some(3840),
            video_height: Some(2160),
            video_fps: Some(60),
            file_size_bytes: Some(568_224_972),
        };
        let active_ctx = format_delete_confirm_context(&cw, Some("Display 1"));
        assert!(active_ctx.contains("Active on Display 1"));
        assert!(active_ctx.contains("541.9 MB"));
        assert!(active_ctx.contains("Starfield Nebula"));

        let idle_ctx = format_delete_confirm_context(&cw, None);
        assert!(idle_ctx.contains("541.9 MB"));
        assert!(idle_ctx.contains("Remove from library"));
    }
}

#[cfg(test)]
mod rule_editor_tests {
    use super::*;

    #[test]
    fn rule_moves_are_atomic_and_idempotent() {
        let name = "paint.exe";
        let mut a = vec![name.to_owned()];
        let mut b = vec![String::new(); MAX_APP_RULES];
        assert!(move_app_rule(&mut b, &mut a, name).is_err());
        assert_eq!(a, [name]);
        b.clear();
        assert_eq!(move_app_rule(&mut b, &mut a, name), Ok(true));
        assert!(a.is_empty());
        assert_eq!(move_app_rule(&mut b, &mut a, name), Ok(false));
        assert_eq!(b, [name]);
    }
}

const MAX_DISCOVER_THUMBS: usize = 220;
const DISCOVER_THUMB_PREFETCH_BATCH: usize = 36;

fn evict_discover_thumbs_lru<V>(
    thumbs: &mut HashMap<String, V>,
    last_used: &mut HashMap<String, u64>,
    queued: &mut HashSet<String>,
    failed: &mut HashSet<String>,
    active_ids: &HashSet<&str>,
    max_entries: usize,
) {
    last_used.retain(|k, _| thumbs.contains_key(k));
    if failed.len() > max_entries {
        failed.retain(|k| active_ids.contains(k.as_str()));
    }
    if thumbs.len() <= max_entries {
        return;
    }
    let excess = thumbs.len() - max_entries;
    let mut candidates: Vec<(bool, u64, String)> = thumbs
        .keys()
        .map(|k| {
            let is_active = active_ids.contains(k.as_str());
            let used = last_used.get(k).copied().unwrap_or(0);
            (is_active, used, k.clone())
        })
        .collect();
    // Evict off-list entries first, then oldest least-recently-used textures.
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    for (_, _, id) in candidates.into_iter().take(excess) {
        thumbs.remove(&id);
        last_used.remove(&id);
        queued.remove(&id);
        failed.remove(&id);
    }
}

#[test]
fn surface_fades_keep_the_original_alpha_and_pill_contrast() {
    let tint = Color32::from_rgba_unmultiplied(105, 165, 245, 55);
    assert_eq!(lerp_color(Color32::TRANSPARENT, tint, 1.), tint);
    let fill = selected_surface(ACCENT_CYAN);
    assert!(fill.b() > BG_CARD.b());
    assert!(control_edge(ACCENT_CYAN).b() < ACCENT_CYAN.b());
}

#[test]
fn discover_thumbs_lru_eviction_caps_cache_even_when_all_items_are_active() {
    let mut thumbs: HashMap<String, u32> = HashMap::new();
    let mut last_used: HashMap<String, u64> = HashMap::new();
    let mut queued: HashSet<String> = HashSet::new();
    let mut failed: HashSet<String> = HashSet::new();
    let mut ids: Vec<String> = Vec::new();

    for i in 0..300u64 {
        let id = format!("item_{i:03}");
        thumbs.insert(id.clone(), i as u32);
        last_used.insert(id.clone(), i + 1);
        queued.insert(id.clone());
        ids.push(id);
    }
    // Touch an early item (`item_005`) so it becomes most-recently-used and survives eviction.
    last_used.insert("item_005".to_string(), 999);
    // Also insert an off-list item with a high timestamp; off-list entries must be evicted first.
    thumbs.insert("stale_offlist".to_string(), 777);
    last_used.insert("stale_offlist".to_string(), 5000);

    let active_ids: HashSet<&str> = ids.iter().map(String::as_str).collect();
    evict_discover_thumbs_lru(
        &mut thumbs,
        &mut last_used,
        &mut queued,
        &mut failed,
        &active_ids,
        MAX_DISCOVER_THUMBS,
    );

    assert_eq!(thumbs.len(), MAX_DISCOVER_THUMBS);
    assert!(!thumbs.contains_key("stale_offlist"), "off-list entries must evict first");
    assert!(thumbs.contains_key("item_005"), "recently viewed item must survive LRU eviction");
    assert!(!thumbs.contains_key("item_000"), "oldest item must be evicted");
    assert!(
        !queued.contains("item_000"),
        "evicted item must be removed from queued set so scrolling back re-queues it"
    );
    assert!(thumbs.contains_key("item_299"), "newest items must survive eviction");
}
