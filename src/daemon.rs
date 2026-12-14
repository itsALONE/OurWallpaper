use crate::audio::loopback::{AudioSnapshot, WasapiLoopbackCapture};
use crate::config::{AppConfig, CustomWallpaper, CustomWallpaperKind, custom_wallpapers_dir};
use crate::engine::renderer::Renderer;
use crate::engine::shaders::builtin_ids;
use crate::engine::transpiler::{transpile_shadertoy_glsl, validate_wgsl};
use crate::engine::video::VideoDecoder;
use crate::ipc::{DaemonTelemetry, EngineRunState, IpcRequest, IpcResponse, IpcServer};
use crate::monitor::activity::ActivityMonitor;
use crate::platform::startup::{is_start_with_windows_enabled, set_start_with_windows};
use crate::platform::win32_desktop::{
    cleanup_desktop_and_restore_wallpaper, current_process_ram_mb, discover_desktop_host,
    pump_win32_messages, request_shutdown, shutdown_requested,
};
use crate::tray::{SystemTray, TrayAction};
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

struct VideoSlot {
    decoder: VideoDecoder,
    last_seq: u64,
    scratch: Vec<u8>,
}

/// Launch the on-demand `--ui` Control Panel process without opening a console window.
pub fn spawn_ui_process(existing: &mut Option<Child>) {
    if let Some(child) = existing.as_mut() {
        match child.try_wait() {
            Ok(None) => {
                // Control Panel UI is already open.
                return;
            }
            _ => {
                *existing = None;
            }
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        match Command::new(exe)
            .arg("--ui")
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
        {
            Ok(child) => {
                *existing = Some(child);
            }
            Err(err) => {
                log::error!("Failed to spawn LumenWall Control Panel UI: {err}");
            }
        }
    }
}

pub fn run_daemon() -> Result<()> {
    let mut config = AppConfig::load();
    let host = discover_desktop_host().context("Desktop attachment discovery failed")?;
    let mut renderer = Renderer::new(&host, &config).context("wgpu renderer initialization failed")?;
    crate::platform::win32_desktop::trim_working_set();
    let ipc = IpcServer::start().context("IPC server initialization failed")?;

    let tray = match SystemTray::new(is_start_with_windows_enabled()) {
        Ok(t) => Some(t),
        Err(err) => {
            log::warn!("System tray unavailable ({err}); continuing without tray icon");
            None
        }
    };

    let audio = WasapiLoopbackCapture::start();
    audio.set_paused(!config.audio_reactive);

    let mut activity = ActivityMonitor::new();
    let mut video_slots: HashMap<usize, VideoSlot> = HashMap::new();
    sync_video_decoders(&renderer, &mut video_slots);

    let mut ui_child: Option<Child> = None;
    let mut manual_paused = false;
    let mut effective_paused = false;
    let mut pause_reason = String::new();
    let mut last_error: Option<String> = None;

    let mut smoothed_fps = 0.0f32;
    let mut fps_frames = 0u32;
    let mut fps_window_start = Instant::now();

    log::info!(
        "LumenWall daemon active [mode: {} | monitors: {} | wallpaper: {} | RAM: {:.1} MB]",
        renderer.attach_mode.label(),
        renderer.monitors.len(),
        config.active_wallpaper,
        current_process_ram_mb()
    );

    while !shutdown_requested() {
        let frame_start = Instant::now();

        // 1. Pump Win32 window & tray messages.
        pump_win32_messages();

        // 2. Handle System Tray actions.
        if let Some(ref tray_icon) = tray {
            for action in tray_icon.poll_actions() {
                match action {
                    TrayAction::OpenUi => spawn_ui_process(&mut ui_child),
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
                            config.active_wallpaper = next.clone();
                            config.per_monitor_wallpapers.clear();
                            if let Err(err) = renderer.apply_wallpaper(None, &next, &config) {
                                last_error = Some(err.to_string());
                            } else {
                                last_error = None;
                                sync_video_decoders(&renderer, &mut video_slots);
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

        // 3. Process inbound IPC commands from the Control Panel UI.
        while let Ok(cmd) = ipc.rx.try_recv() {
            let reply = match cmd.request {
                IpcRequest::Ping => IpcResponse::Ok,
                IpcRequest::OpenUi => {
                    spawn_ui_process(&mut ui_child);
                    IpcResponse::Ok
                }
                IpcRequest::GetStatus => {
                    // Check video decoder errors if any.
                    for slot in video_slots.values() {
                        if let Some(err) = slot.decoder.last_error() {
                            last_error = Some(err);
                        }
                    }
                    let snap = if effective_paused || !config.audio_reactive {
                        AudioSnapshot::default()
                    } else {
                        audio.snapshot()
                    };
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
                        audio_level: (snap.bass * 0.5 + snap.mid * 0.35 + snap.high * 0.15)
                            .clamp(0.0, 1.0),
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
                    if let Some(ref mon) = monitor {
                        config
                            .per_monitor_wallpapers
                            .insert(mon.clone(), wallpaper_id.clone());
                    } else {
                        config.active_wallpaper = wallpaper_id.clone();
                        config.per_monitor_wallpapers.clear();
                    }
                    match renderer.apply_wallpaper(monitor.as_deref(), &wallpaper_id, &config) {
                        Ok(()) => {
                            last_error = None;
                            sync_video_decoders(&renderer, &mut video_slots);
                            let _ = config.save();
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
                        config.active_wallpaper = next.clone();
                        config.per_monitor_wallpapers.clear();
                        match renderer.apply_wallpaper(None, &next, &config) {
                            Ok(()) => {
                                last_error = None;
                                sync_video_decoders(&renderer, &mut video_slots);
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
                    audio.set_paused(effective_paused || !config.audio_reactive);
                    if let Err(err) = config.save() {
                        log::warn!("Failed to save config.toml: {err}");
                    }
                    if layout_changed {
                        video_slots.clear();
                        match Renderer::new(&host, &config) {
                            Ok(new_renderer) => {
                                renderer = new_renderer;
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
                IpcRequest::ImportShader {
                    name,
                    source,
                    is_glsl,
                    apply,
                } => {
                    match import_shader_entry(&mut config, &name, &source, is_glsl) {
                        Ok(id) => {
                            let mut msg = format!("Imported shader '{name}' successfully.");
                            if apply {
                                config.active_wallpaper = id.clone();
                                config.per_monitor_wallpapers.clear();
                                if let Err(err) = renderer.apply_wallpaper(None, &id, &config) {
                                    last_error = Some(err.to_string());
                                    msg = format!("Imported shader, but apply failed: {err}");
                                } else {
                                    last_error = None;
                                    sync_video_decoders(&renderer, &mut video_slots);
                                }
                            }
                            let _ = config.save();
                            IpcResponse::Imported { id, message: msg }
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            last_error = Some(msg.clone());
                            IpcResponse::Error { message: msg }
                        }
                    }
                }
                IpcRequest::ImportVideo { name, path, apply } => {
                    if !std::path::Path::new(&path).exists() {
                        IpcResponse::Error {
                            message: format!("Video file not found: {path}"),
                        }
                    } else {
                        let id = unique_custom_id("video");
                        let clean_name = if name.trim().is_empty() {
                            std::path::Path::new(&path)
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Local Video")
                                .to_string()
                        } else {
                            name.trim().to_string()
                        };
                        config.custom_wallpapers.push(CustomWallpaper {
                            id: id.clone(),
                            name: clean_name.clone(),
                            kind: CustomWallpaperKind::Video,
                            path: path.clone(),
                            description: "Hardware-accelerated Media Foundation video".to_string(),
                        });
                        if apply {
                            config.active_wallpaper = id.clone();
                            config.per_monitor_wallpapers.clear();
                            if let Err(err) = renderer.apply_wallpaper(None, &id, &config) {
                                last_error = Some(err.to_string());
                            } else {
                                last_error = None;
                                sync_video_decoders(&renderer, &mut video_slots);
                            }
                        }
                        let _ = config.save();
                        IpcResponse::Imported {
                            id,
                            message: format!("Added video '{clean_name}'."),
                        }
                    }
                }
                IpcRequest::RemoveCustomWallpaper { id } => {
                    config.custom_wallpapers.retain(|w| w.id != id);
                    if config.active_wallpaper == id {
                        config.active_wallpaper = crate::config::DEFAULT_WALLPAPER_ID.to_string();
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

        // 4. Smart Pause evaluation (Manual pause OR Fullscreen/Maximized/Blocklist).
        let auto_decision = activity.poll(config.pause_mode, &config.process_blocklist);
        let should_pause = manual_paused || auto_decision.should_pause;
        let next_reason = if manual_paused {
            "Manually paused".to_string()
        } else if auto_decision.should_pause {
            auto_decision.reason.clone()
        } else {
            String::new()
        };

        if should_pause != effective_paused {
            effective_paused = should_pause;
            pause_reason = next_reason;

            if effective_paused {
                log::info!("Pausing LumenWall ({pause_reason})");
                audio.set_paused(true);
                for slot in video_slots.values() {
                    slot.decoder.set_paused(true);
                }
                if config.release_vram_on_pause {
                    renderer.release_vram_for_pause();
                }
                smoothed_fps = 0.0;
                fps_frames = 0;
                fps_window_start = Instant::now();
            } else {
                log::info!("Resuming LumenWall");
                if let Err(err) = renderer.resume_from_pause() {
                    log::error!("Failed to resume renderer: {err}");
                    last_error = Some(err.to_string());
                }
                audio.set_paused(!config.audio_reactive);
                for slot in video_slots.values() {
                    slot.decoder.set_paused(false);
                }
                fps_frames = 0;
                fps_window_start = Instant::now();
            }
        } else {
            pause_reason = next_reason;
        }

        // 5. True 0% GPU idle sleep when paused.
        if effective_paused {
            std::thread::sleep(Duration::from_millis(45));
            continue;
        }

        // 6. Upload any freshly decoded video frames into wgpu textures.
        for (&surf_idx, slot) in &mut video_slots {
            if let Some((w, h)) = slot.decoder.take_if_newer(&mut slot.last_seq, &mut slot.scratch)
            {
                renderer.upload_video_frame(surf_idx, w, h, &slot.scratch, config.video_scaling);
            }
            if let Some(err) = slot.decoder.last_error() {
                last_error = Some(err);
            }
        }

        // 7. Render one GPU frame across all desktop surfaces.
        let audio_snap = if config.audio_reactive {
            audio.snapshot()
        } else {
            AudioSnapshot::default()
        };

        if let Err(err) = renderer.render_frame(
            &audio_snap.bands,
            audio_snap.bass,
            audio_snap.mid,
            audio_snap.high,
            &config,
        ) {
            log::warn!("Render frame warning: {err}");
        }

        // 8. Rolling FPS calculation and smooth FPS-cap pacing.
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

    log::info!("Shutting down LumenWall daemon and restoring native Windows desktop...");
    video_slots.clear();
    drop(audio);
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

fn import_shader_entry(
    config: &mut AppConfig,
    name: &str,
    source: &str,
    is_glsl: bool,
) -> Result<String> {
    if is_glsl {
        transpile_shadertoy_glsl(source)?;
    } else {
        validate_wgsl(source)?;
    }

    let dir = custom_wallpapers_dir();
    std::fs::create_dir_all(&dir)?;

    let id = unique_custom_id(if is_glsl { "shadertoy" } else { "wgsl" });
    let ext = if is_glsl { "glsl" } else { "wgsl" };
    let file_path = dir.join(format!("{id}.{ext}"));
    std::fs::write(&file_path, source)?;

    let clean_name = if name.trim().is_empty() {
        if is_glsl {
            "Imported Shadertoy".to_string()
        } else {
            "Custom WGSL Shader".to_string()
        }
    } else {
        name.trim().to_string()
    };

    config.custom_wallpapers.push(CustomWallpaper {
        id: id.clone(),
        name: clean_name,
        kind: if is_glsl {
            CustomWallpaperKind::GlslShadertoy
        } else {
            CustomWallpaperKind::WgslShader
        },
        path: file_path.to_string_lossy().to_string(),
        description: if is_glsl {
            "Transpiled Shadertoy GLSL shader".to_string()
        } else {
            "Custom native WGSL shader".to_string()
        },
    });

    Ok(id)
}
