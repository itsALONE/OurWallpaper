use crate::config::{
    AppConfig, CustomWallpaper, CustomWallpaperKind, DEFAULT_WALLPAPER_ID, MAX_BRIGHTNESS,
    MAX_PLAYBACK_SPEED, MIN_BRIGHTNESS, MIN_PLAYBACK_SPEED, MonitorLayout, PauseMode,
    VideoScaling, deterministic_file_wallpaper_id, normalize_path_key,
};
use crate::engine::shaders::{BUILTIN_SHADERS, BuiltinShader};
use crate::engine::thumbnail::{
    THUMB_HEIGHT, THUMB_WIDTH, extract_video_thumbnail_rgba,
    render_builtin_shader_thumbnails_headless, render_builtin_shader_thumbnails_streaming,
};
use crate::engine::youtube::{
    DownloadUpdate, ProbeUpdate, QualityTier, VideoProbeInfo, download_youtube_wallpaper,
    probe_video_qualities,
};
use crate::ipc::{DaemonTelemetry, IpcRequest, IpcResponse, send_request};
use crate::platform::win32_desktop::{
    MonitorDesc, bring_window_to_foreground, enumerate_monitors, inspect_window_by_title,
    primary_monitor_bounds, virtual_desktop_rect,
};
use crate::tray::generate_app_icon_rgba;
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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const CONTROL_PANEL_TITLE: &str = "OurWallpaper Control Panel";

const DEFAULT_WIN_W: f32 = 960.0;
const DEFAULT_WIN_H: f32 = 640.0;

// Refined Obsidian Design System
const BG_CANVAS: Color32 = Color32::from_rgb(10, 13, 20); // #0A0D14
const BG_HEADER: Color32 = Color32::from_rgb(13, 17, 27); // #0D111B
const BG_CARD: Color32 = Color32::from_rgb(17, 22, 34); // #111622
const BG_CARD_HOVER: Color32 = Color32::from_rgb(23, 30, 46); // #171E2E
const BG_CARD_ACTIVE: Color32 = Color32::from_rgb(20, 31, 52); // #141F34
const BG_SURFACE_ALT: Color32 = Color32::from_rgb(14, 18, 29);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(34, 43, 62); // #222B3E
const ACCENT_CYAN: Color32 = Color32::from_rgb(56, 189, 248); // #38BDF8
const ACCENT_INDIGO: Color32 = Color32::from_rgb(129, 140, 248); // #818CF8
const ACCENT_EMERALD: Color32 = Color32::from_rgb(16, 185, 129); // #10B981
const ACCENT_ROSE: Color32 = Color32::from_rgb(244, 63, 94); // #F43F5E
const TEXT_PRIMARY: Color32 = Color32::from_rgb(238, 242, 251);
const TEXT_MUTED: Color32 = Color32::from_rgb(144, 157, 184);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ActiveTab {
    Library,
    AddWallpaper,
    Performance,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LibraryFilter {
    All,
    MyVideos,
    Shaders,
}

#[derive(Debug, Clone)]
struct UiSmokeVerification {
    verified: bool,
    hwnd: isize,
    rect: (i32, i32, i32, i32),
    width: i32,
    height: i32,
    header_width: f32,
    header_bottom: f32,
    content_top: f32,
    thumbs_loaded: usize,
    init_ms: f64,
    error: Option<String>,
}

pub fn run_control_panel() -> Result<()> {
    run_control_panel_inner(false)
}

/// Automated UI visibility smoke test (`ourwallpaper.exe --ui-smoke-test`):
/// Opens the real `eframe` Control Panel window for ~2 seconds, verifies instant non-blocking startup,
/// Win32 visibility/bounds, full-width header, zero top clipping, and async GPU previews.
pub fn run_ui_smoke_test() -> Result<()> {
    println!("============================================================");
    println!("  OurWallpaper Control Panel UI Visibility Smoke Test");
    println!("============================================================");
    run_control_panel_inner(true)
}

fn build_native_options() -> eframe::NativeOptions {
    let icon_rgba = generate_app_icon_rgba(64);
    let icon = IconData {
        rgba: icon_rgba,
        width: 64,
        height: 64,
    };

    let (pm_x, pm_y, pm_w, pm_h) = primary_monitor_bounds();
    let pos_x = pm_x as f32 + ((pm_w as f32 - DEFAULT_WIN_W) * 0.5).max(24.0);
    let pos_y = pm_y as f32 + ((pm_h as f32 - DEFAULT_WIN_H) * 0.5).max(24.0);

    let mut wgpu_options = eframe::egui_wgpu::WgpuConfiguration::default();
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(ref mut setup) = wgpu_options.wgpu_setup {
        setup.instance_descriptor.backends = wgpu::Backends::DX12 | wgpu::Backends::VULKAN;
        setup.instance_descriptor.flags = wgpu::InstanceFlags::empty();
        setup.instance_descriptor.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
        setup.power_preference = wgpu::PowerPreference::LowPower;
    }

    eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title(CONTROL_PANEL_TITLE)
            .with_inner_size([DEFAULT_WIN_W, DEFAULT_WIN_H])
            .with_min_inner_size([780.0, 520.0])
            .with_position([pos_x, pos_y])
            .with_active(true)
            .with_visible(true)
            .with_icon(Arc::new(icon)),
        wgpu_options,
        centered: false,
        ..Default::default()
    }
}

fn run_control_panel_inner(smoke_test: bool) -> Result<()> {
    log::info!("Launching OurWallpaper Control Panel UI (smoke_test={smoke_test})...");

    let smoke_state = Arc::new(std::sync::Mutex::new(UiSmokeVerification {
        verified: false,
        hwnd: 0,
        rect: (0, 0, 0, 0),
        width: 0,
        height: 0,
        header_width: 0.0,
        header_bottom: 0.0,
        content_top: 0.0,
        thumbs_loaded: 0,
        init_ms: 0.0,
        error: None,
    }));
    let smoke_done = Arc::new(AtomicBool::new(false));
    let smoke_state_app = Arc::clone(&smoke_state);
    let smoke_done_app = Arc::clone(&smoke_done);

    let options = build_native_options();

    let run_res = eframe::run_native(
        CONTROL_PANEL_TITLE,
        options,
        Box::new(move |cc| {
            apply_obsidian_theme(&cc.egui_ctx);
            Ok(Box::new(ControlPanelApp::new(
                cc,
                smoke_test,
                smoke_state_app,
                smoke_done_app,
            )))
        }),
    );

    if let Err(err) = run_res {
        log::error!("eframe Control Panel failed to start: {err}");
        bail!("OurWallpaper Control Panel UI failed: {err}");
    }

    if smoke_test {
        let report = smoke_state.lock().unwrap().clone();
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
            "[2/3] Header & Layout Bounds  : header_width={:.0}px (full width), header_bottom={:.0}px <= content_top={:.0}px (zero clipping)",
            report.header_width, report.header_bottom, report.content_top
        );
        println!(
            "[3/3] Async GPU Thumbnails    : {}/5 built-in shader previews loaded smoothly (zero UI freeze)",
            report.thumbs_loaded
        );
        println!("============================================================");
        println!("  UI SMOKE TEST PASSED (Exit Code 0)");
        println!("============================================================");
    }

    Ok(())
}

fn apply_obsidian_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_CANVAS;
    visuals.panel_fill = BG_CANVAS;
    visuals.faint_bg_color = BG_CARD;
    visuals.extreme_bg_color = Color32::from_rgb(7, 10, 16);

    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = Color32::from_rgb(24, 31, 48);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(31, 41, 64);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = Color32::from_rgb(22, 56, 78);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.bg_stroke = Stroke::new(1.4, ACCENT_CYAN);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(56, 189, 248, 44);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_CYAN);

    ctx.set_visuals(visuals);
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgba_unmultiplied(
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
    } else {
        "0.0 MB".to_string()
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
    },
    Downloading {
        info: VideoProbeInfo,
        custom_name: String,
        selected_tier: QualityTier,
        selected_fps: u32,
        cancel: Arc<AtomicBool>,
        rx: Receiver<DownloadUpdate>,
        status: String,
        progress: f32,
    },
}

/// Commands dispatched off the GUI thread to the background IPC + folder-sync worker so
/// the Control Panel NEVER freezes or shows `(Not Responding)` on startup or clicks.
enum UiIpcCmd {
    PollStatus {
        seq: u64,
        sync_folder: bool,
    },
    SetWallpaper {
        seq: u64,
        monitor: Option<String>,
        wallpaper_id: String,
    },
    UpdateConfig {
        seq: u64,
        config: AppConfig,
    },
    ImportVideo {
        seq: u64,
        name: String,
        path: String,
        from_youtube: bool,
        source_label: Option<String>,
        apply: bool,
    },
    DeleteWallpaper {
        seq: u64,
        id: String,
        path: String,
    },
    SetStartWithWindows {
        enabled: bool,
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
    StartupState(bool),
    Error(String),
    PollFinished,
}

fn spawn_ipc_worker(egui_ctx: egui::Context) -> (Sender<UiIpcCmd>, Receiver<UiIpcEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<UiIpcCmd>();
    let (ev_tx, ev_rx) = mpsc::channel::<UiIpcEvent>();

    let _ = std::thread::Builder::new()
        .name("ourwallpaper-ui-ipc".to_string())
        .spawn(move || {
            let emit = |ev: UiIpcEvent| {
                let _ = ev_tx.send(ev);
                egui_ctx.request_repaint();
            };

            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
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
                                let mut cfg = AppConfig::load();
                                if sync_folder && cfg.sync_wallpapers_folder() {
                                    let _ = cfg.save();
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
                    } => {
                        match send_or_autostart_daemon(IpcRequest::SetWallpaper {
                            monitor,
                            wallpaper_id,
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
                                emit(UiIpcEvent::Error(format!(
                                    "Could not start or reach wallpaper engine: {err}"
                                )));
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::UpdateConfig { seq, mut config } => {
                        config.sanitize_and_migrate();
                        let _ = config.sync_wallpapers_folder();
                        let _ = config.save();
                        let fallback_stats = config.wallpapers_folder_stats();
                        match send_or_autostart_daemon(IpcRequest::UpdateConfig {
                            config: config.clone(),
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
                            Err(_) => {
                                emit(UiIpcEvent::OfflineConfig {
                                    seq,
                                    config: Box::new(config),
                                    folder_stats: fallback_stats,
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
                        apply,
                    } => {
                        match send_or_autostart_daemon(IpcRequest::ImportVideo {
                            name,
                            path,
                            from_youtube,
                            source_label,
                            apply,
                        }) {
                            Ok(IpcResponse::Imported { .. }) => {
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
                                    "Video saved, but wallpaper engine could not be reached: {err}"
                                )));
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::DeleteWallpaper { seq, id, path } => {
                        match send_request(IpcRequest::RemoveCustomWallpaper {
                            id: id.clone(),
                            delete_file: true,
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
                            Err(_) => {
                                let p = Path::new(&path);
                                if p.is_file()
                                    && let Err(err) = std::fs::remove_file(p)
                                {
                                    emit(UiIpcEvent::Error(format!(
                                        "Could not delete video file: {err}"
                                    )));
                                }
                                let mut cfg = AppConfig::load();
                                cfg.custom_wallpapers.retain(|w| w.id != id);
                                cfg.per_monitor_wallpapers.retain(|_, v| v != &id);
                                if cfg.active_wallpaper == id {
                                    cfg.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
                                }
                                let _ = cfg.sync_wallpapers_folder();
                                let _ = cfg.save();
                                let stats = cfg.wallpapers_folder_stats();
                                emit(UiIpcEvent::OfflineConfig {
                                    seq,
                                    config: Box::new(cfg),
                                    folder_stats: stats,
                                });
                            }
                            _ => {}
                        }
                    }
                    UiIpcCmd::SetStartWithWindows { enabled } => {
                        match send_request(IpcRequest::SetStartWithWindows { enabled }) {
                            Ok(IpcResponse::Ok) => {
                                emit(UiIpcEvent::StartupState(enabled));
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Error(message));
                                emit(UiIpcEvent::StartupState(
                                    crate::platform::startup::is_start_with_windows_enabled(),
                                ));
                            }
                            Err(_) => {
                                if let Err(err) =
                                    crate::platform::startup::set_start_with_windows(enabled)
                                {
                                    emit(UiIpcEvent::Error(err.to_string()));
                                }
                                emit(UiIpcEvent::StartupState(
                                    crate::platform::startup::is_start_with_windows_enabled(),
                                ));
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

    (cmd_tx, ev_rx)
}

struct ControlPanelApp {
    tab: ActiveTab,
    telemetry: Option<DaemonTelemetry>,
    local_config: AppConfig,
    known_monitors: Vec<MonitorDesc>,
    folder_stats: (usize, u64),
    start_with_windows: bool,
    selected_monitor: Option<String>,
    /// Library toolbar filter & live search state
    library_filter: LibraryFilter,
    search_query: String,
    /// Error-only banner (never cluttered with green success banners)
    error_banner: Option<String>,
    /// Wallpaper ID currently awaiting inline `Confirm Delete` / `Cancel` in `My Wallpapers`
    confirm_delete_id: Option<String>,
    focused_once: bool,

    // Smooth debounced live-tuning IPC push (for Brightness / Speed slider drags)
    pending_config_push: bool,
    last_config_push: Instant,

    // Async background IPC & folder-sync worker (zero GUI thread blocking!)
    ipc_tx: Sender<UiIpcCmd>,
    ipc_rx: Receiver<UiIpcEvent>,
    mutation_seq: u64,
    poll_in_flight: bool,
    last_poll: Instant,

    // Real GPU shader & first-frame video thumbnails loaded asynchronously (240x135)
    thumbnails: HashMap<String, TextureHandle>,
    video_thumb_in_flight: HashSet<String>,
    thumb_rx: Receiver<(String, Option<Vec<u8>>)>,
    thumb_tx: Sender<(String, Option<Vec<u8>>)>,

    // Two-step Multi-Platform Video URL Quality & FPS picker state
    video_url_input: String,
    url_flow: VideoUrlFlowState,
    url_error: Option<String>,

    // Optional `--ui-smoke-test` automated visibility & layout check state
    smoke_test: bool,
    smoke_started: Instant,
    init_ms: f64,
    last_header_rect: Rect,
    last_content_top: f32,
    smoke_state: Arc<std::sync::Mutex<UiSmokeVerification>>,
    smoke_done: Arc<AtomicBool>,
}

impl ControlPanelApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        smoke_test: bool,
        smoke_state: Arc<std::sync::Mutex<UiSmokeVerification>>,
        smoke_done: Arc<AtomicBool>,
    ) -> Self {
        let init_t0 = Instant::now();
        let (thumb_tx, thumb_rx) = mpsc::channel();
        let (ipc_tx, ipc_rx) = spawn_ipc_worker(cc.egui_ctx.clone());

        // Kick off async GPU shader thumbnail generation on a background thread.
        let shared_wgpu = cc
            .wgpu_render_state
            .as_ref()
            .map(|rs| (rs.device.clone(), rs.queue.clone()));
        let bg_tx = thumb_tx.clone();
        let bg_ctx = cc.egui_ctx.clone();
        let _ = std::thread::Builder::new()
            .name("ourwallpaper-shader-thumbs".to_string())
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Some((device, queue)) = shared_wgpu {
                        render_builtin_shader_thumbnails_streaming(&device, &queue, |id, rgba| {
                            let _ = bg_tx.send((id, Some(rgba)));
                            bg_ctx.request_repaint();
                        })
                    } else {
                        let map = render_builtin_shader_thumbnails_headless()?;
                        for (id, rgba) in map {
                            let _ = bg_tx.send((id, Some(rgba)));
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

        let local_config = AppConfig::load();
        let known_monitors = enumerate_monitors();
        let start_with_windows = crate::platform::startup::is_start_with_windows_enabled();

        let mut app = Self {
            tab: ActiveTab::Library,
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
            focused_once: false,
            pending_config_push: false,
            last_config_push: Instant::now() - Duration::from_secs(1),
            ipc_tx,
            ipc_rx,
            mutation_seq: 0,
            poll_in_flight: false,
            last_poll: Instant::now() - Duration::from_secs(5),
            thumbnails: HashMap::new(),
            video_thumb_in_flight: HashSet::new(),
            thumb_rx,
            thumb_tx,
            video_url_input: String::new(),
            url_flow: VideoUrlFlowState::Idle,
            url_error: None,
            smoke_test,
            smoke_started: Instant::now(),
            init_ms: 0.0,
            last_header_rect: Rect::NOTHING,
            last_content_top: 0.0,
            smoke_state,
            smoke_done,
        };

        // Queue instant background poll + folder sync (ZERO blocking on frame 1!).
        app.request_async_poll(true);
        app.queue_missing_video_thumbnails(cc.egui_ctx.clone());
        app.init_ms = init_t0.elapsed().as_secs_f64() * 1000.0;
        app
    }

    fn request_async_poll(&mut self, sync_folder: bool) {
        if self.poll_in_flight {
            return;
        }
        self.poll_in_flight = true;
        self.last_poll = Instant::now();
        let _ = self.ipc_tx.send(UiIpcCmd::PollStatus {
            seq: self.mutation_seq,
            sync_folder,
        });
    }

    fn poll_ipc_events(&mut self, ctx: &egui::Context) {
        let mut config_updated = false;
        while let Ok(ev) = self.ipc_rx.try_recv() {
            match ev {
                UiIpcEvent::Telemetry {
                    seq,
                    telemetry,
                    folder_stats,
                } => {
                    self.start_with_windows = telemetry.start_with_windows;
                    self.folder_stats = folder_stats;
                    if !telemetry.monitors.is_empty() {
                        self.known_monitors = telemetry.monitors.clone();
                    }
                    if seq >= self.mutation_seq && !self.pending_config_push {
                        self.local_config = telemetry.config.clone();
                        config_updated = true;
                    }
                    self.telemetry = Some(*telemetry);
                }
                UiIpcEvent::OfflineConfig {
                    seq,
                    config,
                    folder_stats,
                } => {
                    self.folder_stats = folder_stats;
                    if seq >= self.mutation_seq && !self.pending_config_push {
                        self.local_config = *config;
                        config_updated = true;
                    }
                }
                UiIpcEvent::StartupState(enabled) => {
                    self.start_with_windows = enabled;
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
            self.video_thumb_in_flight
                .retain(|k| valid_ids.contains(k.as_str()));
            if let Some(ref cid) = self.confirm_delete_id
                && !valid_ids.contains(cid.as_str())
            {
                self.confirm_delete_id = None;
            }
            self.queue_missing_video_thumbnails(ctx.clone());
        }
    }

    fn queue_missing_video_thumbnails(&mut self, ctx: egui::Context) {
        for cw in &self.local_config.custom_wallpapers {
            if self.thumbnails.contains_key(&cw.id) || self.video_thumb_in_flight.contains(&cw.id) {
                continue;
            }
            self.video_thumb_in_flight.insert(cw.id.clone());
            let id = cw.id.clone();
            let path = cw.path.clone();
            let tx = self.thumb_tx.clone();
            let bg_ctx = ctx.clone();
            let _ = std::thread::Builder::new()
                .name("ourwallpaper-video-thumb".to_string())
                .spawn(move || {
                    let pixels = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        extract_video_thumbnail_rgba(&path).ok()
                    }))
                    .ok()
                    .flatten();
                    let _ = tx.send((id, pixels));
                    bg_ctx.request_repaint();
                });
        }
    }

    fn poll_thumbnails(&mut self, ctx: &egui::Context) {
        while let Ok((id, maybe_rgba)) = self.thumb_rx.try_recv() {
            if let Some(rgba) = maybe_rgba {
                let img = ColorImage::from_rgba_unmultiplied(
                    [THUMB_WIDTH as usize, THUMB_HEIGHT as usize],
                    &rgba,
                );
                let handle = ctx.load_texture(format!("thumb_{id}"), img, TextureOptions::LINEAR);
                self.thumbnails.insert(id, handle);
            }
        }
    }

    fn is_url_busy(&self) -> bool {
        matches!(
            self.url_flow,
            VideoUrlFlowState::Probing { .. } | VideoUrlFlowState::Downloading { .. }
        )
    }

    fn poll_video_url_flow(&mut self, ctx: &egui::Context) {
        let mut next_state: Option<VideoUrlFlowState> = None;
        let mut completed_video = None;
        let mut completed_custom_name: Option<String> = None;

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
                        let tier = info.default_tier;
                        let fps = info.default_fps;
                        let custom_name = info.title.clone();
                        self.url_error = None;
                        next_state = Some(VideoUrlFlowState::Selecting {
                            info,
                            custom_name,
                            selected_tier: tier,
                            selected_fps: fps,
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
                .map(str::to_string)
                .unwrap_or_else(|| video.title.clone());

            let path_str = video.path.to_string_lossy().to_string();
            let source_label = video.source_label.clone();

            self.insert_local_custom_wallpaper(
                final_name.clone(),
                path_str.clone(),
                true,
                source_label.clone(),
                true,
            );
            self.queue_missing_video_thumbnails(ctx.clone());
            self.video_url_input.clear();
            self.url_error = None;
            self.error_banner = None;
            self.library_filter = LibraryFilter::All;
            self.search_query.clear();
            self.tab = ActiveTab::Library;

            self.mutation_seq = self.mutation_seq.wrapping_add(1);
            let _ = self.ipc_tx.send(UiIpcCmd::ImportVideo {
                seq: self.mutation_seq,
                name: final_name,
                path: path_str,
                from_youtube: true,
                source_label: Some(source_label),
                apply: true,
            });
        }
    }

    fn insert_local_custom_wallpaper(
        &mut self,
        name: String,
        path: String,
        from_url: bool,
        description: String,
        make_active: bool,
    ) {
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
            existing.kind = if from_url {
                CustomWallpaperKind::YouTubeVideo
            } else {
                CustomWallpaperKind::Video
            };
            let id = existing.id.clone();
            self.local_config.custom_wallpapers.insert(0, existing);
            id
        } else {
            let new_id = deterministic_file_wallpaper_id(&path);
            self.local_config.custom_wallpapers.insert(
                0,
                CustomWallpaper {
                    id: new_id.clone(),
                    name,
                    kind: if from_url {
                        CustomWallpaperKind::YouTubeVideo
                    } else {
                        CustomWallpaperKind::Video
                    },
                    path,
                    description,
                },
            );
            new_id
        };

        if make_active {
            self.local_config.active_wallpaper = id;
            self.local_config.per_monitor_wallpapers.clear();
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

        self.url_error = None;
        self.url_flow = VideoUrlFlowState::Probing {
            cancel,
            rx,
            status: "Checking available qualities...".to_string(),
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

    fn start_video_url_download(
        &mut self,
        ctx: &egui::Context,
        info: VideoProbeInfo,
        custom_name: String,
        selected_tier: QualityTier,
        selected_fps: u32,
    ) {
        if self.is_url_busy() {
            return;
        }

        let url = info.url.clone();
        let out_dir = self.local_config.resolved_wallpapers_dir();
        let name_clone = custom_name.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let bg_ctx = ctx.clone();

        self.url_error = None;
        self.url_flow = VideoUrlFlowState::Downloading {
            info,
            custom_name,
            selected_tier,
            selected_fps,
            cancel,
            rx,
            status: "Downloading: 0.0 MB (0%)...".to_string(),
            progress: 0.0,
        };

        let _ = std::thread::Builder::new()
            .name("ourwallpaper-video-dl".to_string())
            .spawn(move || {
                let tx_u = tx.clone();
                let ctx_u = bg_ctx.clone();
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    download_youtube_wallpaper(
                        &url,
                        &out_dir,
                        Some(&name_clone),
                        selected_tier,
                        selected_fps,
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
                            "Unexpected error while downloading video.".to_string(),
                        ));
                        bg_ctx.request_repaint();
                    }
                }
            });
    }

    fn push_config_async(&mut self) {
        self.pending_config_push = false;
        self.last_config_push = Instant::now();
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        self.error_banner = None;
        let _ = self.ipc_tx.send(UiIpcCmd::UpdateConfig {
            seq: self.mutation_seq,
            config: self.local_config.clone(),
        });
    }

    /// Smoothly throttle slider drags (~60ms cadence) so live Brightness & Speed adjustments update
    /// the desktop GPU in real time without queuing redundant IPC messages.
    fn schedule_live_config_push(&mut self, immediate: bool) {
        if immediate || self.last_config_push.elapsed() >= Duration::from_millis(60) {
            self.push_config_async();
        } else {
            self.pending_config_push = true;
        }
    }

    fn flush_pending_config_push(&mut self) {
        if self.pending_config_push && self.last_config_push.elapsed() >= Duration::from_millis(60)
        {
            self.push_config_async();
        }
    }

    fn apply_wallpaper_async(&mut self, id: &str) {
        self.confirm_delete_id = None;
        self.error_banner = None;

        if let Some(ref mon) = self.selected_monitor {
            self.local_config
                .per_monitor_wallpapers
                .insert(mon.clone(), id.to_string());
        } else {
            self.local_config.active_wallpaper = id.to_string();
            self.local_config.per_monitor_wallpapers.clear();
        }

        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        let _ = self.ipc_tx.send(UiIpcCmd::SetWallpaper {
            seq: self.mutation_seq,
            monitor: self.selected_monitor.clone(),
            wallpaper_id: id.to_string(),
        });
    }

    fn confirm_delete_wallpaper_async(&mut self, id: String, path: String) {
        self.confirm_delete_id = None;
        self.error_banner = None;
        self.thumbnails.remove(&id);
        self.video_thumb_in_flight.remove(&id);

        self.local_config.custom_wallpapers.retain(|w| w.id != id);
        self.local_config
            .per_monitor_wallpapers
            .retain(|_, v| v != &id);
        if self.local_config.active_wallpaper == id {
            self.local_config.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
        }

        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        let _ = self.ipc_tx.send(UiIpcCmd::DeleteWallpaper {
            seq: self.mutation_seq,
            id,
            path,
        });
    }

    /// Clean minimal full-width header: title + subtitle on the left, 3 animated navigation tabs below.
    fn render_header(&mut self, ui: &mut egui::Ui) {
        ui.set_min_width(ui.available_width());
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("OurWallpaper")
                        .font(FontId::proportional(20.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("v0.1")
                        .font(FontId::proportional(11.0))
                        .strong()
                        .color(ACCENT_CYAN),
                );
            });
            ui.label(
                RichText::new("Ultra-Light GPU Live Wallpaper Engine")
                    .font(FontId::proportional(11.5))
                    .color(TEXT_MUTED),
            );
        });

        ui.add_space(10.0);

        let prev_tab = self.tab;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            animated_tab_button(ui, &mut self.tab, ActiveTab::Library, "Library");
            animated_tab_button(ui, &mut self.tab, ActiveTab::AddWallpaper, "Add Wallpaper");
            animated_tab_button(
                ui,
                &mut self.tab,
                ActiveTab::Performance,
                "Performance & Rules",
            );
        });

        if self.tab != prev_tab {
            self.confirm_delete_id = None;
            if self.tab == ActiveTab::Library {
                self.request_async_poll(true);
            }
        }
    }

    fn render_library_tab(&mut self, ui: &mut egui::Ui) {
        let total_custom = self.local_config.custom_wallpapers.len();
        let total_shaders = BUILTIN_SHADERS.len();

        // Row 1: Sleek Library Toolbar — Filter Pills + Live Search + Target Display Selector
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;

            let videos_lbl = if total_custom > 0 {
                format!("My Videos ({total_custom})")
            } else {
                "My Videos".to_string()
            };
            let shaders_lbl = format!("Shaders ({total_shaders})");

            if animated_pill(
                ui,
                "lib_filter_all",
                "All",
                self.library_filter == LibraryFilter::All,
                true,
                ACCENT_CYAN,
            )
            .clicked()
            {
                self.library_filter = LibraryFilter::All;
            }
            if animated_pill(
                ui,
                "lib_filter_videos",
                &videos_lbl,
                self.library_filter == LibraryFilter::MyVideos,
                true,
                ACCENT_CYAN,
            )
            .clicked()
            {
                self.library_filter = LibraryFilter::MyVideos;
            }
            if animated_pill(
                ui,
                "lib_filter_shaders",
                &shaders_lbl,
                self.library_filter == LibraryFilter::Shaders,
                true,
                ACCENT_INDIGO,
            )
            .clicked()
            {
                self.library_filter = LibraryFilter::Shaders;
            }

            ui.add_space(6.0);

            // Compact live Search input with inline clear `×` button
            Frame::new()
                .fill(BG_SURFACE_ALT)
                .corner_radius(CornerRadius::same(16))
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .inner_margin(Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let search_w = if self.known_monitors.len() > 1 {
                            175.0
                        } else {
                            220.0
                        };
                        ui.add(
                            egui::TextEdit::singleline(&mut self.search_query)
                                .hint_text("Search wallpapers...")
                                .frame(Frame::NONE)
                                .desired_width(search_w),
                        );
                        if !self.search_query.is_empty()
                            && ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("×").size(13.0).color(TEXT_MUTED),
                                    )
                                    .frame(false),
                                )
                                .on_hover_text("Clear search")
                                .clicked()
                        {
                            self.search_query.clear();
                        }
                    });
                });

            // Right-aligned Per-Monitor Target Display selector
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let current_display_label = if self.local_config.monitor_layout
                    == MonitorLayout::SpanAll
                {
                    "Span All Displays".to_string()
                } else if let Some(ref dev) = self.selected_monitor {
                    self.known_monitors
                        .iter()
                        .find(|m| &m.device_name == dev)
                        .map(|m| format!("Display {} · {}×{}", m.index + 1, m.width, m.height))
                        .unwrap_or_else(|| "All Monitors".to_string())
                } else {
                    "All Monitors".to_string()
                };

                let mut layout_changed = false;
                egui::ComboBox::from_id_salt("target_display_picker")
                    .width(178.0)
                    .selected_text(
                        RichText::new(current_display_label)
                            .size(12.0)
                            .color(TEXT_PRIMARY),
                    )
                    .show_ui(ui, |ui| {
                        let all_selected = self.local_config.monitor_layout
                            == MonitorLayout::PerMonitor
                            && self.selected_monitor.is_none();
                        if ui.selectable_label(all_selected, "All Monitors").clicked() {
                            if self.local_config.monitor_layout != MonitorLayout::PerMonitor {
                                self.local_config.monitor_layout = MonitorLayout::PerMonitor;
                                layout_changed = true;
                            }
                            self.selected_monitor = None;
                        }

                        for m in &self.known_monitors {
                            let label = format!(
                                "Display {} · {}×{}{}",
                                m.index + 1,
                                m.width,
                                m.height,
                                if m.is_primary { " ★" } else { "" }
                            );
                            let is_sel = self.local_config.monitor_layout
                                == MonitorLayout::PerMonitor
                                && self.selected_monitor.as_deref() == Some(m.device_name.as_str());
                            if ui.selectable_label(is_sel, label).clicked() {
                                if self.local_config.monitor_layout != MonitorLayout::PerMonitor {
                                    self.local_config.monitor_layout = MonitorLayout::PerMonitor;
                                    layout_changed = true;
                                }
                                self.selected_monitor = Some(m.device_name.clone());
                            }
                        }

                        if self.known_monitors.len() > 1 {
                            ui.separator();
                            let span_sel =
                                self.local_config.monitor_layout == MonitorLayout::SpanAll;
                            if ui
                                .selectable_label(span_sel, "Span Single Canvas")
                                .clicked()
                                && !span_sel
                            {
                                self.local_config.monitor_layout = MonitorLayout::SpanAll;
                                self.selected_monitor = None;
                                layout_changed = true;
                            }
                        }
                    });

                if layout_changed {
                    self.push_config_async();
                }
            });
        });

        ui.add_space(10.0);

        // Row 2: Compact Live Active Wallpaper Quick-Tune Bar (Brightness · Speed · Fit)
        self.render_quick_tune_bar(ui);

        let active_id = self
            .selected_monitor
            .as_deref()
            .and_then(|m| self.local_config.per_monitor_wallpapers.get(m))
            .cloned()
            .unwrap_or_else(|| self.local_config.active_wallpaper.clone());

        let query = self.search_query.trim().to_ascii_lowercase();
        let show_videos = matches!(
            self.library_filter,
            LibraryFilter::All | LibraryFilter::MyVideos
        );
        let show_shaders = matches!(
            self.library_filter,
            LibraryFilter::All | LibraryFilter::Shaders
        );

        let filtered_custom: Vec<CustomWallpaper> = if show_videos {
            self.local_config
                .custom_wallpapers
                .iter()
                .filter(|cw| {
                    query.is_empty()
                        || cw.name.to_ascii_lowercase().contains(&query)
                        || cw.description.to_ascii_lowercase().contains(&query)
                })
                .cloned()
                .collect()
        } else {
            Vec::new()
        };

        let filtered_shaders: Vec<&BuiltinShader> = if show_shaders {
            BUILTIN_SHADERS
                .iter()
                .filter(|sh| {
                    query.is_empty()
                        || sh.name.to_ascii_lowercase().contains(&query)
                        || sh.subtitle.to_ascii_lowercase().contains(&query)
                })
                .collect()
        } else {
            Vec::new()
        };

        // Strict 3-column responsive grid inside ScrollArea with zero horizontal overflow.
        let spacing = 12.0;
        let avail_w = (ui.available_width() - 4.0).max(360.0);
        let cols: usize = if avail_w >= 620.0 { 3 } else { 2 };
        let card_w = ((avail_w - spacing * (cols as f32 - 1.0)) / cols as f32).floor();

        let mut clicked_apply: Option<String> = None;
        let mut request_confirm_id: Option<String> = None;
        let mut cancel_confirm = false;
        let mut confirmed_delete: Option<(String, String)> = None;

        // Section 1 (AT THE VERY TOP): My Wallpapers (user-downloaded + folder-synced, newest first)
        if !filtered_custom.is_empty() {
            ui.add_space(12.0);
            let folder_dir = self.local_config.resolved_wallpapers_dir();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("My Wallpapers")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(format!("({})", filtered_custom.len()))
                        .font(FontId::proportional(12.0))
                        .color(TEXT_MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .small_button(RichText::new("Open Folder").size(11.0).color(TEXT_MUTED))
                        .clicked()
                    {
                        open_folder_in_explorer(&folder_dir);
                    }
                });
            });
            ui.add_space(8.0);

            for row in filtered_custom.chunks(cols) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for cw in row {
                        let is_active = active_id == cw.id;
                        let is_confirming =
                            self.confirm_delete_id.as_deref() == Some(cw.id.as_str());
                        let thumb = self.thumbnails.get(&cw.id);
                        match draw_video_wallpaper_card(
                            ui,
                            cw,
                            thumb,
                            card_w,
                            is_active,
                            is_confirming,
                        ) {
                            VideoCardAction::Apply => clicked_apply = Some(cw.id.clone()),
                            VideoCardAction::RequestDelete => {
                                request_confirm_id = Some(cw.id.clone());
                            }
                            VideoCardAction::ConfirmDelete => {
                                confirmed_delete = Some((cw.id.clone(), cw.path.clone()));
                            }
                            VideoCardAction::CancelDelete => {
                                cancel_confirm = true;
                            }
                            VideoCardAction::None => {}
                        }
                    }
                });
                ui.add_space(spacing);
            }
            ui.add_space(2.0);
        } else if self.library_filter == LibraryFilter::MyVideos && query.is_empty() {
            ui.add_space(18.0);
            Frame::new()
                .fill(BG_CARD)
                .corner_radius(CornerRadius::same(12))
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .inner_margin(Margin::same(24))
                .show(ui, |ui| {
                    ui.set_min_width((ui.available_width() - 50.0).max(300.0));
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("No custom video wallpapers yet")
                                .font(FontId::proportional(14.5))
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Download a video from any URL or drop .mp4/.webm files into your Wallpapers folder.",
                            )
                            .font(FontId::proportional(12.0))
                            .color(TEXT_MUTED),
                        );
                        ui.add_space(12.0);
                        let add_btn = egui::Button::new(
                            RichText::new("Add Video Wallpaper")
                                .strong()
                                .color(Color32::from_rgb(10, 14, 22)),
                        )
                        .fill(ACCENT_CYAN)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(Vec2::new(172.0, 34.0));
                        if ui.add(add_btn).clicked() {
                            self.tab = ActiveTab::AddWallpaper;
                        }
                    });
                });
        }

        // Section 2: Built-In Wallpapers (5 procedural GPU showcase shaders)
        if !filtered_shaders.is_empty() {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Built-In Wallpapers")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(format!("({})", filtered_shaders.len()))
                        .font(FontId::proportional(12.0))
                        .color(TEXT_MUTED),
                );
            });
            ui.add_space(8.0);

            for row in filtered_shaders.chunks(cols) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for shader in row {
                        let is_active = active_id == shader.id;
                        let thumb = self.thumbnails.get(shader.id);
                        if draw_builtin_shader_card(ui, shader, thumb, card_w, is_active) {
                            clicked_apply = Some(shader.id.to_string());
                        }
                    }
                });
                ui.add_space(spacing);
            }
        }

        // Empty search state
        if filtered_custom.is_empty() && filtered_shaders.is_empty() && !query.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.label(
                    RichText::new(format!("No wallpapers match \"{}\"", self.search_query.trim()))
                        .font(FontId::proportional(14.0))
                        .color(TEXT_MUTED),
                );
                ui.add_space(8.0);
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
        if let Some((del_id, del_path)) = confirmed_delete {
            self.confirm_delete_wallpaper_async(del_id, del_path);
        } else if let Some(id) = clicked_apply {
            self.apply_wallpaper_async(&id);
        }
    }

    /// Sleek compact Live Wallpaper Quick-Tune bar (Brightness · Speed · Video Fit)
    /// wired directly over IPC into all WGSL shaders & Media Foundation `PtsPacer`.
    fn render_quick_tune_bar(&mut self, ui: &mut egui::Ui) {
        let mut live_changed = false;
        let mut commit_immediate = false;

        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(10))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::symmetric(14, 9))
            .show(ui, |ui| {
                ui.set_min_width((ui.available_width() - 30.0).max(360.0));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    // 1. Brightness (30% - 100%)
                    ui.label(
                        RichText::new("Brightness")
                            .size(12.0)
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    let mut bright_pct = (self.local_config.brightness * 100.0).round() as u32;
                    let bright_slider = ui.add(
                        egui::Slider::new(
                            &mut bright_pct,
                            ((MIN_BRIGHTNESS * 100.0) as u32)..=((MAX_BRIGHTNESS * 100.0) as u32),
                        )
                        .suffix("%")
                        .show_value(true),
                    );
                    if bright_slider.changed() {
                        self.local_config.brightness =
                            (bright_pct as f32 / 100.0).clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS);
                        live_changed = true;
                    }
                    if bright_slider.drag_stopped() {
                        commit_immediate = true;
                    }

                    ui.separator();

                    // 2. Speed (0.25x - 2.00x) with instant 1.0x reset pill
                    ui.label(
                        RichText::new("Speed")
                            .size(12.0)
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    let speed_slider = ui.add(
                        egui::Slider::new(
                            &mut self.local_config.playback_speed,
                            MIN_PLAYBACK_SPEED..=MAX_PLAYBACK_SPEED,
                        )
                        .step_by(0.05)
                        .fixed_decimals(2)
                        .suffix("×"),
                    );
                    if speed_slider.changed() {
                        live_changed = true;
                    }
                    if speed_slider.drag_stopped() {
                        commit_immediate = true;
                    }
                    let speed_modified = (self.local_config.playback_speed - 1.0).abs() > 0.01;
                    let reset_speed = ui.add_enabled(
                        speed_modified,
                        egui::Button::new(
                            RichText::new("1.0×").size(11.0).color(if speed_modified {
                                ACCENT_CYAN
                            } else {
                                TEXT_MUTED
                            }),
                        )
                        .fill(if speed_modified {
                            Color32::from_rgba_unmultiplied(56, 189, 248, 28)
                        } else {
                            BG_SURFACE_ALT
                        })
                        .stroke(Stroke::new(
                            1.0,
                            if speed_modified {
                                ACCENT_CYAN
                            } else {
                                BORDER_SUBTLE
                            },
                        ))
                        .corner_radius(CornerRadius::same(12))
                        .min_size(Vec2::new(40.0, 22.0)),
                    );
                    if reset_speed.on_hover_text("Reset playback speed to 1.0×").clicked() {
                        self.local_config.playback_speed = 1.0;
                        live_changed = true;
                        commit_immediate = true;
                    }

                    // 3. Video Fit quick segmented pills (right-aligned)
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        for mode in [VideoScaling::Stretch, VideoScaling::Fit, VideoScaling::Fill] {
                            let is_sel = self.local_config.video_scaling == mode;
                            if compact_segment_pill(
                                ui,
                                ("qt_fit", mode.as_u32()),
                                mode.short_label(),
                                is_sel,
                            )
                            .clicked()
                                && !is_sel
                            {
                                self.local_config.video_scaling = mode;
                                live_changed = true;
                                commit_immediate = true;
                            }
                        }
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Fit")
                                .size(12.0)
                                .strong()
                                .color(TEXT_MUTED),
                        );
                    });
                });
            });

        if live_changed || commit_immediate {
            self.schedule_live_config_push(commit_immediate);
        }
    }

    fn render_add_wallpaper_tab(&mut self, ui: &mut egui::Ui) {
        let mut trigger_probe = false;
        let mut trigger_download: Option<(VideoProbeInfo, String, QualityTier, u32)> = None;
        let mut trigger_reset = false;
        let save_dir = self.local_config.resolved_wallpapers_dir();

        // Card 1: Two-Step Multi-Platform Video URL Quality & FPS Picker
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(20))
            .show(ui, |ui| {
                let inner_w = (ui.available_width() - 42.0).max(360.0);
                ui.set_width(inner_w);

                ui.label(
                    RichText::new("Import from Video URL")
                        .font(FontId::proportional(16.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Supports YouTube, X, Instagram, TikTok & more — Up to 4K · 60 FPS",
                    )
                    .font(FontId::proportional(12.5))
                    .color(TEXT_MUTED),
                );
                ui.add_space(14.0);

                match &mut self.url_flow {
                    VideoUrlFlowState::Idle => {
                        ui.horizontal(|ui| {
                            let button_w = 128.0;
                            let input_w = (inner_w - button_w - 12.0).max(240.0);

                            let enter_pressed = ui
                                .add(
                                    egui::TextEdit::singleline(&mut self.video_url_input)
                                        .hint_text(
                                            "Paste link from YouTube, X (Twitter), Instagram, TikTok...",
                                        )
                                        .desired_width(input_w)
                                        .margin(Margin::symmetric(10, 8)),
                                )
                                .lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter));

                            let btn = egui::Button::new(
                                RichText::new("Download")
                                    .strong()
                                    .color(Color32::from_rgb(10, 14, 22)),
                            )
                            .fill(ACCENT_CYAN)
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(button_w, 34.0));

                            if ui.add(btn).clicked() || enter_pressed {
                                trigger_probe = true;
                            }
                        });
                    }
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
                    } => {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Name:")
                                    .strong()
                                    .color(TEXT_MUTED)
                                    .size(12.5),
                            );
                            ui.add_space(6.0);
                            let name_w = (inner_w - 64.0).max(240.0);
                            ui.add(
                                egui::TextEdit::singleline(custom_name)
                                    .hint_text("Wallpaper display name")
                                    .desired_width(name_w)
                                    .margin(Margin::symmetric(10, 7)),
                            );
                        });

                        ui.add_space(12.0);

                        // Row 1 — Quality pills (480p | 720p | 1080p | 2K | 4K)
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Quality:")
                                    .strong()
                                    .color(TEXT_MUTED)
                                    .size(12.5),
                            );
                            ui.add_space(6.0);
                            for t_info in info.tiers {
                                let is_sel = *selected_tier == t_info.tier;
                                let pill_resp = animated_pill(
                                    ui,
                                    ("tier_pill", t_info.tier.height()),
                                    t_info.tier.label(),
                                    is_sel,
                                    t_info.available,
                                    ACCENT_CYAN,
                                );
                                if t_info.available && pill_resp.clicked() {
                                    *selected_tier = t_info.tier;
                                    *selected_fps = if t_info.has_60fps { 60 } else { 30 };
                                } else if !t_info.available {
                                    pill_resp.on_disabled_hover_text("Not available for this video");
                                }
                            }
                        });

                        ui.add_space(8.0);

                        // Row 2 — Frame Rate pills (30 FPS | 60 FPS)
                        let cur_tier_info = info.tier_info(*selected_tier);
                        if !cur_tier_info.has_60fps && *selected_fps > 30 {
                            *selected_fps = 30;
                        }
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Frame Rate:")
                                    .strong()
                                    .color(TEXT_MUTED)
                                    .size(12.5),
                            );
                            ui.add_space(6.0);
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
                                p60.on_disabled_hover_text(
                                    "60 FPS is not available at this resolution",
                                );
                            }
                        });

                        ui.add_space(14.0);

                        ui.horizontal(|ui| {
                            let dl_btn = egui::Button::new(
                                RichText::new("Download & Apply")
                                    .strong()
                                    .color(Color32::from_rgb(10, 14, 22)),
                            )
                            .fill(ACCENT_CYAN)
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(164.0, 36.0));
                            if ui.add(dl_btn).clicked() {
                                trigger_download = Some((
                                    info.clone(),
                                    custom_name.clone(),
                                    *selected_tier,
                                    *selected_fps,
                                ));
                            }

                            ui.add_space(6.0);

                            let reset_btn = egui::Button::new(
                                RichText::new("Reset / Change Link").color(TEXT_MUTED),
                            )
                            .corner_radius(CornerRadius::same(8))
                            .min_size(Vec2::new(146.0, 36.0));
                            if ui.add(reset_btn).clicked() {
                                trigger_reset = true;
                            }
                        });
                    }
                    VideoUrlFlowState::Downloading {
                        custom_name,
                        selected_tier,
                        selected_fps,
                        cancel,
                        status,
                        progress,
                        ..
                    } => {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Name:")
                                    .strong()
                                    .color(TEXT_MUTED)
                                    .size(12.0),
                            );
                            ui.add(
                                egui::TextEdit::singleline(custom_name)
                                    .desired_width((inner_w - 170.0).max(200.0))
                                    .margin(Margin::symmetric(8, 5)),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "{} · {} FPS",
                                    selected_tier.label(),
                                    selected_fps
                                ))
                                .font(FontId::proportional(11.5))
                                .color(ACCENT_CYAN),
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
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Saving to: {}", save_dir.display()))
                            .font(FontId::proportional(11.0))
                            .color(TEXT_MUTED),
                    );
                    if ui
                        .small_button(RichText::new("Open Folder").size(11.0))
                        .clicked()
                    {
                        open_folder_in_explorer(&save_dir);
                    }
                });

                if let Some(ref err_msg) = self.url_error {
                    ui.add_space(10.0);
                    Frame::new()
                        .fill(Color32::from_rgb(20, 14, 24))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, ACCENT_ROSE.linear_multiply(0.75)))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(err_msg).color(ACCENT_ROSE).size(12.0));
                        });
                }
            });

        if trigger_probe {
            self.start_video_url_probe(ui.ctx());
        } else if let Some((info, custom_name, tier, fps)) = trigger_download {
            self.start_video_url_download(ui.ctx(), info, custom_name, tier, fps);
        } else if trigger_reset {
            self.url_flow = VideoUrlFlowState::Idle;
            self.url_error = None;
        }

        ui.add_space(16.0);

        // Card 2: Import Local Video File
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(20))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 42.0).max(360.0));

                ui.label(
                    RichText::new("Import Local Video File")
                        .font(FontId::proportional(16.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Select any local .mp4, .mkv, .webm, or .mov video file from your PC for smooth, \
                         hardware-accelerated looping wallpaper playback.",
                    )
                    .font(FontId::proportional(12.5))
                    .color(TEXT_MUTED),
                );
                ui.add_space(14.0);

                let pick_btn = egui::Button::new(
                    RichText::new("Browse Video File (.mp4 / .mkv / .webm / .mov)")
                        .strong()
                        .color(TEXT_PRIMARY),
                )
                .min_size(Vec2::new(310.0, 36.0))
                .corner_radius(CornerRadius::same(8));

                if ui.add(pick_btn).clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .add_filter("Video Files", &["mp4", "mkv", "webm", "mov"])
                        .pick_file()
                {
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Local Video")
                        .to_string();
                    let path_str = path.to_string_lossy().to_string();
                    self.insert_local_custom_wallpaper(
                        name.clone(),
                        path_str.clone(),
                        false,
                        "Local hardware-accelerated video".to_string(),
                        true,
                    );
                    self.queue_missing_video_thumbnails(ui.ctx().clone());
                    self.error_banner = None;
                    self.library_filter = LibraryFilter::All;
                    self.search_query.clear();
                    self.tab = ActiveTab::Library;

                    self.mutation_seq = self.mutation_seq.wrapping_add(1);
                    let _ = self.ipc_tx.send(UiIpcCmd::ImportVideo {
                        seq: self.mutation_seq,
                        name,
                        path: path_str,
                        from_youtube: false,
                        source_label: None,
                        apply: true,
                    });
                }
            });
    }

    fn render_performance_tab(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;

        // Card 1: Rendering & Frame Pacing (with 144 FPS preset!)
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 38.0).max(360.0));
                ui.label(
                    RichText::new("Rendering & Frame Pacing")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    ui.label(RichText::new("FPS Cap:").color(TEXT_MUTED).size(12.5));
                    ui.add_space(4.0);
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

                ui.add_space(8.0);
                if ui
                    .add(
                        egui::Slider::new(&mut self.local_config.fps_cap, 0..=240)
                            .text("Custom FPS Cap (0 = Unlimited)"),
                    )
                    .changed()
                {
                    dirty = true;
                }

                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Video Scaling Mode:")
                            .color(TEXT_MUTED)
                            .size(12.5),
                    );
                    ui.add_space(4.0);
                    for mode in [VideoScaling::Fill, VideoScaling::Fit, VideoScaling::Stretch] {
                        if animated_pill(
                            ui,
                            ("perf_scaling", mode.as_u32()),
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

        ui.add_space(12.0);

        // Card 2: Smart Fullscreen / Game Pause & Battery Power Saver
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 38.0).max(360.0));
                ui.label(
                    RichText::new("Smart Fullscreen / Game Pause")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Automatically pauses rendering and frees GPU video memory when games or fullscreen videos are active.",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_MUTED),
                );
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    for mode in [
                        PauseMode::Fullscreen,
                        PauseMode::Maximized,
                        PauseMode::AlwaysRun,
                    ] {
                        if animated_pill(
                            ui,
                            ("pause_mode", mode.label()),
                            mode.label(),
                            self.local_config.pause_mode == mode,
                            true,
                            ACCENT_CYAN,
                        )
                        .clicked()
                        {
                            self.local_config.pause_mode = mode;
                            dirty = true;
                        }
                    }
                });

                ui.add_space(14.0);
                if animated_toggle_row(
                    ui,
                    "toggle_battery_pause",
                    &mut self.local_config.pause_on_battery,
                    "Pause automatically when on Battery / Power Saver",
                    "Halts GPU rendering on unplugged laptops or when Windows Energy Saver is active",
                ) {
                    dirty = true;
                }
            });

        ui.add_space(12.0);

        // Card 3: Wallpaper Storage Folder with live storage usage badge
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 38.0).max(360.0));
                let (vid_count, vid_bytes) = self.folder_stats;
                let stats_text = format!(
                    "{vid_count} {} · {} used",
                    if vid_count == 1 { "video" } else { "videos" },
                    format_storage_bytes(vid_bytes)
                );

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Wallpaper Storage Folder")
                            .font(FontId::proportional(15.0))
                            .strong()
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
                                        .font(FontId::proportional(11.5))
                                        .strong()
                                        .color(ACCENT_INDIGO),
                                );
                            });
                    });
                });

                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Videos downloaded or dropped into this folder sync automatically into My Wallpapers.",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_MUTED),
                );
                ui.add_space(6.0);
                let active_dir = self.local_config.resolved_wallpapers_dir();
                ui.label(
                    RichText::new(active_dir.display().to_string())
                        .font(FontId::proportional(12.0))
                        .color(ACCENT_CYAN),
                );
                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    if ui.button("Change Folder...").clicked()
                        && let Some(folder) = rfd::FileDialog::new()
                            .set_directory(&active_dir)
                            .pick_folder()
                    {
                        self.local_config.wallpapers_dir =
                            Some(folder.to_string_lossy().to_string());
                        dirty = true;
                    }

                    if ui.button("Open Folder").clicked() {
                        open_folder_in_explorer(&active_dir);
                    }
                });
            });

        ui.add_space(12.0);

        // Card 4: Controls & Windows Startup (custom animated toggle switches; zero audio controls)
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 38.0).max(360.0));
                ui.label(
                    RichText::new("Controls & Startup")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(10.0);

                if animated_toggle_row(
                    ui,
                    "toggle_mouse_reactive",
                    &mut self.local_config.mouse_reactive,
                    "Enable Mouse Reactivity",
                    "Subtle cursor parallax and ripple physics on built-in procedural shaders",
                ) {
                    dirty = true;
                }

                ui.add_space(10.0);
                let mut startup_enabled = self.start_with_windows;
                if animated_toggle_row(
                    ui,
                    "toggle_start_windows",
                    &mut startup_enabled,
                    "Start OurWallpaper automatically with Windows",
                    "Launches quietly in the system tray when you sign in",
                ) {
                    self.start_with_windows = startup_enabled;
                    let _ = self.ipc_tx.send(UiIpcCmd::SetStartWithWindows {
                        enabled: startup_enabled,
                    });
                }
            });

        if dirty {
            self.push_config_async();
        }
    }

    fn tick_smoke_test(&mut self, ctx: &egui::Context) {
        if !self.smoke_test || self.smoke_done.load(Ordering::Relaxed) {
            return;
        }

        let elapsed = self.smoke_started.elapsed();
        if elapsed >= Duration::from_millis(400) {
            if let Some((hwnd, visible, left, top, right, bottom)) =
                inspect_window_by_title(CONTROL_PANEL_TITLE)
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
                    st.header_width = self.last_header_rect.width();
                    st.header_bottom = self.last_header_rect.bottom();
                    st.content_top = self.last_content_top;
                    st.init_ms = self.init_ms;
                    st.thumbs_loaded = BUILTIN_SHADERS
                        .iter()
                        .filter(|s| self.thumbnails.contains_key(s.id))
                        .count();

                    let header_full_width = st.header_width >= (DEFAULT_WIN_W - 24.0);
                    let content_unclipped = st.content_top >= st.header_bottom - 1.0;

                    if visible
                        && width >= 700
                        && height >= 480
                        && on_screen
                        && header_full_width
                        && content_unclipped
                    {
                        st.verified = true;
                    } else if elapsed >= Duration::from_secs(2) {
                        st.error = Some(format!(
                            "UI verification failed: visible={visible}, size={width}x{height}, on_screen={on_screen}, header_width={:.0}, header_bottom={:.0}, content_top={:.0}",
                            st.header_width, st.header_bottom, st.content_top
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
}

impl eframe::App for ControlPanelApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.focused_once {
            self.focused_once = true;
            bring_window_to_foreground(CONTROL_PANEL_TITLE);
        }

        self.poll_ipc_events(ui.ctx());
        self.flush_pending_config_push();
        self.poll_thumbnails(ui.ctx());
        self.poll_video_url_flow(ui.ctx());
        self.tick_smoke_test(ui.ctx());

        let poll_interval = if self.tab == ActiveTab::Library {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(2000)
        };
        if self.last_poll.elapsed() >= poll_interval {
            self.request_async_poll(self.tab == ActiveTab::Library);
        }

        let repaint_ms = if self.is_url_busy()
            || self.pending_config_push
            || self.smoke_test
            || self.thumbnails.len() < BUILTIN_SHADERS.len()
        {
            60
        } else {
            400
        };
        ui.ctx()
            .request_repaint_after(Duration::from_millis(repaint_ms));

        let header_resp = egui::Panel::top("ourwallpaper_header")
            .frame(
                Frame::new()
                    .fill(BG_HEADER)
                    .inner_margin(Margin::symmetric(20, 14))
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE)),
            )
            .show(ui, |ui| {
                self.render_header(ui);
            });
        self.last_header_rect = header_resp.response.rect;

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG_CANVAS)
                    .inner_margin(Margin::symmetric(20, 14)),
            )
            .show(ui, |ui| {
                self.last_content_top = ui.cursor().top();

                // Error-only banner (never cluttered with green success banners)
                let mut dismiss_error = false;
                if let Some(ref err_msg) = self.error_banner {
                    Frame::new()
                        .fill(Color32::from_rgb(24, 14, 22))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, ACCENT_ROSE))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_min_width((ui.available_width() - 26.0).max(200.0));
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(err_msg).color(ACCENT_ROSE).size(12.5));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .small_button(RichText::new("×").color(TEXT_MUTED))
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

                egui::ScrollArea::vertical()
                    .id_salt(self.tab)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(2.0);
                        match self.tab {
                            ActiveTab::Library => self.render_library_tab(ui),
                            ActiveTab::AddWallpaper => self.render_add_wallpaper_tab(ui),
                            ActiveTab::Performance => self.render_performance_tab(ui),
                        }
                    });
            });
    }
}

/// Send an IPC request to the running daemon; if the daemon isn't running yet, automatically
/// spawn `ourwallpaper.exe --daemon`, wait briefly for IPC readiness, and retry the request.
/// Always executed on the background `ourwallpaper-ui-ipc` worker thread (never on the GUI thread!).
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

fn open_folder_in_explorer(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    let _ = Command::new("explorer.exe").arg(path).spawn();
}

/// Smoothly animated top navigation tab with interpolated pill background and glowing bottom indicator.
fn animated_tab_button(
    ui: &mut egui::Ui,
    current: &mut ActiveTab,
    target: ActiveTab,
    label: &str,
) {
    let selected = *current == target;
    let id = ui.scope_id().with("nav_tab").with(target);
    let sel_t = ui.ctx().animate_bool_with_time(id, selected, 0.14);

    let text_galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(13.0),
        TEXT_PRIMARY,
    );
    let desired = Vec2::new(text_galley.size().x + 26.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(id.with("hov"), resp.hovered() && !selected, 0.12);

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if resp.clicked() {
        *current = target;
    }

    let base_fill = lerp_color(Color32::TRANSPARENT, BG_CARD_HOVER, hov_t);
    let active_fill = Color32::from_rgba_unmultiplied(56, 189, 248, 30);
    let fill = lerp_color(base_fill, active_fill, sel_t);

    let border_col = lerp_color(
        lerp_color(Color32::TRANSPARENT, BORDER_SUBTLE, hov_t),
        Color32::from_rgba_unmultiplied(56, 189, 248, 165),
        sel_t,
    );
    let text_col = lerp_color(lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t), ACCENT_CYAN, sel_t);

    ui.painter().rect_filled(rect, CornerRadius::same(8), fill);
    if border_col.a() > 2 {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(8),
            Stroke::new(1.0, border_col),
            StrokeKind::Inside,
        );
    }

    // Subtle animated glowing underline accent
    if sel_t > 0.02 {
        let bar_w = (rect.width() - 18.0) * sel_t;
        let bar_rect = Rect::from_center_size(
            pos2(rect.center().x, rect.bottom() - 2.0),
            Vec2::new(bar_w.max(4.0), 2.0),
        );
        ui.painter().rect_filled(
            bar_rect,
            CornerRadius::same(2),
            lerp_color(ACCENT_INDIGO, ACCENT_CYAN, sel_t),
        );
    }

    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(13.0),
        text_col,
    );
}

/// Smoothly animated pill selector with hover elevation and glowing active ring.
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
            Color32::from_rgb(13, 16, 25),
            Color32::from_rgb(26, 32, 46),
            Color32::from_rgb(72, 82, 104),
        )
    } else {
        let idle_fill = lerp_color(Color32::from_rgb(21, 27, 42), BG_CARD_HOVER, hov_t);
        let sel_fill = Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 34);
        let fill = lerp_color(idle_fill, sel_fill, sel_t);

        let idle_stroke = lerp_color(BORDER_SUBTLE, Color32::from_rgb(60, 74, 102), hov_t);
        let stroke = lerp_color(idle_stroke, accent, sel_t);

        let text = lerp_color(lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t), accent, sel_t);
        (fill, stroke, text)
    };

    ui.painter().rect_filled(rect, CornerRadius::same(14), fill);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(14),
        Stroke::new(if selected && enabled { 1.3 } else { 1.0 }, stroke_col),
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

/// Compact animated pill for the Live Quick-Tune bar (`Fill` | `Fit` | `Stretch`).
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
        FontId::proportional(11.5),
        TEXT_PRIMARY,
    );
    let desired = Vec2::new((galley.size().x + 16.0).max(42.0), 23.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());
    let hov_t = ui
        .ctx()
        .animate_bool_with_time(id.with("hov"), resp.hovered() && !selected, 0.12);

    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let fill = lerp_color(
        lerp_color(BG_SURFACE_ALT, BG_CARD_HOVER, hov_t),
        Color32::from_rgba_unmultiplied(56, 189, 248, 34),
        sel_t,
    );
    let border = lerp_color(BORDER_SUBTLE, ACCENT_CYAN, sel_t);
    let text = lerp_color(
        lerp_color(TEXT_MUTED, TEXT_PRIMARY, hov_t),
        ACCENT_CYAN,
        sel_t,
    );

    ui.painter().rect_filled(rect, CornerRadius::same(11), fill);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(11),
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(11.5),
        text,
    );
    resp
}

/// Custom-drawn animated toggle switch row replacing plain checkboxes across `Performance & Rules`.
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

    ui.horizontal(|ui| {
        let switch_size = Vec2::new(40.0, 22.0);
        let (rect, resp) = ui.allocate_exact_size(switch_size, Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if resp.clicked() {
            *value = !*value;
            changed = true;
        }

        let track_off = Color32::from_rgb(30, 38, 56);
        let track_on = lerp_color(ACCENT_INDIGO, ACCENT_CYAN, 0.65);
        let track_col = lerp_color(track_off, track_on, anim);
        let border_col = lerp_color(BORDER_SUBTLE, ACCENT_CYAN, anim);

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
        let knob_col = lerp_color(Color32::from_rgb(180, 192, 215), Color32::WHITE, anim);
        ui.painter()
            .circle_filled(pos2(knob_x, rect.center().y), radius, knob_col);

        ui.add_space(6.0);
        ui.vertical(|ui| {
            let lbl_resp = ui.add(
                egui::Label::new(
                    RichText::new(title)
                        .font(FontId::proportional(13.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                )
                .sense(Sense::click()),
            );
            if lbl_resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if lbl_resp.clicked() {
                *value = !*value;
                changed = true;
            }
            ui.label(
                RichText::new(subtitle)
                    .font(FontId::proportional(11.2))
                    .color(TEXT_MUTED),
            );
        });
    });

    changed
}

fn placeholder_gradient_colors(id: &str) -> (Color32, Color32) {
    match id {
        "aurora_veil" => (Color32::from_rgb(12, 46, 54), Color32::from_rgb(36, 22, 68)),
        "neon_plasma" => (Color32::from_rgb(48, 18, 72), Color32::from_rgb(12, 52, 74)),
        "cyber_horizon" => (Color32::from_rgb(66, 16, 56), Color32::from_rgb(76, 42, 22)),
        "starfield_nebula" => (Color32::from_rgb(14, 24, 52), Color32::from_rgb(56, 20, 48)),
        "reactive_ripples" => (Color32::from_rgb(14, 34, 52), Color32::from_rgb(28, 22, 56)),
        _ => (Color32::from_rgb(16, 22, 36), Color32::from_rgb(24, 34, 54)),
    }
}

/// Strictly bounded click-to-apply built-in wallpaper card with smooth hover glow & `SHADER` badge.
fn draw_builtin_shader_card(
    ui: &mut egui::Ui,
    shader: &BuiltinShader,
    thumb: Option<&TextureHandle>,
    card_w: f32,
    is_active: bool,
) -> bool {
    let pad = 8.0;
    let inner_w = (card_w - pad * 2.0 - 2.0).max(120.0);
    let thumb_h = (inner_w * (THUMB_HEIGHT as f32 / THUMB_WIDTH as f32)).round();
    let card_h = thumb_h + 72.0;
    let (g1, g2) = placeholder_gradient_colors(shader.id);

    let mut clicked = false;

    ui.allocate_ui_with_layout(
        Vec2::new(card_w, card_h),
        Layout::top_down(Align::Min),
        |ui| {
            let (card_rect, card_resp) =
                ui.allocate_exact_size(Vec2::new(card_w, card_h), Sense::click());
            let hovered = card_resp.hovered();
            if hovered {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if card_resp.clicked() {
                clicked = true;
            }

            let anim_id = ui.scope_id().with("shader_card").with(shader.id);
            let hov_t = ui.ctx().animate_bool_with_time(anim_id, hovered, 0.14);
            let act_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("act"), is_active, 0.16);

            // Subtle ambient glow ring on hover or active state
            let glow_strength = (hov_t * 0.65).max(act_t);
            if glow_strength > 0.02 {
                let glow_col = Color32::from_rgba_unmultiplied(
                    ACCENT_CYAN.r(),
                    ACCENT_CYAN.g(),
                    ACCENT_CYAN.b(),
                    (glow_strength * 42.0) as u8,
                );
                ui.painter().rect_stroke(
                    card_rect.expand(1.5),
                    CornerRadius::same(13),
                    Stroke::new(2.0, glow_col),
                    StrokeKind::Outside,
                );
            }

            let fill = lerp_color(lerp_color(BG_CARD, BG_CARD_HOVER, hov_t), BG_CARD_ACTIVE, act_t);
            let border = lerp_color(
                lerp_color(BORDER_SUBTLE, ACCENT_INDIGO, hov_t),
                ACCENT_CYAN,
                act_t.max(hov_t * 0.6),
            );
            let stroke_w = 1.0 + act_t * 0.8 + hov_t * 0.25;

            ui.painter()
                .rect_filled(card_rect, CornerRadius::same(12), fill);
            ui.painter().rect_stroke(
                card_rect,
                CornerRadius::same(12),
                Stroke::new(stroke_w, border),
                StrokeKind::Inside,
            );

            // 16:9 preview thumbnail with SHADER tag & glowing ACTIVE badge
            let thumb_rect = Rect::from_min_size(
                pos2(card_rect.left() + pad, card_rect.top() + pad),
                Vec2::new(inner_w, thumb_h),
            );
            paint_thumbnail_image(
                ui.painter(),
                thumb_rect,
                thumb,
                g1,
                g2,
                "Loading preview...",
                is_active,
                Some(("SHADER", ACCENT_INDIGO)),
            );

            let text_top = thumb_rect.bottom() + 8.0;
            let text_rect = Rect::from_min_max(
                pos2(card_rect.left() + pad + 2.0, text_top),
                pos2(card_rect.right() - pad - 2.0, card_rect.bottom() - pad),
            );
            let mut text_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(text_rect)
                    .layout(Layout::top_down(Align::Min)),
            );
            text_ui.add(
                egui::Label::new(
                    RichText::new(shader.name)
                        .font(FontId::proportional(13.5))
                        .strong()
                        .color(TEXT_PRIMARY),
                )
                .truncate()
                .selectable(false),
            );
            text_ui.add_space(2.0);
            text_ui.add(
                egui::Label::new(
                    RichText::new(shader.subtitle)
                        .font(FontId::proportional(11.0))
                        .color(TEXT_MUTED),
                )
                .wrap()
                .selectable(false),
            );
        },
    );

    clicked
}

enum VideoCardAction {
    None,
    Apply,
    RequestDelete,
    ConfirmDelete,
    CancelDelete,
}

/// Strictly bounded click-to-apply user video card with smooth hover glow, `VIDEO` badge,
/// and crisp top-right `×` delete button revealing an inline `Confirm Delete` / `Cancel` overlay.
fn draw_video_wallpaper_card(
    ui: &mut egui::Ui,
    cw: &CustomWallpaper,
    thumb: Option<&TextureHandle>,
    card_w: f32,
    is_active: bool,
    is_confirming_delete: bool,
) -> VideoCardAction {
    let pad = 8.0;
    let inner_w = (card_w - pad * 2.0 - 2.0).max(120.0);
    let thumb_h = (inner_w * (THUMB_HEIGHT as f32 / THUMB_WIDTH as f32)).round();
    let card_h = thumb_h + 62.0;
    let (g1, g2) = placeholder_gradient_colors(&cw.id);

    let mut action = VideoCardAction::None;

    ui.allocate_ui_with_layout(
        Vec2::new(card_w, card_h),
        Layout::top_down(Align::Min),
        |ui| {
            let (card_rect, card_resp) =
                ui.allocate_exact_size(Vec2::new(card_w, card_h), Sense::click());

            let thumb_rect = Rect::from_min_size(
                pos2(card_rect.left() + pad, card_rect.top() + pad),
                Vec2::new(inner_w, thumb_h),
            );

            let del_size = 24.0;
            let del_rect = Rect::from_min_size(
                pos2(thumb_rect.right() - del_size - 6.0, thumb_rect.top() + 6.0),
                Vec2::splat(del_size),
            );
            let del_resp = if !is_confirming_delete {
                Some(ui.interact(
                    del_rect,
                    ui.scope_id().with("del_wp").with(&cw.id),
                    Sense::click(),
                ))
            } else {
                None
            };

            let del_hovered = del_resp.as_ref().is_some_and(|r| r.hovered());
            let card_hovered = !is_confirming_delete && card_resp.hovered() && !del_hovered;

            if let Some(ref r) = del_resp
                && r.clicked()
            {
                action = VideoCardAction::RequestDelete;
            } else if !is_confirming_delete && card_resp.clicked() {
                action = VideoCardAction::Apply;
            }

            if del_hovered || card_hovered {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }

            let anim_id = ui.scope_id().with("video_card").with(&cw.id);
            let hov_t = ui.ctx().animate_bool_with_time(anim_id, card_hovered, 0.14);
            let act_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("act"), is_active, 0.16);
            let del_hov_t = ui
                .ctx()
                .animate_bool_with_time(anim_id.with("del"), del_hovered, 0.12);

            let glow_strength = (hov_t * 0.65).max(act_t);
            if glow_strength > 0.02 && !is_confirming_delete {
                let glow_col = Color32::from_rgba_unmultiplied(
                    ACCENT_CYAN.r(),
                    ACCENT_CYAN.g(),
                    ACCENT_CYAN.b(),
                    (glow_strength * 42.0) as u8,
                );
                ui.painter().rect_stroke(
                    card_rect.expand(1.5),
                    CornerRadius::same(13),
                    Stroke::new(2.0, glow_col),
                    StrokeKind::Outside,
                );
            }

            let fill = lerp_color(lerp_color(BG_CARD, BG_CARD_HOVER, hov_t), BG_CARD_ACTIVE, act_t);
            let border = if is_confirming_delete {
                ACCENT_ROSE
            } else {
                lerp_color(BORDER_SUBTLE, ACCENT_CYAN, act_t.max(hov_t * 0.8))
            };
            let stroke_w = if is_confirming_delete {
                1.8
            } else {
                1.0 + act_t * 0.8 + hov_t * 0.25
            };

            ui.painter()
                .rect_filled(card_rect, CornerRadius::same(12), fill);
            ui.painter().rect_stroke(
                card_rect,
                CornerRadius::same(12),
                Stroke::new(stroke_w, border),
                StrokeKind::Inside,
            );

            let kind_tag = match cw.kind {
                CustomWallpaperKind::YouTubeVideo => Some(("VIDEO", ACCENT_CYAN)),
                CustomWallpaperKind::Video => Some(("VIDEO", ACCENT_EMERALD)),
            };
            paint_thumbnail_image(
                ui.painter(),
                thumb_rect,
                thumb,
                g1,
                g2,
                "Loading video frame...",
                is_active && !is_confirming_delete,
                if is_confirming_delete { None } else { kind_tag },
            );

            if is_confirming_delete {
                ui.painter().rect_filled(
                    thumb_rect,
                    CornerRadius::same(8),
                    Color32::from_rgba_unmultiplied(10, 12, 20, 236),
                );
                ui.painter().rect_stroke(
                    thumb_rect,
                    CornerRadius::same(8),
                    Stroke::new(1.0, ACCENT_ROSE.linear_multiply(0.85)),
                    StrokeKind::Inside,
                );

                let overlay_rect = thumb_rect.shrink(10.0);
                let mut overlay_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(overlay_rect)
                        .layout(Layout::top_down(Align::Center)),
                );
                let top_pad = ((overlay_rect.height() - 56.0) * 0.5).max(4.0);
                overlay_ui.add_space(top_pad);
                overlay_ui.label(
                    RichText::new("Delete video from disk?")
                        .font(FontId::proportional(12.5))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                overlay_ui.add_space(10.0);
                overlay_ui.horizontal(|ui| {
                    let btns_w = 182.0;
                    let left_pad = ((ui.available_width() - btns_w) * 0.5).max(0.0);
                    ui.add_space(left_pad);

                    let confirm_btn = egui::Button::new(
                        RichText::new("Confirm Delete")
                            .strong()
                            .size(11.5)
                            .color(Color32::WHITE),
                    )
                    .fill(ACCENT_ROSE)
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(108.0, 28.0));

                    if ui.add(confirm_btn).clicked() {
                        action = VideoCardAction::ConfirmDelete;
                    }

                    let cancel_btn = egui::Button::new(
                        RichText::new("Cancel").size(11.5).color(TEXT_PRIMARY),
                    )
                    .fill(Color32::from_rgb(32, 39, 58))
                    .corner_radius(CornerRadius::same(7))
                    .min_size(Vec2::new(66.0, 28.0));

                    if ui.add(cancel_btn).clicked() {
                        action = VideoCardAction::CancelDelete;
                    }
                });
            } else {
                let del_bg = lerp_color(
                    Color32::from_rgba_unmultiplied(10, 12, 20, 195),
                    Color32::from_rgba_unmultiplied(244, 63, 94, 240),
                    del_hov_t,
                );
                let del_stroke = lerp_color(
                    Color32::from_rgba_unmultiplied(255, 255, 255, 38),
                    ACCENT_ROSE,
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
                ui.painter().text(
                    del_rect.center(),
                    Align2::CENTER_CENTER,
                    "×",
                    FontId::proportional(15.0),
                    lerp_color(TEXT_PRIMARY, Color32::WHITE, del_hov_t),
                );
                if let Some(r) = del_resp {
                    r.on_hover_text("Delete video wallpaper");
                }
            }

            let text_top = thumb_rect.bottom() + 8.0;
            let text_rect = Rect::from_min_max(
                pos2(card_rect.left() + pad + 2.0, text_top),
                pos2(card_rect.right() - pad - 2.0, card_rect.bottom() - pad),
            );
            let mut text_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(text_rect)
                    .layout(Layout::top_down(Align::Min)),
            );
            text_ui
                .add(
                    egui::Label::new(
                        RichText::new(&cw.name)
                            .font(FontId::proportional(13.0))
                            .strong()
                            .color(TEXT_PRIMARY),
                    )
                    .truncate()
                    .selectable(false),
                )
                .on_hover_text(&cw.name);
            text_ui.add_space(2.0);
            text_ui.add(
                egui::Label::new(
                    RichText::new(&cw.description)
                        .font(FontId::proportional(11.0))
                        .color(TEXT_MUTED),
                )
                .truncate()
                .selectable(false),
            );
        },
    );

    action
}

#[allow(clippy::too_many_arguments)]
fn paint_thumbnail_image(
    painter: &egui::Painter,
    rect: Rect,
    thumb: Option<&TextureHandle>,
    grad_a: Color32,
    grad_b: Color32,
    fallback_label: &str,
    is_active: bool,
    corner_tag: Option<(&str, Color32)>,
) {
    let rounding = CornerRadius::same(8);

    if let Some(tex) = thumb {
        painter.image(
            tex.id(),
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        painter.rect_filled(rect, rounding, grad_a);
        let right_half = Rect::from_min_max(pos2(rect.center().x, rect.top()), rect.max);
        painter.rect_filled(right_half, rounding, grad_b.gamma_multiply(0.75));
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            fallback_label,
            FontId::proportional(11.0),
            TEXT_MUTED,
        );
    }

    painter.rect_stroke(
        rect,
        rounding,
        Stroke::new(1.0, BORDER_SUBTLE),
        StrokeKind::Inside,
    );

    // Glowing ACTIVE badge in top-left corner of thumbnail
    if is_active {
        let badge_rect = Rect::from_min_size(
            pos2(rect.left() + 6.0, rect.top() + 6.0),
            Vec2::new(56.0, 19.0),
        );
        painter.rect_filled(
            badge_rect.expand(1.0),
            CornerRadius::same(6),
            Color32::from_rgba_unmultiplied(56, 189, 248, 45),
        );
        painter.rect_filled(
            badge_rect,
            CornerRadius::same(5),
            Color32::from_rgba_unmultiplied(10, 18, 32, 232),
        );
        painter.rect_stroke(
            badge_rect,
            CornerRadius::same(5),
            Stroke::new(1.1, ACCENT_CYAN),
            StrokeKind::Inside,
        );
        painter.text(
            badge_rect.center(),
            Align2::CENTER_CENTER,
            "ACTIVE",
            FontId::proportional(9.5),
            ACCENT_CYAN,
        );
    }

    // Crisp metadata tag (`VIDEO` / `SHADER`) in bottom-left corner of thumbnail
    if let Some((label, accent)) = corner_tag {
        let tag_w = (label.len() as f32 * 6.5 + 12.0).max(42.0);
        let tag_rect = Rect::from_min_size(
            pos2(rect.left() + 6.0, rect.bottom() - 22.0),
            Vec2::new(tag_w, 16.0),
        );
        painter.rect_filled(
            tag_rect,
            CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(10, 13, 22, 212),
        );
        painter.rect_stroke(
            tag_rect,
            CornerRadius::same(4),
            Stroke::new(
                0.8,
                Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 110),
            ),
            StrokeKind::Inside,
        );
        painter.text(
            tag_rect.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(9.0),
            accent,
        );
    }
}
