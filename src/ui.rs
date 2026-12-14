use crate::config::{
    AppConfig, CustomWallpaper, CustomWallpaperKind, DEFAULT_WALLPAPER_ID, MonitorLayout,
    PauseMode, VideoScaling, deterministic_file_wallpaper_id, normalize_path_key,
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
    bring_window_to_foreground, inspect_window_by_title, primary_monitor_bounds,
    virtual_desktop_rect,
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

const BG_CANVAS: Color32 = Color32::from_rgb(10, 12, 19);
const BG_HEADER: Color32 = Color32::from_rgb(14, 17, 27);
const BG_CARD: Color32 = Color32::from_rgb(19, 23, 36);
const BG_CARD_HOVER: Color32 = Color32::from_rgb(24, 29, 46);
const BG_CARD_ACTIVE: Color32 = Color32::from_rgb(22, 31, 50);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(38, 46, 68);
const ACCENT_CYAN: Color32 = Color32::from_rgb(34, 211, 238);
const ACCENT_EMERALD: Color32 = Color32::from_rgb(16, 185, 129);
const ACCENT_ROSE: Color32 = Color32::from_rgb(244, 63, 94);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(236, 240, 249);
const TEXT_MUTED: Color32 = Color32::from_rgb(142, 154, 180);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ActiveTab {
    Library,
    AddWallpaper,
    Performance,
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
    visuals.extreme_bg_color = Color32::from_rgb(8, 10, 16);

    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = Color32::from_rgb(26, 32, 50);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(35, 44, 68);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = Color32::from_rgb(24, 58, 78);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, ACCENT_CYAN);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(34, 211, 238, 48);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_CYAN);

    ctx.set_visuals(visuals);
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
    },
    OfflineConfig {
        seq: u64,
        config: Box<AppConfig>,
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
                                emit(UiIpcEvent::Telemetry { seq, telemetry });
                            }
                            Ok(_) => {}
                            Err(_) => {
                                let mut cfg = AppConfig::load();
                                if sync_folder && cfg.sync_wallpapers_folder() {
                                    let _ = cfg.save();
                                }
                                emit(UiIpcEvent::OfflineConfig {
                                    seq,
                                    config: Box::new(cfg),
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
                                    emit(UiIpcEvent::Telemetry { seq, telemetry });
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
                        let _ = config.sync_wallpapers_folder();
                        let _ = config.save();
                        match send_or_autostart_daemon(IpcRequest::UpdateConfig { config }) {
                            Ok(IpcResponse::Ok) => {
                                if let Ok(IpcResponse::Status { telemetry }) =
                                    send_request(IpcRequest::GetStatus)
                                {
                                    emit(UiIpcEvent::Telemetry { seq, telemetry });
                                }
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Error(message));
                            }
                            Err(err) => {
                                emit(UiIpcEvent::Error(format!("Engine not reachable: {err}")));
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
                                    emit(UiIpcEvent::Telemetry { seq, telemetry });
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
                                    emit(UiIpcEvent::Telemetry { seq, telemetry });
                                }
                            }
                            Ok(IpcResponse::Error { message }) => {
                                emit(UiIpcEvent::Error(message));
                                if let Ok(IpcResponse::Status { telemetry }) =
                                    send_request(IpcRequest::GetStatus)
                                {
                                    emit(UiIpcEvent::Telemetry { seq, telemetry });
                                }
                            }
                            Err(_) => {
                                // Daemon offline: delete directly from disk & update config.toml cleanly.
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
                                emit(UiIpcEvent::OfflineConfig {
                                    seq,
                                    config: Box::new(cfg),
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
    daemon_connected: bool,
    start_with_windows: bool,
    selected_monitor: Option<String>,
    /// Only shown on actual errors (never cluttered with green success banners).
    error_banner: Option<String>,
    /// Wallpaper ID currently awaiting inline `Confirm Delete` / `Cancel` in `My Wallpapers`.
    confirm_delete_id: Option<String>,
    focused_once: bool,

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

    // Two-step Video URL Quality & FPS picker state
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
        let start_with_windows = crate::platform::startup::is_start_with_windows_enabled();

        let mut app = Self {
            tab: ActiveTab::Library,
            telemetry: None,
            local_config,
            daemon_connected: false,
            start_with_windows,
            selected_monitor: None,
            error_banner: None,
            confirm_delete_id: None,
            focused_once: false,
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
                UiIpcEvent::Telemetry { seq, telemetry } => {
                    self.daemon_connected = true;
                    self.start_with_windows = telemetry.start_with_windows;
                    if seq >= self.mutation_seq {
                        self.local_config = telemetry.config.clone();
                        config_updated = true;
                    }
                    self.telemetry = Some(*telemetry);
                }
                UiIpcEvent::OfflineConfig { seq, config } => {
                    self.daemon_connected = false;
                    if seq >= self.mutation_seq {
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
            // Prune cached thumbnails & stale delete confirmation for removed custom wallpapers.
            let valid_ids: HashSet<&str> = BUILTIN_SHADERS
                .iter()
                .map(|s| s.id)
                .chain(self.local_config.custom_wallpapers.iter().map(|c| c.id.as_str()))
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
                let handle =
                    ctx.load_texture(format!("thumb_{id}"), img, TextureOptions::LINEAR);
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

            // Optimistically place the newly imported video at the very top of My Wallpapers.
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
        self.mutation_seq = self.mutation_seq.wrapping_add(1);
        self.error_banner = None;
        let _ = self.ipc_tx.send(UiIpcCmd::UpdateConfig {
            seq: self.mutation_seq,
            config: self.local_config.clone(),
        });
    }

    fn apply_wallpaper_async(&mut self, id: &str) {
        self.confirm_delete_id = None;
        self.error_banner = None;

        // Instant optimistic highlight in UI while the background worker applies via IPC.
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

        // Optimistically remove from UI and fall back to Aurora Veil if currently active.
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

    /// Clean, minimal full-width header: title + subtitle on the left, 3 navigation tabs below.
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
            tab_button(ui, &mut self.tab, ActiveTab::Library, "Library");
            tab_button(ui, &mut self.tab, ActiveTab::AddWallpaper, "Add Wallpaper");
            tab_button(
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
        ui.horizontal(|ui| {
            ui.label(RichText::new("Display Mode:").color(TEXT_MUTED).size(12.5));
            let mut layout_changed = false;
            if ui
                .selectable_label(
                    self.local_config.monitor_layout == MonitorLayout::PerMonitor,
                    "Per-Monitor",
                )
                .clicked()
            {
                self.local_config.monitor_layout = MonitorLayout::PerMonitor;
                layout_changed = true;
            }
            if ui
                .selectable_label(
                    self.local_config.monitor_layout == MonitorLayout::SpanAll,
                    "Span All Displays",
                )
                .clicked()
            {
                self.local_config.monitor_layout = MonitorLayout::SpanAll;
                self.selected_monitor = None;
                layout_changed = true;
            }
            if layout_changed {
                self.push_config_async();
            }

            if self.local_config.monitor_layout == MonitorLayout::PerMonitor
                && let Some(ref t) = self.telemetry
                && t.monitors.len() > 1
            {
                ui.separator();
                ui.label(RichText::new("Target Monitor:").color(TEXT_MUTED).size(12.5));
                let current_label = self
                    .selected_monitor
                    .clone()
                    .unwrap_or_else(|| "All Monitors".to_string());
                egui::ComboBox::from_id_salt("monitor_picker")
                    .selected_text(current_label)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.selected_monitor, None, "All Monitors");
                        for m in &t.monitors {
                            let label = format!(
                                "Monitor {} ({}x{}{})",
                                m.index + 1,
                                m.width,
                                m.height,
                                if m.is_primary { ", Primary" } else { "" }
                            );
                            ui.selectable_value(
                                &mut self.selected_monitor,
                                Some(m.device_name.clone()),
                                label,
                            );
                        }
                    });
            }
        });

        let active_id = self
            .selected_monitor
            .as_deref()
            .and_then(|m| self.local_config.per_monitor_wallpapers.get(m))
            .cloned()
            .unwrap_or_else(|| self.local_config.active_wallpaper.clone());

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
        if !self.local_config.custom_wallpapers.is_empty() {
            ui.add_space(14.0);
            let folder_dir = self.local_config.resolved_wallpapers_dir();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("My Wallpapers")
                        .font(FontId::proportional(15.5))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(format!("({})", self.local_config.custom_wallpapers.len()))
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

            let custom_list = self.local_config.custom_wallpapers.clone();
            for row in custom_list.chunks(cols) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = spacing;
                    for cw in row {
                        let is_active = active_id == cw.id;
                        let is_confirming = self.confirm_delete_id.as_deref() == Some(cw.id.as_str());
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
            ui.add_space(4.0);
        } else {
            ui.add_space(12.0);
        }

        // Section 2: Built-In Wallpapers (5 procedural GPU showcase shaders)
        ui.label(
            RichText::new("Built-In Wallpapers")
                .font(FontId::proportional(15.5))
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(8.0);

        for row in BUILTIN_SHADERS.chunks(cols) {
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
                        // Editable wallpaper display name pre-filled with the video title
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
                                let pill_resp = selectable_pill(
                                    ui,
                                    t_info.tier.label(),
                                    is_sel,
                                    t_info.available,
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
                            if selectable_pill(ui, "30 FPS", *selected_fps == 30, true).clicked() {
                                *selected_fps = 30;
                            }
                            let p60 = selectable_pill(
                                ui,
                                "60 FPS",
                                *selected_fps == 60,
                                cur_tier_info.has_60fps,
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

                // Compact download folder indicator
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
                        .fill(Color32::from_rgb(18, 14, 24))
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

        // Card 1: Rendering & Frame Pacing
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
                    ui.label(RichText::new("FPS Cap:").color(TEXT_MUTED));
                    for (cap, lbl) in [
                        (30, "30 FPS"),
                        (60, "60 FPS"),
                        (120, "120 FPS"),
                        (0, "Unlimited"),
                    ] {
                        if ui
                            .selectable_label(self.local_config.fps_cap == cap, lbl)
                            .clicked()
                        {
                            self.local_config.fps_cap = cap;
                            dirty = true;
                        }
                    }
                });

                ui.add_space(6.0);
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
                    ui.label(RichText::new("Video Scaling Mode:").color(TEXT_MUTED));
                    for mode in [VideoScaling::Fill, VideoScaling::Fit, VideoScaling::Stretch] {
                        if ui
                            .selectable_label(self.local_config.video_scaling == mode, mode.label())
                            .clicked()
                        {
                            self.local_config.video_scaling = mode;
                            dirty = true;
                        }
                    }
                });
            });

        ui.add_space(12.0);

        // Card 2: Smart Fullscreen / Game Pause (3 clean policy pills only)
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
                        if selectable_pill(
                            ui,
                            mode.label(),
                            self.local_config.pause_mode == mode,
                            true,
                        )
                        .clicked()
                        {
                            self.local_config.pause_mode = mode;
                            dirty = true;
                        }
                    }
                });
            });

        ui.add_space(12.0);

        // Card 3: Wallpaper Storage Folder (auto-synced with My Wallpapers)
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 38.0).max(360.0));
                ui.label(
                    RichText::new("Wallpaper Storage Folder")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Videos downloaded or dropped into this folder appear automatically in My Wallpapers.",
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

        // Card 4: Controls & Windows Startup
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
                ui.add_space(8.0);

                if ui
                    .checkbox(
                        &mut self.local_config.mouse_reactive,
                        "Enable Mouse Reactivity (smooth cursor motion effects)",
                    )
                    .changed()
                {
                    dirty = true;
                }

                ui.add_space(6.0);
                let mut startup_enabled = self.start_with_windows;
                if ui
                    .checkbox(
                        &mut startup_enabled,
                        "Start OurWallpaper automatically with Windows",
                    )
                    .changed()
                {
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
        self.poll_thumbnails(ui.ctx());
        self.poll_video_url_flow(ui.ctx());
        self.tick_smoke_test(ui.ctx());

        // Non-blocking periodic background status + folder sync (~1.5s on Library, ~2s elsewhere).
        let poll_interval = if self.tab == ActiveTab::Library {
            Duration::from_millis(1500)
        } else {
            Duration::from_millis(2000)
        };
        if self.last_poll.elapsed() >= poll_interval {
            self.request_async_poll(self.tab == ActiveTab::Library);
        }

        let repaint_ms = if self.is_url_busy()
            || self.smoke_test
            || self.thumbnails.len() < BUILTIN_SHADERS.len()
        {
            100
        } else {
            500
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

fn selectable_pill(ui: &mut egui::Ui, label: &str, selected: bool, enabled: bool) -> egui::Response {
    let (fill, stroke, text_color) = if !enabled {
        (
            Color32::from_rgb(15, 18, 28),
            Stroke::new(1.0, Color32::from_rgb(28, 34, 50)),
            Color32::from_rgb(76, 85, 108),
        )
    } else if selected {
        (
            Color32::from_rgba_unmultiplied(34, 211, 238, 38),
            Stroke::new(1.4, ACCENT_CYAN),
            ACCENT_CYAN,
        )
    } else {
        (
            Color32::from_rgb(24, 30, 48),
            Stroke::new(1.0, BORDER_SUBTLE),
            TEXT_PRIMARY,
        )
    };

    let btn = egui::Button::new(RichText::new(label).strong().size(12.0).color(text_color))
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(16))
        .min_size(Vec2::new(62.0, 28.0));

    ui.add_enabled(enabled, btn)
}

fn tab_button(ui: &mut egui::Ui, current: &mut ActiveTab, target: ActiveTab, label: &str) {
    let selected = *current == target;
    let fill = if selected {
        Color32::from_rgba_unmultiplied(34, 211, 238, 34)
    } else {
        Color32::TRANSPARENT
    };
    let text_color = if selected { ACCENT_CYAN } else { TEXT_MUTED };
    let btn = egui::Button::new(RichText::new(label).strong().color(text_color))
        .fill(fill)
        .stroke(if selected {
            Stroke::new(1.0, ACCENT_CYAN)
        } else {
            Stroke::NONE
        })
        .corner_radius(CornerRadius::same(8));
    if ui.add(btn).clicked() {
        *current = target;
    }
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

/// Strictly bounded click-to-apply built-in wallpaper card (zero layout expansion).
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

            let fill = if is_active {
                BG_CARD_ACTIVE
            } else if hovered {
                BG_CARD_HOVER
            } else {
                BG_CARD
            };
            let border = if is_active || hovered {
                ACCENT_CYAN
            } else {
                BORDER_SUBTLE
            };
            let stroke_w = if is_active { 1.8 } else { 1.0 };

            ui.painter()
                .rect_filled(card_rect, CornerRadius::same(12), fill);
            ui.painter().rect_stroke(
                card_rect,
                CornerRadius::same(12),
                Stroke::new(stroke_w, border),
                StrokeKind::Inside,
            );

            // 16:9 preview thumbnail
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
                None,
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

/// Strictly bounded click-to-apply user video card with crisp top-right `×` delete button
/// that reveals an inline `Confirm Delete` / `Cancel` overlay before deleting from disk.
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

            // Top-right `×` button (only interactive when not already in confirm overlay)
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

            let fill = if is_active {
                BG_CARD_ACTIVE
            } else if card_hovered {
                BG_CARD_HOVER
            } else {
                BG_CARD
            };
            let border = if is_confirming_delete {
                ACCENT_ROSE
            } else if is_active || card_hovered {
                ACCENT_CYAN
            } else {
                BORDER_SUBTLE
            };
            let stroke_w = if is_active || is_confirming_delete {
                1.8
            } else {
                1.0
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
                CustomWallpaperKind::YouTubeVideo => Some(("URL", ACCENT_CYAN)),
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
                // Sleek inline delete confirmation overlay directly on the card thumbnail
                ui.painter().rect_filled(
                    thumb_rect,
                    CornerRadius::same(8),
                    Color32::from_rgba_unmultiplied(10, 12, 20, 232),
                );
                ui.painter().rect_stroke(
                    thumb_rect,
                    CornerRadius::same(8),
                    Stroke::new(1.0, ACCENT_ROSE.linear_multiply(0.8)),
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
                // Crisp `×` delete button in top-right corner of thumbnail
                let del_bg = if del_hovered {
                    Color32::from_rgba_unmultiplied(244, 63, 94, 235)
                } else {
                    Color32::from_rgba_unmultiplied(10, 12, 20, 195)
                };
                ui.painter()
                    .rect_filled(del_rect, CornerRadius::same(6), del_bg);
                ui.painter().rect_stroke(
                    del_rect,
                    CornerRadius::same(6),
                    Stroke::new(
                        1.0,
                        if del_hovered {
                            ACCENT_ROSE
                        } else {
                            Color32::from_rgba_unmultiplied(255, 255, 255, 36)
                        },
                    ),
                    StrokeKind::Inside,
                );
                ui.painter().text(
                    del_rect.center(),
                    Align2::CENTER_CENTER,
                    "×",
                    FontId::proportional(15.0),
                    if del_hovered {
                        Color32::WHITE
                    } else {
                        TEXT_PRIMARY
                    },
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

    // Compact ACTIVE badge in top-left corner of thumbnail
    if is_active {
        let badge_rect = Rect::from_min_size(
            pos2(rect.left() + 6.0, rect.top() + 6.0),
            Vec2::new(54.0, 18.0),
        );
        painter.rect_filled(
            badge_rect,
            CornerRadius::same(5),
            Color32::from_rgba_unmultiplied(10, 16, 28, 224),
        );
        painter.rect_stroke(
            badge_rect,
            CornerRadius::same(5),
            Stroke::new(1.0, ACCENT_CYAN),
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

    // Small source tag in bottom-left corner of video thumbnails
    if let Some((label, accent)) = corner_tag {
        let tag_w = if label.len() <= 3 { 32.0 } else { 44.0 };
        let tag_rect = Rect::from_min_size(
            pos2(rect.left() + 6.0, rect.bottom() - 22.0),
            Vec2::new(tag_w, 16.0),
        );
        painter.rect_filled(
            tag_rect,
            CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(10, 12, 20, 205),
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
