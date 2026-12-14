use crate::config::{AppConfig, CustomWallpaper, CustomWallpaperKind, DEFAULT_WALLPAPER_ID};
use crate::engine::renderer::Renderer;
use crate::engine::shaders::{builtin_ids, find_builtin};
use crate::engine::video::{VideoDecoder, verify_video_decodes};
use crate::ipc::{
    DaemonTelemetry, EngineRunState, IpcRequest, IpcResponse, IpcServer, current_build_id,
};
use crate::monitor::activity::ActivityMonitor;
use crate::platform::startup::{is_start_with_windows_enabled, set_start_with_windows};
use crate::platform::win32_desktop::{
    DesktopHost, bring_window_to_foreground, cleanup_desktop_and_restore_wallpaper,
    current_process_ram_mb, discover_desktop_host, pump_win32_messages, request_shutdown,
    shutdown_requested, trim_working_set,
};
use crate::tray::{SystemTray, TrayAction};
use crate::ui::CONTROL_PANEL_TITLE;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct VideoSlot {
    decoder: VideoDecoder,
    last_seq: u64,
    scratch: Vec<u8>,
}

/// Launch the on-demand `--ui` Control Panel process without opening a console window,
/// or bring an already-open Control Panel window to the foreground.
pub fn spawn_ui_process(existing: &mut Option<Child>) -> Result<()> {
    if bring_window_to_foreground(CONTROL_PANEL_TITLE) {
        log::info!("Brought existing OurWallpaper Control Panel window to foreground");
        return Ok(());
    }

    if let Some(child) = existing.as_mut() {
        match child.try_wait() {
            Ok(None) => return Ok(()),
            _ => *existing = None,
        }
    }

    let exe = std::env::current_exe().context("Failed to locate ourwallpaper.exe")?;
    let child = Command::new(&exe)
        .arg("--ui")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .with_context(|| format!("Failed to spawn Control Panel UI ({})", exe.display()))?;

    log::info!(
        "Spawned OurWallpaper Control Panel UI (PID={})",
        child.id()
    );
    *existing = Some(child);
    Ok(())
}

/// Validate startup wallpaper selections so a missing or corrupt video file NEVER leaves
/// a red error banner or stalls desktop rendering on startup — silently falls back to `aurora_veil`.
fn sanitize_startup_wallpapers(config: &mut AppConfig) {
    let mut changed = false;

    let is_valid = |id: &str, cfg: &AppConfig| -> bool {
        if find_builtin(id).is_some() {
            return true;
        }
        let Some(cw) = cfg.custom_wallpapers.iter().find(|w| w.id == id) else {
            return false;
        };
        if !std::path::Path::new(&cw.path).is_file() {
            log::warn!(
                "Startup wallpaper '{}' missing on disk ('{}'); falling back to {}",
                cw.name,
                cw.path,
                DEFAULT_WALLPAPER_ID
            );
            return false;
        }
        if let Err(err) = verify_video_decodes(&cw.path) {
            log::warn!(
                "Startup wallpaper '{}' ('{}') failed decode check ({err}); falling back to {}",
                cw.name,
                cw.path,
                DEFAULT_WALLPAPER_ID
            );
            return false;
        }
        true
    };

    if !is_valid(&config.active_wallpaper, config) {
        config.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
        changed = true;
    }

    let bad_monitors: Vec<String> = config
        .per_monitor_wallpapers
        .iter()
        .filter(|(_, wp_id)| !is_valid(wp_id, config))
        .map(|(mon, _)| mon.clone())
        .collect();
    for mon in bad_monitors {
        config.per_monitor_wallpapers.remove(&mon);
        changed = true;
    }

    if changed {
        let _ = config.save();
    }
}

fn ensure_desktop_attached(
    host: &mut DesktopHost,
    renderer: &mut Renderer,
    config: &AppConfig,
    video_slots: &mut HashMap<usize, VideoSlot>,
) {
    if renderer.ensure_surfaces_visible(host) {
        return;
    }
    log::warn!("Desktop wallpaper host changed or lost (Explorer restart / Win+D); re-attaching...");
    if let Ok(new_host) = discover_desktop_host() {
        *host = new_host;
        video_slots.clear();
        if let Ok(new_renderer) = Renderer::new(host, config) {
            *renderer = new_renderer;
            sync_video_decoders(renderer, video_slots);
        }
    }
}

pub fn run_daemon() -> Result<()> {
    let mut config = AppConfig::load();
    sanitize_startup_wallpapers(&mut config);

    let mut host = discover_desktop_host().context("Desktop attachment discovery failed")?;
    let mut renderer =
        Renderer::new(&host, &config).context("wgpu renderer initialization failed")?;
    trim_working_set();
    let ipc = IpcServer::start().context("IPC server initialization failed")?;
    let build_id = current_build_id();

    let tray = match SystemTray::new(is_start_with_windows_enabled()) {
        Ok(t) => Some(t),
        Err(err) => {
            log::warn!("System tray unavailable ({err}); continuing without tray icon");
            None
        }
    };

    let mut activity = ActivityMonitor::new();
    let mut video_slots: HashMap<usize, VideoSlot> = HashMap::new();
    sync_video_decoders(&renderer, &mut video_slots);

    let mut ui_child: Option<Child> = None;
    let mut manual_paused = false;
    let mut effective_paused = false;
    let mut pause_reason = String::new();
    let mut last_error: Option<String> = None;
    let mut last_zorder_check = Instant::now();

    let mut smoothed_fps = 0.0f32;
    let mut fps_frames = 0u32;
    let mut fps_window_start = Instant::now();

    log::info!(
        "OurWallpaper daemon active [mode: {} | monitors: {} | wallpaper: {} | RAM: {:.1} MB]",
        renderer.attach_mode.label(),
        renderer.monitors.len(),
        config.active_wallpaper,
        current_process_ram_mb()
    );

    while !shutdown_requested() {
        let frame_start = Instant::now();

        // 1. Pump Win32 window & tray messages.
        pump_win32_messages();

        // 2. Periodic lightweight Z-order & Explorer liveness check (every 3s while active).
        if !effective_paused && last_zorder_check.elapsed() >= Duration::from_secs(3) {
            last_zorder_check = Instant::now();
            ensure_desktop_attached(&mut host, &mut renderer, &config, &mut video_slots);
        }

        // 3. Handle System Tray actions.
        if let Some(ref tray_icon) = tray {
            for action in tray_icon.poll_actions() {
                match action {
                    TrayAction::OpenUi => {
                        if let Err(err) = spawn_ui_process(&mut ui_child) {
                            log::error!("{err:#}");
                            last_error = Some(err.to_string());
                        }
                    }
                    TrayAction::TogglePause => {
                        manual_paused = !manual_paused;
                        tray_icon.set_paused_label(manual_paused);
                    }
                    TrayAction::NextWallpaper => {
                        let ids = config.all_wallpaper_ids(&builtin_ids());
                        if !ids.is_empty() {
                            let cur = ids
                                .iter()
                                .position(|x| x == &config.active_wallpaper)
                                .unwrap_or(0);
                            let next = ids[(cur + 1) % ids.len()].clone();
                            manual_paused = false;
                            if let Some(ref t) = tray {
                                t.set_paused_label(false);
                            }
                            config.active_wallpaper = next.clone();
                            config.per_monitor_wallpapers.clear();
                            ensure_desktop_attached(
                                &mut host,
                                &mut renderer,
                                &config,
                                &mut video_slots,
                            );
                            if let Err(err) = renderer.apply_wallpaper(None, &next, &config) {
                                last_error = Some(err.to_string());
                            } else {
                                last_error = None;
                                sync_video_decoders(&renderer, &mut video_slots);
                                effective_paused = false;
                                activity.invalidate();
                                let _ = config.save();
                            }
                        }
                    }
                    TrayAction::ToggleStartWithWindows(enabled) => {
                        if let Err(err) = set_start_with_windows(enabled) {
                            last_error = Some(err.to_string());
                            tray_icon.set_startup_checked(is_start_with_windows_enabled());
                        }
                    }
                    TrayAction::Exit => {
                        request_shutdown();
                    }
                }
            }
        }

        // 4. Process inbound IPC commands from the Control Panel UI.
        while let Ok(cmd) = ipc.rx.try_recv() {
            let reply = match cmd.request {
                IpcRequest::Ping => IpcResponse::Ok,
                IpcRequest::OpenUi => match spawn_ui_process(&mut ui_child) {
                    Ok(()) => IpcResponse::Ok,
                    Err(err) => {
                        let msg = format!("{err:#}");
                        log::error!("{msg}");
                        IpcResponse::Error { message: msg }
                    }
                },
                IpcRequest::GetStatus => {
                    let telemetry = DaemonTelemetry {
                        ram_mb: current_process_ram_mb(),
                        fps: if effective_paused { 0.0 } else { smoothed_fps },
                        state: if effective_paused {
                            EngineRunState::Paused
                        } else {
                            EngineRunState::Rendering
                        },
                        pause_reason: pause_reason.clone(),
                        active_wallpaper: config.active_wallpaper.clone(),
                        vram_mode: renderer.vram_mode_label().to_string(),
                        attach_mode: renderer.attach_mode,
                        monitors: renderer.monitors.clone(),
                        video_frames_rendered: renderer.video_frames_rendered,
                        shader_frames_rendered: renderer.shader_frames_rendered,
                        build_id: build_id.clone(),
                        last_error: last_error.clone(),
                        start_with_windows: is_start_with_windows_enabled(),
                        config: config.clone(),
                    };
                    IpcResponse::Status {
                        telemetry: Box::new(telemetry),
                    }
                }
                IpcRequest::SetWallpaper {
                    monitor,
                    wallpaper_id,
                } => {
                    manual_paused = false;
                    if let Some(ref t) = tray {
                        t.set_paused_label(false);
                    }
                    if let Some(ref mon) = monitor {
                        config
                            .per_monitor_wallpapers
                            .insert(mon.clone(), wallpaper_id.clone());
                    } else {
                        config.active_wallpaper = wallpaper_id.clone();
                        config.per_monitor_wallpapers.clear();
                    }
                    ensure_desktop_attached(&mut host, &mut renderer, &config, &mut video_slots);
                    let _ = renderer.resume_from_pause();
                    match renderer.apply_wallpaper(monitor.as_deref(), &wallpaper_id, &config) {
                        Ok(()) => {
                            last_error = None;
                            effective_paused = false;
                            sync_video_decoders(&renderer, &mut video_slots);
                            for slot in video_slots.values() {
                                slot.decoder.set_paused(false);
                            }
                            activity.invalidate();
                            let _ = config.save();
                            log::info!(
                                "Applied wallpaper '{}' (target={:?})",
                                wallpaper_id,
                                monitor
                            );
                            IpcResponse::Ok
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            last_error = Some(msg.clone());
                            IpcResponse::Error { message: msg }
                        }
                    }
                }
                IpcRequest::NextWallpaper => {
                    let ids = config.all_wallpaper_ids(&builtin_ids());
                    if let Some(next) = if ids.is_empty() {
                        None
                    } else {
                        let cur = ids
                            .iter()
                            .position(|x| x == &config.active_wallpaper)
                            .unwrap_or(0);
                        Some(ids[(cur + 1) % ids.len()].clone())
                    } {
                        manual_paused = false;
                        config.active_wallpaper = next.clone();
                        config.per_monitor_wallpapers.clear();
                        ensure_desktop_attached(
                            &mut host,
                            &mut renderer,
                            &config,
                            &mut video_slots,
                        );
                        let _ = renderer.resume_from_pause();
                        match renderer.apply_wallpaper(None, &next, &config) {
                            Ok(()) => {
                                last_error = None;
                                effective_paused = false;
                                sync_video_decoders(&renderer, &mut video_slots);
                                activity.invalidate();
                                let _ = config.save();
                                IpcResponse::Ok
                            }
                            Err(err) => {
                                let msg = err.to_string();
                                last_error = Some(msg.clone());
                                IpcResponse::Error { message: msg }
                            }
                        }
                    } else {
                        IpcResponse::Ok
                    }
                }
                IpcRequest::TogglePause => {
                    manual_paused = !manual_paused;
                    if let Some(ref t) = tray {
                        t.set_paused_label(manual_paused);
                    }
                    IpcResponse::Ok
                }
                IpcRequest::SetPaused { paused } => {
                    manual_paused = paused;
                    if let Some(ref t) = tray {
                        t.set_paused_label(manual_paused);
                    }
                    IpcResponse::Ok
                }
                IpcRequest::SetStartWithWindows { enabled } => {
                    match set_start_with_windows(enabled) {
                        Ok(()) => {
                            if let Some(ref t) = tray {
                                t.set_startup_checked(enabled);
                            }
                            IpcResponse::Ok
                        }
                        Err(err) => IpcResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                IpcRequest::UpdateConfig { config: new_cfg } => {
                    let layout_changed = new_cfg.monitor_layout != config.monitor_layout;
                    config = new_cfg;
                    activity.invalidate();
                    if let Err(err) = config.save() {
                        log::warn!("Failed to save config.toml: {err}");
                    }
                    if layout_changed {
                        video_slots.clear();
                        if let Ok(new_host) = discover_desktop_host() {
                            host = new_host;
                        }
                        match Renderer::new(&host, &config) {
                            Ok(new_renderer) => {
                                renderer = new_renderer;
                                effective_paused = false;
                                sync_video_decoders(&renderer, &mut video_slots);
                                last_error = None;
                                IpcResponse::Ok
                            }
                            Err(err) => {
                                let msg = format!("Failed to rebuild monitor layout: {err}");
                                last_error = Some(msg.clone());
                                IpcResponse::Error { message: msg }
                            }
                        }
                    } else {
                        IpcResponse::Ok
                    }
                }
                IpcRequest::ImportVideo {
                    name,
                    path,
                    from_youtube,
                    apply,
                } => {
                    if !std::path::Path::new(&path).exists() {
                        IpcResponse::Error {
                            message: format!("Video file not found: {path}"),
                        }
                    } else {
                        let clean_name = if name.trim().is_empty() {
                            std::path::Path::new(&path)
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Video Wallpaper")
                                .to_string()
                        } else {
                            name.trim().to_string()
                        };

                        let id = if let Some(existing) = config
                            .custom_wallpapers
                            .iter_mut()
                            .find(|w| w.path.eq_ignore_ascii_case(&path))
                        {
                            existing.name = clean_name.clone();
                            existing.id.clone()
                        } else {
                            let new_id = unique_custom_id(if from_youtube { "yt" } else { "video" });
                            config.custom_wallpapers.push(CustomWallpaper {
                                id: new_id.clone(),
                                name: clean_name.clone(),
                                kind: if from_youtube {
                                    CustomWallpaperKind::YouTubeVideo
                                } else {
                                    CustomWallpaperKind::Video
                                },
                                path: path.clone(),
                                description: if from_youtube {
                                    "Downloaded from YouTube".to_string()
                                } else {
                                    "Local hardware-accelerated video".to_string()
                                },
                            });
                            new_id
                        };

                        if apply {
                            manual_paused = false;
                            if let Some(ref t) = tray {
                                t.set_paused_label(false);
                            }
                            config.active_wallpaper = id.clone();
                            config.per_monitor_wallpapers.clear();
                            ensure_desktop_attached(
                                &mut host,
                                &mut renderer,
                                &config,
                                &mut video_slots,
                            );
                            let _ = renderer.resume_from_pause();
                            if let Err(err) = renderer.apply_wallpaper(None, &id, &config) {
                                last_error = Some(err.to_string());
                            } else {
                                last_error = None;
                                effective_paused = false;
                                sync_video_decoders(&renderer, &mut video_slots);
                                for slot in video_slots.values() {
                                    slot.decoder.set_paused(false);
                                }
                                activity.invalidate();
                            }
                        }
                        let _ = config.save();
                        IpcResponse::Imported {
                            id,
                            message: format!("Applied video wallpaper '{clean_name}'."),
                        }
                    }
                }
                IpcRequest::RemoveCustomWallpaper { id } => {
                    config.custom_wallpapers.retain(|w| w.id != id);
                    config.per_monitor_wallpapers.retain(|_, v| v != &id);
                    if config.active_wallpaper == id {
                        config.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
                        let _ = renderer.apply_wallpaper(None, &config.active_wallpaper, &config);
                        sync_video_decoders(&renderer, &mut video_slots);
                    }
                    let _ = config.save();
                    IpcResponse::Ok
                }
                IpcRequest::Shutdown => {
                    request_shutdown();
                    IpcResponse::Ok
                }
            };
            let _ = cmd.reply_tx.send(reply);
        }

        if shutdown_requested() {
            break;
        }

        // 5. Per-monitor Smart Pause evaluation.
        let decision = activity
            .poll(config.pause_mode, renderer.monitors.len())
            .clone();
        let should_pause_all = manual_paused || decision.pause_all;
        let next_reason = if manual_paused {
            "Manually paused".to_string()
        } else if decision.pause_all {
            decision.reason.clone()
        } else {
            String::new()
        };

        if should_pause_all != effective_paused {
            effective_paused = should_pause_all;
            pause_reason = next_reason;

            if effective_paused {
                log::info!("Pausing OurWallpaper ({pause_reason})");
                for slot in video_slots.values() {
                    slot.decoder.set_paused(true);
                }
                renderer.release_vram_for_pause();
                smoothed_fps = 0.0;
                fps_frames = 0;
                fps_window_start = Instant::now();
            } else {
                log::info!("Resuming OurWallpaper");
                ensure_desktop_attached(&mut host, &mut renderer, &config, &mut video_slots);
                if let Err(err) = renderer.resume_from_pause() {
                    log::error!("Failed to resume renderer: {err}");
                    last_error = Some(err.to_string());
                }
                for slot in video_slots.values() {
                    slot.decoder.set_paused(false);
                }
                fps_frames = 0;
                fps_window_start = Instant::now();
            }
        } else {
            pause_reason = next_reason;
        }

        // 6. True 0% GPU idle sleep when globally paused.
        if effective_paused {
            std::thread::sleep(Duration::from_millis(45));
            continue;
        }

        // 7. Upload freshly decoded video frames into wgpu textures; fall back silently to aurora_veil
        // if a video decoder hits a fatal error before producing any frames.
        let mut fallback_indices = Vec::new();
        for (&surf_idx, slot) in &mut video_slots {
            if let Some((w, h)) = slot.decoder.take_if_newer(&mut slot.last_seq, &mut slot.scratch)
            {
                renderer.upload_video_frame(surf_idx, w, h, &slot.scratch, config.video_scaling);
            } else if slot.last_seq == 0
                && let Some(err) = slot.decoder.last_error()
            {
                log::warn!(
                    "Video surface {surf_idx} failed initial decode ({err}); falling back to {DEFAULT_WALLPAPER_ID}"
                );
                fallback_indices.push(surf_idx);
            }
        }
        if !fallback_indices.is_empty() {
            for idx in fallback_indices {
                video_slots.remove(&idx);
                if let Some(mon_name) = renderer.surfaces.get(idx).map(|s| s.monitor_name.clone()) {
                    config.per_monitor_wallpapers.remove(&mon_name);
                    if config.active_wallpaper != DEFAULT_WALLPAPER_ID {
                        config.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
                    }
                    let _ = renderer.apply_wallpaper(Some(&mon_name), DEFAULT_WALLPAPER_ID, &config);
                }
            }
            let _ = config.save();
        }

        // 8. Render one GPU frame across all visible (non-covered) desktop surfaces.
        let paused_mons: &HashSet<String> = &decision.paused_monitors;
        if let Err(err) = renderer.render_frame(&config, paused_mons) {
            log::warn!("Render frame warning: {err}");
        }

        // 9. Rolling FPS calculation and smooth FPS-cap pacing.
        fps_frames += 1;
        let win_elapsed = fps_window_start.elapsed();
        if win_elapsed >= Duration::from_millis(500) {
            let inst_fps = fps_frames as f32 / win_elapsed.as_secs_f32();
            smoothed_fps = if smoothed_fps <= 0.1 {
                inst_fps
            } else {
                smoothed_fps * 0.4 + inst_fps * 0.6
            };
            fps_frames = 0;
            fps_window_start = Instant::now();
        }

        if config.fps_cap > 0 {
            let target = Duration::from_secs_f64(1.0 / config.fps_cap as f64);
            let spent = frame_start.elapsed();
            if target > spent {
                std::thread::sleep(target - spent);
            }
        }
    }

    log::info!("Shutting down OurWallpaper daemon and restoring native Windows desktop...");
    video_slots.clear();
    drop(renderer);
    drop(tray);
    cleanup_desktop_and_restore_wallpaper();
    Ok(())
}

fn sync_video_decoders(renderer: &Renderer, video_slots: &mut HashMap<usize, VideoSlot>) {
    let mut desired: HashMap<usize, String> = HashMap::new();
    for idx in 0..renderer.surfaces.len() {
        if let Some(path) = renderer.surface_video_path(idx) {
            desired.insert(idx, path.to_string());
        }
    }

    video_slots.retain(|idx, slot| {
        desired
            .get(idx)
            .is_some_and(|p| p.as_str() == slot.decoder.path.as_str())
    });

    for (idx, path) in desired {
        video_slots.entry(idx).or_insert_with(|| VideoSlot {
            decoder: VideoDecoder::start(path),
            last_seq: 0,
            scratch: Vec::new(),
        });
    }
}

fn unique_custom_id(prefix: &str) -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{prefix}_{ms:x}")
}
