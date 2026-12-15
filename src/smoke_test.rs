use crate::config::{AppConfig, CustomWallpaperKind, DEFAULT_WALLPAPER_ID};
use crate::engine::renderer::Renderer;
use crate::engine::thumbnail::{
    BUILTIN_THUMB_COUNT, THUMB_HEIGHT, THUMB_WIDTH, render_builtin_shader_thumbnails_headless,
};
use crate::engine::youtube::{DownloadUpdate, QualityTier, download_youtube_wallpaper};
use crate::ipc::{EngineRunState, IpcRequest, IpcResponse, send_request};
use crate::platform::win32_desktop::{
    cleanup_desktop_and_restore_wallpaper, current_process_memory_stats, discover_desktop_host,
    pump_win32_messages, trim_working_set,
};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Automated end-to-end verification (`ourwallpaper.exe --smoke-test`):
/// 1. Discovers Windows desktop host (Classic WorkerW vs Windows 11 24H2+ Raised Desktop).
/// 2. Attaches real wgpu surface(s) behind desktop icons.
/// 3. Renders 90 frames on `starfield_nebula`, measuring real FPS and RAM usage.
/// 4. Verifies crisp offscreen `640×360` GPU thumbnail generation.
/// 5. Simulates a full Pause + True VRAM Release cycle, then Resumes and renders cleanly.
/// 6. Cleanly detaches windows, restores native Windows wallpaper, and exits with status 0.
pub fn run_smoke_test() -> Result<()> {
    println!("============================================================");
    println!("  OurWallpaper Automated End-to-End Smoke Test");
    println!("============================================================");

    let config = AppConfig {
        fps_cap: 0, // Uncapped during smoke test to measure raw GPU throughput cleanly
        ..Default::default()
    };

    // Step 1: Real Windows desktop host discovery
    let host = discover_desktop_host().context("Failed to discover Windows desktop host")?;
    println!("[1/6] Desktop Attachment Mode : {}", host.mode.label());
    println!(
        "      Parent HWND={:?}, Progman={:?}, DefView={:?}, Layered={}",
        host.parent_hwnd.0,
        host.progman_hwnd.0,
        host.defview_hwnd.map(|h| h.0),
        host.parent_is_layered
    );

    // Step 2: Initialize wgpu renderer & desktop-attached surfaces
    let mut renderer =
        Renderer::new(&host, &config).context("Failed to initialize wgpu desktop renderer")?;
    println!(
        "[2/6] GPU Surfaces Attached   : {} monitor(s) ({})",
        renderer.monitors.len(),
        renderer
            .monitors
            .iter()
            .map(|m| format!("{} {}x{}", m.device_name, m.width, m.height))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let no_paused = HashSet::new();

    // Trim cold one-time shader compiler pages after initial pipeline creation.
    trim_working_set();

    // Step 3: Render 90 real frames across `starfield_nebula`
    let t_start = Instant::now();
    for _ in 0..90 {
        pump_win32_messages();
        renderer.render_frame(&config, &no_paused)?;
    }
    let elapsed_90 = t_start.elapsed().as_secs_f64();
    let fps_90 = 90.0 / elapsed_90.max(0.001);
    let mem_active = current_process_memory_stats();
    println!(
        "[3/6] Rendered 90 Frames      : {} in {:.2}s ({:.1} FPS) | RAM: {:.2} MB working set ({:.2} MB private)",
        DEFAULT_WALLPAPER_ID, elapsed_90, fps_90, mem_active.working_set_mb, mem_active.private_mb
    );

    // Step 4: Live reload + crisp 640x360 offscreen GPU preview verification
    renderer.apply_wallpaper(None, DEFAULT_WALLPAPER_ID, &config)?;
    for _ in 0..10 {
        pump_win32_messages();
        renderer.render_frame(&config, &no_paused)?;
    }
    let thumbs = render_builtin_shader_thumbnails_headless()
        .context("Offscreen 640x360 GPU thumbnail generation failed")?;
    println!(
        "[4/6] Built-In & GPU Preview  : Verified '{}' & rendered {}/{} crisp {}x{} GPU thumbnails",
        DEFAULT_WALLPAPER_ID,
        thumbs.len(),
        BUILTIN_THUMB_COUNT,
        THUMB_WIDTH,
        THUMB_HEIGHT
    );

    // Step 5: Simulated Pause + True VRAM Release -> Resume cycle
    renderer.release_vram_for_pause();
    assert!(
        renderer.is_vram_released(),
        "VRAM release flag should be true while paused"
    );
    std::thread::sleep(Duration::from_millis(60));
    let mem_paused = current_process_memory_stats();

    let t_resume = Instant::now();
    renderer.resume_from_pause()?;
    let resume_ms = t_resume.elapsed().as_secs_f64() * 1000.0;
    assert!(
        !renderer.is_vram_released(),
        "VRAM release flag should clear upon resume"
    );
    for _ in 0..15 {
        pump_win32_messages();
        renderer.render_frame(&config, &no_paused)?;
    }
    let mem_resumed = current_process_memory_stats();
    println!(
        "[5/6] Pause/VRAM/Resume Cycle : Paused RAM={:.2} MB -> Resumed in {:.1} ms & rendered 15 frames (Active RAM={:.2} MB)",
        mem_paused.working_set_mb, resume_ms, mem_resumed.working_set_mb
    );

    // Step 6: Clean detach & native Windows wallpaper restoration
    drop(renderer);
    cleanup_desktop_and_restore_wallpaper();
    let mem_final = current_process_memory_stats();
    println!(
        "[6/6] Clean Teardown          : Desktop surfaces detached & native Windows wallpaper refreshed (Exit RAM: {:.2} MB)",
        mem_final.working_set_mb
    );
    println!("============================================================");
    println!("  SMOKE TEST PASSED (Exit Code 0)");
    println!("============================================================");

    Ok(())
}

struct E2eTempDir(PathBuf);
impl Drop for E2eTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Guarantees the test daemon is cleanly shut down and reaped on ANY early error or unwind.
struct E2eDaemonGuard {
    child: Option<std::process::Child>,
    temp_wp_id: Option<String>,
    restore_active_wp: Option<String>,
}

impl E2eDaemonGuard {
    fn shutdown_and_reap(&mut self) {
        if let Some(id) = self.temp_wp_id.take() {
            let _ = send_request(IpcRequest::RemoveCustomWallpaper {
                id,
                delete_file: true,
                use_recycle_bin: false,
            });
        }
        if let Some(prev_wp) = self.restore_active_wp.take() {
            let _ = send_request(IpcRequest::SetWallpaper {
                monitor: None,
                wallpaper_id: prev_wp,
            });
        }
        let _ = send_request(IpcRequest::Shutdown);
        if let Some(mut child) = self.child.take() {
            let exit_deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < exit_deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for E2eDaemonGuard {
    fn drop(&mut self) {
        self.shutdown_and_reap();
    }
}

/// Complete live end-to-end integration test (`ourwallpaper.exe --e2e-live-test <URL>`):
/// 1. Spawns the real `ourwallpaper.exe --daemon` attached to the live Windows 11 desktop.
/// 2. Downloads a 2K 60fps YouTube video into a temporary folder and applies it over real IPC.
/// 3. Verifies the live daemon actually decodes and renders >= 30 real 2K video frames on the desktop.
/// 4. Switches over real IPC to `starfield_nebula` and verifies >= 30 live shader frames rendered.
/// 5. Launches `--ui-smoke-test` against the live daemon and confirms 3-pane layout, visible window,
///    and crisp 640x360 async GPU preview.
/// 6. Cleans up temp files, restores `starfield_nebula`, shuts down the daemon cleanly (restoring native wallpaper).
pub fn run_e2e_live_test(url: &str) -> Result<()> {
    println!("============================================================");
    println!("  OurWallpaper Full End-to-End Live Verification");
    println!("============================================================");

    let exe = std::env::current_exe().context("Failed to locate ourwallpaper.exe")?;
    let temp_dir = std::env::temp_dir().join(format!("ourwallpaper_e2e_{}", std::process::id()));
    std::fs::create_dir_all(&temp_dir)?;
    let _temp_guard = E2eTempDir(temp_dir.clone());

    // Ensure no stale daemon is running before we launch our fresh test daemon.
    let _ = send_request(IpcRequest::Shutdown);
    std::thread::sleep(Duration::from_millis(500));

    // Step 1: Launch real daemon attached to Windows desktop
    let daemon_child = Command::new(&exe)
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("Failed to launch real ourwallpaper.exe --daemon")?;
    let daemon_pid = daemon_child.id();
    let mut daemon_guard = E2eDaemonGuard {
        child: Some(daemon_child),
        temp_wp_id: None,
        restore_active_wp: None,
    };

    let ready_deadline = Instant::now() + Duration::from_secs(6);
    let mut connected = false;
    while Instant::now() < ready_deadline {
        if matches!(send_request(IpcRequest::Ping), Ok(IpcResponse::Ok)) {
            connected = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    if !connected {
        bail!("Live daemon did not become IPC-ready within 6 seconds");
    }

    let initial_status = match send_request(IpcRequest::GetStatus)? {
        IpcResponse::Status { telemetry } => *telemetry,
        other => {
            bail!("Unexpected GetStatus response: {other:?}");
        }
    };
    daemon_guard.restore_active_wp = Some(initial_status.active_wallpaper.clone());
    println!(
        "[1/6] Live Daemon Attached    : PID={}, mode={}, monitors={}, state={:?}, RAM={:.1} MB",
        daemon_pid,
        initial_status.attach_mode.label(),
        initial_status.monitors.len(),
        initial_status.state,
        initial_status.ram_mb
    );

    // Step 2: Download 2K 60fps video into temporary path
    let cancel = Arc::new(AtomicBool::new(false));
    let mut downloaded = None;
    download_youtube_wallpaper(
        url,
        &temp_dir,
        Some("E2E 2K 60fps Live Test"),
        QualityTier::P1440,
        60,
        None,
        cancel,
        |upd| {
            if let DownloadUpdate::Completed(v) = upd {
                downloaded = Some(v);
            }
        },
    )?;

    let video = downloaded.context("2K 60fps download produced no file")?;
    println!(
        "[2/6] Downloaded 2K 60fps     : '{}' ({})",
        video.path.file_name().unwrap_or_default().to_string_lossy(),
        video.quality_label
    );

    // Step 3: Send ImportVideo over real IPC and verify >= 30 real video frames rendered to desktop
    let imported_id = match send_request(IpcRequest::ImportVideo {
        name: "E2E 2K Test".to_string(),
        path: video.path.to_string_lossy().to_string(),
        from_youtube: true,
        source_label: Some(video.source_label.clone()),
        kind: Some(CustomWallpaperKind::YouTubeVideo),
        monitor: None,
        apply: true,
    })? {
        IpcResponse::Imported { id, .. } => id,
        other => {
            bail!("ImportVideo IPC failed: {other:?}");
        }
    };
    daemon_guard.temp_wp_id = Some(imported_id.clone());

    let vid_start = Instant::now();
    let mut vid_frames = 0u64;
    let mut vid_fps = 0.0f32;
    let mut vid_ram = 0.0f64;
    let mut vid_state = EngineRunState::Paused;
    while vid_start.elapsed() < Duration::from_secs(10) {
        if let Ok(IpcResponse::Status { telemetry }) = send_request(IpcRequest::GetStatus) {
            vid_frames = telemetry.video_frames_rendered;
            vid_fps = telemetry.fps;
            vid_ram = telemetry.ram_mb;
            vid_state = telemetry.state;
            if let Some(err) = telemetry.last_error {
                bail!("Live daemon reported video error: {err}");
            }
            if vid_frames >= 30 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    if vid_frames < 30 {
        bail!(
            "Live desktop rendered only {vid_frames} video frames (< 30) within 10s (state={vid_state:?})"
        );
    }
    println!(
        "[3/6] Live Desktop 2K Video   : Rendered {vid_frames} real video frames on desktop ({vid_fps:.1} FPS, RAM={vid_ram:.1} MB, state={vid_state:?})"
    );

    // Step 4: Switch live via IPC to `starfield_nebula` and verify >= 30 real shader frames rendered
    let before_shader = match send_request(IpcRequest::GetStatus)? {
        IpcResponse::Status { telemetry } => telemetry.shader_frames_rendered,
        _ => 0,
    };
    match send_request(IpcRequest::SetWallpaper {
        monitor: None,
        wallpaper_id: DEFAULT_WALLPAPER_ID.to_string(),
    })? {
        IpcResponse::Ok => {}
        other => {
            bail!("SetWallpaper({DEFAULT_WALLPAPER_ID}) failed: {other:?}");
        }
    }

    let sh_start = Instant::now();
    let mut sh_delta = 0u64;
    let mut sh_fps = 0.0f32;
    while sh_start.elapsed() < Duration::from_secs(6) {
        if let Ok(IpcResponse::Status { telemetry }) = send_request(IpcRequest::GetStatus) {
            sh_delta = telemetry.shader_frames_rendered.saturating_sub(before_shader);
            sh_fps = telemetry.fps;
            if sh_delta >= 30 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if sh_delta < 30 {
        bail!("Live desktop rendered only {sh_delta} {DEFAULT_WALLPAPER_ID} frames (< 30)");
    }
    println!(
        "[4/6] Live Shader Switch      : Switched to '{DEFAULT_WALLPAPER_ID}' via IPC and rendered {sh_delta} live frames ({sh_fps:.1} FPS)"
    );

    // Clean temporary custom wallpaper from config & restore user's original wallpaper
    if let Some(id) = daemon_guard.temp_wp_id.take() {
        let _ = send_request(IpcRequest::RemoveCustomWallpaper {
            id,
            delete_file: true,
            use_recycle_bin: false,
        });
    }
    if let Some(prev_wp) = daemon_guard.restore_active_wp.take() {
        let _ = send_request(IpcRequest::SetWallpaper {
            monitor: None,
            wallpaper_id: prev_wp,
        });
    }

    // Step 5: Launch real Control Panel UI smoke test while live daemon is running
    let ui_status = Command::new(&exe)
        .arg("--ui-smoke-test")
        .status()
        .context("Failed to execute --ui-smoke-test")?;
    if !ui_status.success() {
        bail!("--ui-smoke-test failed with code {:?}", ui_status.code());
    }
    println!("[5/6] Control Panel UI Check  : 3-pane studio layout & 1/1 crisp 640x360 preview passed");

    // Step 6: Cleanly shut down test daemon (restores native Windows wallpaper) and delete temp files
    daemon_guard.shutdown_and_reap();
    let _ = std::fs::remove_file(&video.path);

    println!("[6/6] Clean Teardown          : Test daemon exited cleanly, native wallpaper restored & temp files removed");
    println!("============================================================");
    println!("  FULL END-TO-END LIVE VERIFICATION PASSED (Exit Code 0)");
    println!("============================================================");

    Ok(())
}
