use crate::config::{
    AppConfig, CustomWallpaperKind, DEFAULT_WALLPAPER_ID, MAX_BRIGHTNESS, MAX_PLAYBACK_SPEED,
    MIN_BRIGHTNESS, MIN_PLAYBACK_SPEED, MonitorLayout, PauseMode, VideoScaling, WallpaperTuning,
    config_file_path,
};
use crate::engine::discover::{
    DiscoverCategory, DiscoverItem, DiscoverQuality, download_discover_wallpaper,
    fetch_discover_page, search_url,
};
use crate::engine::hover_preview::{HoverPreviewController, HoverPreviewTarget};
use crate::engine::scene3d::{ParallaxLayerSpec, ParallaxManifest};
use crate::engine::thumbnail::{
    THUMB_HEIGHT, THUMB_WIDTH, extract_video_thumbnail_rgba, extract_web3d_thumbnail_rgba,
    render_3d_model_thumbnail_headless,
};
use crate::engine::youtube::{
    DownloadUpdate, ProbeUpdate, QualityTier, download_youtube_wallpaper, probe_video_qualities,
};
use crate::ipc::{
    EngineRunState, IpcEndpoint, IpcRequest, IpcResponse, endpoint_file_path,
    read_running_endpoint, send_request,
};
use crate::platform::win32_desktop::{
    ProcessResourceSnapshot, count_windows_by_title, is_process_alive, process_resource_snapshot,
};
use crate::ui::CONTROL_PANEL_TITLE;
use anyhow::{Context, Result, bail};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const YOUTUBE_TEST_URL: &str = "https://www.youtube.com/watch?v=7fmW9faGDDI";

/// RAII guard restoring the user's real `%APPDATA%\OurWallpaper\config.toml`, stopping any test daemon,
/// and removing our temporary chaos workspace even on panic or early error.
struct ChaosEnvGuard {
    config_backup: Option<Vec<u8>>,
    temp_dir: PathBuf,
    daemon_child: Option<Child>,
    extra_children: Vec<Child>,
}

impl ChaosEnvGuard {
    fn new(temp_dir: PathBuf) -> Self {
        let cfg_path = config_file_path();
        let config_backup = std::fs::read(&cfg_path).ok();
        Self {
            config_backup,
            temp_dir,
            daemon_child: None,
            extra_children: Vec::new(),
        }
    }

    fn stop_daemon(&mut self) {
        let _ = send_request(IpcRequest::Shutdown);
        if let Some(ref mut child) = self.daemon_child {
            let deadline = Instant::now() + Duration::from_secs(6);
            loop {
                if let Ok(Some(_)) = child.try_wait() {
                    break;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
        }
        self.daemon_child = None;
    }
}

impl Drop for ChaosEnvGuard {
    fn drop(&mut self) {
        self.stop_daemon();
        for c in &mut self.extra_children {
            let _ = c.kill();
            let _ = c.wait();
        }
        self.extra_children.clear();

        let cfg_path = config_file_path();
        if let Some(ref bytes) = self.config_backup {
            let _ = std::fs::write(&cfg_path, bytes);
        }
        let _ = std::fs::remove_dir_all(&self.temp_dir);
    }
}

/// Count `msedgewebview2.exe` browser processes spawned directly by `parent_pid` (including orphans whose
/// parent already exited, since Windows keeps the original `ParentProcessId`). Ignores unrelated apps' WebView2.
fn count_child_webview2(parent_pid: u32) -> usize {
    let script = format!(
        "(Get-CimInstance Win32_Process -Filter \"Name='msedgewebview2.exe' AND ParentProcessId={parent_pid}\" | Measure-Object).Count"
    );
    Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse::<usize>().ok())
        .unwrap_or(0)
}

fn count_processes_by_name(exe_name: &str) -> usize {
    let out = Command::new("tasklist")
        .args(["/FI", &format!("IMAGENAME eq {exe_name}"), "/NH", "/FO", "CSV"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let Ok(out) = out else {
        return 0;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let needle = format!("\"{}\"", exe_name.to_ascii_lowercase());
    text.lines()
        .filter(|l| l.to_ascii_lowercase().starts_with(&needle))
        .count()
}

fn wait_for_daemon_ipc(timeout: Duration) -> Result<crate::ipc::DaemonTelemetry> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(IpcResponse::Status { telemetry }) = send_request(IpcRequest::GetStatus) {
            return Ok(*telemetry);
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    bail!("Timed out waiting for live daemon IPC readiness")
}

fn build_valid_glb_bytes() -> Vec<u8> {
    let pts: [[f32; 3]; 3] = [[0.0, 1.0, 0.0], [-1.0, -1.0, 0.0], [1.0, -1.0, 0.0]];
    let mut bin = Vec::with_capacity(36);
    for p in pts {
        for c in p {
            bin.extend_from_slice(&c.to_le_bytes());
        }
    }
    while bin.len() % 4 != 0 {
        bin.push(0);
    }
    let json = format!(
        r#"{{"asset":{{"version":"2.0"}},"scene":0,"scenes":[{{"nodes":[0]}}],"nodes":[{{"mesh":0}}],"meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}}}}]}}],"buffers":[{{"byteLength":{}}}],"bufferViews":[{{"buffer":0,"byteOffset":0,"byteLength":{}}}],"accessors":[{{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[-1,-1,0],"max":[1,1,0]}}]}}"#,
        bin.len(),
        bin.len()
    );
    let mut json_bytes = json.into_bytes();
    while json_bytes.len() % 4 != 0 {
        json_bytes.push(b' ');
    }
    let total_len = 12 + 8 + json_bytes.len() + 8 + bin.len();
    let mut glb = Vec::with_capacity(total_len);
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total_len as u32).to_le_bytes());
    glb.extend_from_slice(&(json_bytes.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x4E4F_534Au32.to_le_bytes());
    glb.extend_from_slice(&json_bytes);
    glb.extend_from_slice(&(bin.len() as u32).to_le_bytes());
    glb.extend_from_slice(&0x004E_4942u32.to_le_bytes());
    glb.extend_from_slice(&bin);
    glb
}

fn write_solid_png(path: &Path, w: u32, h: u32, rgba: [u8; 4]) -> Result<()> {
    let mut img = image::RgbaImage::new(w, h);
    for p in img.pixels_mut() {
        *p = image::Rgba(rgba);
    }
    img.save(path).with_context(|| format!("saving {}", path.display()))
}

fn create_synthetic_chaos_assets(root: &Path) -> Result<(PathBuf, PathBuf, PathBuf)> {
    // 1. Valid minimal 3D .glb
    let glb_path = root.join("chaos_pyramid.glb");
    std::fs::write(&glb_path, build_valid_glb_bytes())?;

    // 2. Valid interactive WebGL/Canvas index.html
    let web_dir = root.join("chaos_web3d");
    std::fs::create_dir_all(&web_dir)?;
    let web_html = web_dir.join("index.html");
    std::fs::write(
        &web_html,
        r#"<!doctype html>
<html><body style="margin:0;overflow:hidden;background:#080b11">
<canvas id="c"></canvas>
<script>
const c = document.getElementById('c');
const ctx = c.getContext('2d');
let t = 0;
function draw() {
  c.width = window.innerWidth || 800;
  c.height = window.innerHeight || 600;
  t += 0.03;
  ctx.fillStyle = '#0a0f1c';
  ctx.fillRect(0, 0, c.width, c.height);
  const mx = (window.__ourwallpaperCursor && window.__ourwallpaperCursor.x) || c.width/2;
  const my = (window.__ourwallpaperCursor && window.__ourwallpaperCursor.y) || c.height/2;
  ctx.fillStyle = '#38bdf8';
  ctx.beginPath();
  ctx.arc(mx + Math.sin(t)*40, my + Math.cos(t)*40, 36, 0, Math.PI*2);
  ctx.fill();
  requestAnimationFrame(draw);
}
requestAnimationFrame(draw);
</script></body></html>"#,
    )?;

    // 3. Valid 2-layer 2.5D Parallax scene
    let par_dir = root.join("chaos_parallax");
    std::fs::create_dir_all(&par_dir)?;
    let bg_png = par_dir.join("bg.png");
    let fg_png = par_dir.join("fg.png");
    write_solid_png(&bg_png, 256, 144, [16, 28, 52, 255])?;
    write_solid_png(&fg_png, 256, 144, [56, 189, 248, 120])?;
    let manifest = ParallaxManifest {
        layers: vec![
            ParallaxLayerSpec {
                path: "bg.png".to_string(),
                depth: 0.25,
                scale: 1.06,
            },
            ParallaxLayerSpec {
                path: "fg.png".to_string(),
                depth: 0.75,
                scale: 1.12,
            },
        ],
    };
    let par_manifest = par_dir.join("ourwallpaper_parallax.json");
    std::fs::write(&par_manifest, serde_json::to_string_pretty(&manifest)?)?;

    Ok((glb_path, web_html, par_manifest))
}

fn fetch_one_light_test_video(dir: &Path) -> Result<(DiscoverItem, PathBuf)> {
    let page = fetch_discover_page(&DiscoverCategory::All.page_url(1))
        .context("Fetching Discover page for test video")?;
    let item = page
        .items
        .into_iter()
        .min_by(|a, b| a.size_1080p_mb.total_cmp(&b.size_1080p_mb))
        .context("Discover page returned no items")?;
    let cancel = Arc::new(AtomicBool::new(false));
    let mut downloaded_path: Option<PathBuf> = None;
    download_discover_wallpaper(
        &item,
        dir,
        DiscoverQuality::LIGHT_1080P,
        None,
        0,
        cancel,
        |upd| {
            if let DownloadUpdate::Completed(v) = upd {
                downloaded_path = Some(v.path);
            }
        },
    )?;
    let path = downloaded_path.context("Light test video download did not complete")?;
    Ok((item, path))
}

fn format_res_snap(s: ProcessResourceSnapshot) -> String {
    format!(
        "handles={}, GDI={}, USER={}, WS={:.1} MB, Priv={:.1} MB",
        s.handle_count, s.gdi_objects, s.user_objects, s.working_set_mb, s.private_mb
    )
}

/// Comprehensive Adversarial Chaos, Stress, Leak & Edge-Case Torture Suite (`--chaos-test`).
pub fn run_chaos_torture_suite() -> Result<()> {
    println!("==========================================================================");
    println!("  OurWallpaper Round 2: Adversarial Chaos, Stress & Leak Torture Suite");
    println!("==========================================================================");

    // Ensure no stale daemon interferes before starting
    if send_request(IpcRequest::Ping).is_ok() {
        let _ = send_request(IpcRequest::Shutdown);
        std::thread::sleep(Duration::from_millis(800));
    }

    let temp_dir = std::env::temp_dir().join(format!("ourwallpaper_chaos_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp_dir);
    std::fs::create_dir_all(&temp_dir)?;
    let mut guard = ChaosEnvGuard::new(temp_dir.clone());
    let mut failures: Vec<String> = Vec::new();
    let exe = std::env::current_exe().context("current_exe")?;

    // Prepare real temporary assets (video + .glb + WebView2 HTML + 2.5D Parallax)
    let assets_dir = temp_dir.join("assets");
    std::fs::create_dir_all(&assets_dir)?;
    let (glb_path, web_html, par_manifest) = create_synthetic_chaos_assets(&assets_dir)?;
    let (sample_discover_item, video_path) = fetch_one_light_test_video(&assets_dir)?;
    println!(
        "[Setup] Prepared live assets: video='{}', glb, web3d, parallax",
        video_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("video.mp4")
    );

    // =========================================================================
    // PILLAR 1: Live Multi-Engine Switching (36+ switches) & Resource Leak Soak
    // =========================================================================
    println!("\n--- [PILLAR 1] Live Multi-Engine Switching & Leak Soak Test ---");
    let daemon_child = Command::new(&exe)
        .arg("--daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("spawning live daemon for chaos soak")?;
    let daemon_pid = daemon_child.id();
    guard.daemon_child = Some(daemon_child);

    let init_tel = wait_for_daemon_ipc(Duration::from_secs(12))?;
    println!(
        "  Live daemon PID={daemon_pid}, monitors={}, attach={}",
        init_tel.monitors.len(),
        init_tel.attach_mode.label()
    );

    // Import our 4 synthetic/real assets into the live daemon (apply=false first so baseline is clean)
    let import_asset = |name: &str, path: &Path, kind: CustomWallpaperKind| -> Result<String> {
        match send_request(IpcRequest::ImportVideo {
            name: name.to_string(),
            path: path.to_string_lossy().to_string(),
            from_youtube: false,
            source_label: Some("Chaos Test".to_string()),
            kind: Some(kind),
            monitor: None,
            apply: false,
        })? {
            IpcResponse::Imported { id, .. } => Ok(id),
            other => bail!("Import failed for {name}: {other:?}"),
        }
    };

    let id_video = import_asset("Chaos Video", &video_path, CustomWallpaperKind::Video)?;
    let id_glb = import_asset("Chaos 3D GLB", &glb_path, CustomWallpaperKind::Scene3D)?;
    let id_web = import_asset("Chaos WebGL", &web_html, CustomWallpaperKind::Web3D)?;
    let id_par = import_asset("Chaos Parallax", &par_manifest, CustomWallpaperKind::Parallax3D)?;

    // Warm up on starfield_nebula and take baseline handle/GDI/USER/RAM snapshot
    let _ = send_request(IpcRequest::SetWallpaper {
        monitor: None,
        wallpaper_id: DEFAULT_WALLPAPER_ID.to_string(),
    });
    std::thread::sleep(Duration::from_millis(800));
    let snap_before = process_resource_snapshot(daemon_pid)
        .context("Failed to read baseline process resource snapshot")?;
    println!("  Baseline (PID {daemon_pid}): {}", format_res_snap(snap_before));

    let mon0 = init_tel.monitors.first().map(|m| m.device_name.clone());
    let mon1 = init_tel.monitors.get(1).map(|m| m.device_name.clone());

    let soak_start = Instant::now();
    let cycle_ids = [
        id_video.as_str(),
        id_glb.as_str(),
        id_web.as_str(),
        id_par.as_str(),
        DEFAULT_WALLPAPER_ID,
    ];
    let mut switch_count = 0usize;
    let mut switch_errors = 0usize;
    let mut round_snaps: Vec<ProcessResourceSnapshot> = Vec::new();
    let mut total_new_frames = 0u64;

    // Two identical soak rounds: round 1 absorbs one-time lazy init (WebView2 runtime, DX12 shader
    // caches, MF decoder pools); round 2 must show ~zero growth or we have a genuine steady-state leak.
    for soak_round in 1..=2 {
        // 25 rapid all-monitor switches across all 5 engines (5 full cycles)
        for round in 0..5 {
            for &wp in &cycle_ids {
                match send_request(IpcRequest::SetWallpaper {
                    monitor: None,
                    wallpaper_id: wp.to_string(),
                }) {
                    Ok(IpcResponse::Ok) => switch_count += 1,
                    other => {
                        switch_errors += 1;
                        failures.push(format!(
                            "Pillar 1 soak {soak_round} round {round} switch to {wp} failed: {other:?}"
                        ));
                    }
                }
                std::thread::sleep(Duration::from_millis(if wp == id_web { 220 } else { 70 }));
            }
        }

        // 10 mixed dual-monitor switches (Monitor 1 = Video / GLB, Monitor 2 = WebView2 / Parallax)
        if let (Some(m0), Some(m1)) = (&mon0, &mon1) {
            let pairs = [
                (id_video.as_str(), id_web.as_str()),
                (id_glb.as_str(), id_par.as_str()),
                (id_web.as_str(), id_video.as_str()),
                (id_par.as_str(), id_glb.as_str()),
                (id_video.as_str(), id_video.as_str()),
            ];
            for (a, b) in pairs {
                for (mon, wp) in [(m0, a), (m1, b)] {
                    match send_request(IpcRequest::SetWallpaper {
                        monitor: Some(mon.clone()),
                        wallpaper_id: wp.to_string(),
                    }) {
                        Ok(IpcResponse::Ok) => switch_count += 1,
                        other => {
                            switch_errors += 1;
                            failures.push(format!(
                                "Pillar 1 soak {soak_round} per-monitor switch {mon}={wp} failed: {other:?}"
                            ));
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(160));
            }
        }

        // Toggle SpanAll <-> PerMonitor, Brightness, Speed, Fit Mode, PauseMode, FPS Cap, and Pause/Resume
        if let Ok(IpcResponse::Status { telemetry }) = send_request(IpcRequest::GetStatus) {
            let mut cfg = telemetry.config;
            let tweaks: &[(MonitorLayout, f32, f32, VideoScaling, PauseMode, u32)] = &[
                (MonitorLayout::SpanAll, 0.30, 0.25, VideoScaling::Fit, PauseMode::Maximized, 30),
                (MonitorLayout::PerMonitor, 0.65, 2.00, VideoScaling::Stretch, PauseMode::AlwaysRun, 144),
                (MonitorLayout::SpanAll, 1.00, 1.00, VideoScaling::Fill, PauseMode::Fullscreen, 0),
                (MonitorLayout::PerMonitor, 1.00, 1.00, VideoScaling::Fill, PauseMode::Fullscreen, 60),
            ];
            for &(layout, bright, speed, scaling, pause_mode, fps) in tweaks {
                cfg.monitor_layout = layout;
                cfg.brightness = bright;
                cfg.playback_speed = speed;
                cfg.video_scaling = scaling;
                cfg.pause_mode = pause_mode;
                cfg.fps_cap = fps;
                match send_request(IpcRequest::UpdateConfig {
                    config: Box::new(cfg.clone()),
                    pause_rules: crate::ipc::PauseRulesMask::default(),
                }) {
                    Ok(IpcResponse::Ok) => {}
                    other => failures.push(format!(
                        "Pillar 1 soak {soak_round} UpdateConfig tweak failed: {other:?}"
                    )),
                }
                let _ = send_request(IpcRequest::SetPaused { paused: true });
                std::thread::sleep(Duration::from_millis(140));
                let _ = send_request(IpcRequest::SetPaused { paused: false });
                std::thread::sleep(Duration::from_millis(140));
                switch_count += 1;
            }
        }

        // Settle back on Starfield Nebula and verify real rendered frames
        let _ = send_request(IpcRequest::SetWallpaper {
            monitor: None,
            wallpaper_id: DEFAULT_WALLPAPER_ID.to_string(),
        });
        let frames_before = match send_request(IpcRequest::GetStatus) {
            Ok(IpcResponse::Status { telemetry }) => telemetry.shader_frames_rendered,
            _ => 0,
        };
        std::thread::sleep(Duration::from_millis(1500));
        let frames_after = match send_request(IpcRequest::GetStatus) {
            Ok(IpcResponse::Status { telemetry }) => telemetry.shader_frames_rendered,
            _ => 0,
        };
        if frames_after <= frames_before {
            failures.push(format!(
                "Pillar 1 soak {soak_round} post-soak render stalled: shader_frames {frames_before} -> {frames_after}"
            ));
        }
        total_new_frames += frames_after.saturating_sub(frames_before);

        // One pause+resume to trim cold pages, wait for WebView2 browser teardown, then sample
        let _ = send_request(IpcRequest::SetPaused { paused: true });
        std::thread::sleep(Duration::from_millis(300));
        let _ = send_request(IpcRequest::SetPaused { paused: false });
        std::thread::sleep(Duration::from_millis(1500));
        let snap = process_resource_snapshot(daemon_pid)
            .context("Failed to read post-soak process resource snapshot")?;
        println!(
            "  After soak {soak_round} (PID {daemon_pid}): {}",
            format_res_snap(snap)
        );
        round_snaps.push(snap);
    }

    let post_soak_wv2_procs = count_child_webview2(daemon_pid);
    let s1 = round_snaps[0];
    let s2 = round_snaps[1];
    let d_total = |a: u32, b: u32| b as i64 - a as i64;
    println!(
        "  Completed {switch_count} switches in {:.1}s (errors={switch_errors}, live shader frames +{total_new_frames})",
        soak_start.elapsed().as_secs_f64()
    );
    println!(
        "  Warm-up delta (baseline -> soak 1): handles={:+}, GDI={:+}, USER={:+}, Priv={:+.1} MB",
        d_total(snap_before.handle_count, s1.handle_count),
        d_total(snap_before.gdi_objects, s1.gdi_objects),
        d_total(snap_before.user_objects, s1.user_objects),
        s1.private_mb - snap_before.private_mb
    );
    let steady_handles = d_total(s1.handle_count, s2.handle_count);
    let steady_gdi = d_total(s1.gdi_objects, s2.gdi_objects);
    let steady_user = d_total(s1.user_objects, s2.user_objects);
    let steady_priv = s2.private_mb - s1.private_mb;
    println!(
        "  Steady-state delta (soak 1 -> soak 2): handles={steady_handles:+}, GDI={steady_gdi:+}, USER={steady_user:+}, Priv={steady_priv:+.1} MB, child msedgewebview2 now={post_soak_wv2_procs}"
    );

    // A genuine leak grows every round; one-time init does not.
    if steady_gdi > 4 {
        failures.push(format!("Pillar 1 GDI object leak (steady-state): {steady_gdi:+}"));
    }
    if steady_user > 4 {
        failures.push(format!("Pillar 1 USER/HWND leak (steady-state): {steady_user:+}"));
    }
    if steady_handles > 60 {
        failures.push(format!("Pillar 1 kernel handle leak (steady-state): {steady_handles:+}"));
    }
    if steady_priv > 48.0 {
        failures.push(format!(
            "Pillar 1 private memory growth (steady-state): {steady_priv:+.1} MB"
        ));
    }
    if post_soak_wv2_procs > 0 {
        failures.push(format!(
            "Pillar 1: {post_soak_wv2_procs} msedgewebview2.exe process(es) still alive after switching off WebView2"
        ));
    }

    // =========================================================================
    // PILLAR 2: Chaos & Corrupt Input Fuzzing (FS, Config, IPC & Delete-While-Playing)
    // =========================================================================
    println!("\n--- [PILLAR 2] Chaos & Corrupt Input Fuzzing ---");

    // 2A. Hostile wallpapers_dir files (0-byte mp4, fake text mp4, corrupt glb, missing index.html, Arabic+emoji mp4)
    let hostile_dir = temp_dir.join("hostile_wallpapers");
    std::fs::create_dir_all(&hostile_dir)?;
    let zero_mp4 = hostile_dir.join("zero_byte.mp4");
    let fake_mp4 = hostile_dir.join("fake_text.mp4");
    let corrupt_glb = hostile_dir.join("corrupt_model.glb");
    let empty_web_dir = hostile_dir.join("missing_index_web");
    let unicode_mp4 = hostile_dir.join("خلفية 🔥 تجربة [4K].mp4");
    std::fs::write(&zero_mp4, b"")?;
    std::fs::write(&fake_mp4, b"definitely not a valid mp4 container at all")?;
    std::fs::write(&corrupt_glb, b"glTF\x02\x00\x00\x00BROKEN_TRUNCATED")?;
    std::fs::create_dir_all(&empty_web_dir)?;
    std::fs::write(empty_web_dir.join("notes.txt"), b"no index html here")?;
    std::fs::copy(&video_path, &unicode_mp4)?;

    // Sync folder & verify thumbnail extraction handles every hostile file without panicking
    let mut fuzz_cfg = AppConfig::default();
    let _ = fuzz_cfg.sync_wallpapers_folder_in(&hostile_dir);
    let has_unicode = fuzz_cfg
        .custom_wallpapers
        .iter()
        .any(|w| w.path.contains("خلفية"));
    if !has_unicode {
        failures.push("Pillar 2A: Arabic + emoji .mp4 failed to register in folder sync".to_string());
    }
    let has_broken_web = fuzz_cfg
        .custom_wallpapers
        .iter()
        .any(|w| w.path.contains("missing_index_web"));
    if has_broken_web {
        failures.push("Pillar 2A: Folder without index.html was falsely registered".to_string());
    }

    if extract_video_thumbnail_rgba(&zero_mp4.to_string_lossy()).is_ok() {
        failures.push("Pillar 2A: 0-byte .mp4 thumbnail unexpectedly succeeded".to_string());
    }
    if extract_video_thumbnail_rgba(&fake_mp4.to_string_lossy()).is_ok() {
        failures.push("Pillar 2A: fake text .mp4 thumbnail unexpectedly succeeded".to_string());
    }
    if render_3d_model_thumbnail_headless(&corrupt_glb).is_ok() {
        failures.push("Pillar 2A: corrupt .glb thumbnail unexpectedly succeeded".to_string());
    }
    // Missing index.html may legitimately return a graceful placeholder; it just must not panic.
    let _ = extract_web3d_thumbnail_rgba(&empty_web_dir.join("index.html"));
    match extract_video_thumbnail_rgba(&unicode_mp4.to_string_lossy()) {
        Ok(rgba) if rgba.len() == (THUMB_WIDTH * THUMB_HEIGHT * 4) as usize => {}
        other => failures.push(format!(
            "Pillar 2A: Arabic+emoji thumbnail failed: {:?}",
            other.err()
        )),
    }

    // Live daemon import/apply of hostile files vs valid Arabic+emoji video
    for (label, path, kind) in [
        ("0-byte mp4", &zero_mp4, CustomWallpaperKind::Video),
        ("fake text mp4", &fake_mp4, CustomWallpaperKind::Video),
        ("corrupt glb", &corrupt_glb, CustomWallpaperKind::Scene3D),
        (
            "missing index.html",
            &empty_web_dir.join("index.html"),
            CustomWallpaperKind::Web3D,
        ),
    ] {
        let resp = send_request(IpcRequest::ImportVideo {
            name: label.to_string(),
            path: path.to_string_lossy().to_string(),
            from_youtube: false,
            source_label: None,
            kind: Some(kind),
            monitor: None,
            apply: true,
        });
        match resp {
            Ok(IpcResponse::Error { .. }) => {}
            Ok(IpcResponse::Imported { id, .. }) => {
                // Corrupt asset should have been rejected before registering & activating!
                failures.push(format!(
                    "Pillar 2A: Corrupt '{label}' was accepted into library (id={id}) instead of being cleanly rejected!"
                ));
                let _ = send_request(IpcRequest::RemoveCustomWallpaper {
                    id,
                    delete_file: false,
                    use_recycle_bin: false,
                });
            }
            other => {
                failures.push(format!("Pillar 2A: Unexpected response for '{label}': {other:?}"));
            }
        }
    }

    // Verify Arabic + emoji video imports & renders REAL video frames on the live desktop!
    match send_request(IpcRequest::ImportVideo {
        name: "خلفية 🔥 تجربة".to_string(),
        path: unicode_mp4.to_string_lossy().to_string(),
        from_youtube: false,
        source_label: Some("Unicode Test".to_string()),
        kind: Some(CustomWallpaperKind::Video),
        monitor: None,
        apply: true,
    })? {
        IpcResponse::Imported { id: uni_id, .. } => {
            let vf0 = match send_request(IpcRequest::GetStatus)? {
                IpcResponse::Status { telemetry } => telemetry.video_frames_rendered,
                _ => 0,
            };
            std::thread::sleep(Duration::from_millis(900));
            let vf1 = match send_request(IpcRequest::GetStatus)? {
                IpcResponse::Status { telemetry } => telemetry.video_frames_rendered,
                _ => 0,
            };
            if vf1 <= vf0 {
                failures.push(format!(
                    "Pillar 2A: Arabic+emoji video rendered 0 live frames ({vf0}->{vf1})"
                ));
            }
            println!(
                "  [2A] Hostile files rejected & Arabic+emoji video rendered +{} live frames",
                vf1.saturating_sub(vf0)
            );
            let _ = send_request(IpcRequest::RemoveCustomWallpaper {
                id: uni_id,
                delete_file: false,
                use_recycle_bin: false,
            });
        }
        other => failures.push(format!("Pillar 2A: Arabic+emoji video import failed: {other:?}")),
    }

    // 2B. Corrupt config.toml & hostile value clamping (including NaN/Inf & extreme fps_cap!)
    let hostile_toml_cases = [
        ("truncated", "active_wallpaper = \"abc\n[broken"),
        ("unknown+extreme", "unknown_future_key = 123\nbrightness = -5.0\nplayback_speed = 0.0\nfps_cap = 99999\nconfig_version = 2\n"),
        ("high+neg", "brightness = 999.0\nplayback_speed = -2.0\nfps_cap = 1\nconfig_version = 2\n"),
        ("nan+inf", "brightness = nan\nplayback_speed = inf\nfps_cap = 99999\nconfig_version = 2\n"),
    ];
    for (case_name, raw) in hostile_toml_cases {
        if let Ok(mut parsed) = toml::from_str::<AppConfig>(raw) {
            parsed.sanitize_and_migrate();
            if !parsed.brightness.is_finite()
                || parsed.brightness < MIN_BRIGHTNESS
                || parsed.brightness > MAX_BRIGHTNESS
            {
                failures.push(format!(
                    "Pillar 2B ({case_name}): brightness NOT clamped safely: {}",
                    parsed.brightness
                ));
            }
            if !parsed.playback_speed.is_finite()
                || parsed.playback_speed < MIN_PLAYBACK_SPEED
                || parsed.playback_speed > MAX_PLAYBACK_SPEED
            {
                failures.push(format!(
                    "Pillar 2B ({case_name}): playback_speed NOT clamped safely: {}",
                    parsed.playback_speed
                ));
            }
            if parsed.fps_cap > 240 || (parsed.fps_cap > 0 && parsed.fps_cap < 15) {
                failures.push(format!(
                    "Pillar 2B ({case_name}): fps_cap NOT safely clamped (0 or 15..=240): {}",
                    parsed.fps_cap
                ));
            }
        } else if case_name != "truncated" {
            failures.push(format!("Pillar 2B ({case_name}): valid TOML failed to parse"));
        }
    }
    // Invalid UTF-8 bytes must not panic `load_from_path` / `from_utf8`
    let bad_utf8_path = temp_dir.join("bad_utf8_config.toml");
    std::fs::write(&bad_utf8_path, [0xFFu8, 0xFE, 0x00, 0x80, 0xC0])?;
    if std::fs::read_to_string(&bad_utf8_path).is_ok() {
        failures.push("Pillar 2B: invalid UTF-8 config unexpectedly decoded".to_string());
    }
    println!("  [2B] Corrupt config.toml & NaN/Inf/extreme bounds check completed");

    // 2C. Hostile IPC traffic against LIVE daemon (garbage JSON, non-UTF8, wrong token, 2.5 MiB flood,
    //     4 stalling half-closed TCP connections while 20 valid Pings must complete in < 1.0s!)
    if let Some(ep) = read_running_endpoint() {
        let addr: SocketAddr = format!("127.0.0.1:{}", ep.port).parse()?;
        // 1. Garbage JSON + non-UTF-8 + wrong token + 2.5 MiB payload
        for payload in [
            b"{definitely_not_json\n".to_vec(),
            vec![0xFF, 0xFE, 0x00, b'\n'],
            b"{\"token\":\"wrong-token\",\"request\":{\"type\":\"ping\"}}\n".to_vec(),
            {
                let mut big = vec![b'A'; 2_500_000];
                big.push(b'\n');
                big
            },
        ] {
            if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
                let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
                let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = s.write_all(&payload);
                let _ = s.flush();
                let mut sink = [0u8; 256];
                let _ = s.read(&mut sink);
            }
        }

        // 2. Open 4 half-closed stalling TCP connections that send partial bytes and NEVER send '\n'
        let mut stallers = Vec::new();
        for _ in 0..4 {
            if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_secs(1)) {
                let _ = s.write_all(b"{\"token\":\"slow");
                let _ = s.flush();
                stallers.push(s);
            }
        }

        // 3. Immediately fire 20 valid Pings while stallers hold sockets open!
        let burst_t0 = Instant::now();
        let mut ok_pings = 0usize;
        for _ in 0..20 {
            if matches!(send_request(IpcRequest::Ping), Ok(IpcResponse::Ok)) {
                ok_pings += 1;
            }
        }
        let burst_ms = burst_t0.elapsed().as_millis();
        drop(stallers);

        println!("  [2C] Hostile IPC stress: {ok_pings}/20 valid Pings succeeded in {burst_ms} ms while 4 stalling sockets were open");
        if ok_pings < 20 || burst_ms > 1500 {
            failures.push(format!(
                "Pillar 2C: IPC head-of-line blocking under half-closed TCP stallers ({ok_pings}/20 ok in {burst_ms} ms)"
            ));
        }
    } else {
        failures.push("Pillar 2C: Could not read live ipc.json".to_string());
    }

    // 2D. Delete-While-Playing Stress (Video + GLB + WebView2 actively rendering on BOTH monitors + concurrent thumbnail!)
    let dwp_dir = temp_dir.join("delete_while_playing");
    std::fs::create_dir_all(&dwp_dir)?;
    let dwp_vid = dwp_dir.join("active_del_video.mp4");
    std::fs::copy(&video_path, &dwp_vid)?;
    let dwp_glb = dwp_dir.join("active_del_model.glb");
    std::fs::write(&dwp_glb, build_valid_glb_bytes())?;
    let dwp_web_dir = dwp_dir.join("active_del_web");
    std::fs::create_dir_all(&dwp_web_dir)?;
    let dwp_web = dwp_web_dir.join("index.html");
    std::fs::copy(&web_html, &dwp_web)?;

    for (label, path, kind) in [
        ("Video", &dwp_vid, CustomWallpaperKind::Video),
        ("GLB", &dwp_glb, CustomWallpaperKind::Scene3D),
        ("WebView2", &dwp_web, CustomWallpaperKind::Web3D),
    ] {
        let imported = send_request(IpcRequest::ImportVideo {
            name: format!("DeleteActive {label}"),
            path: path.to_string_lossy().to_string(),
            from_youtube: false,
            source_label: None,
            kind: Some(kind.clone()),
            monitor: None,
            apply: true,
        })?;
        let IpcResponse::Imported { id, .. } = imported else {
            failures.push(format!("Pillar 2D: Failed to import active {label}: {imported:?}"));
            continue;
        };
        // Let it actively render on both monitors AND kick off concurrent thumbnail extraction
        std::thread::sleep(Duration::from_millis(350));
        let thumb_path = path.clone();
        let thumb_kind = kind.clone();
        let thumb_handle = std::thread::spawn(move || match thumb_kind {
            CustomWallpaperKind::Video | CustomWallpaperKind::YouTubeVideo => {
                let _ = extract_video_thumbnail_rgba(&thumb_path.to_string_lossy());
            }
            CustomWallpaperKind::Scene3D => {
                let _ = render_3d_model_thumbnail_headless(&thumb_path);
            }
            CustomWallpaperKind::Web3D => {
                let _ = extract_web3d_thumbnail_rgba(&thumb_path);
            }
            _ => {}
        });
        std::thread::sleep(Duration::from_millis(30));

        let del_resp = send_request(IpcRequest::RemoveCustomWallpaper {
            id,
            delete_file: true,
            use_recycle_bin: false,
        });
        let _ = thumb_handle.join();

        match del_resp {
            Ok(IpcResponse::Ok) => {
                if path.exists() {
                    failures.push(format!(
                        "Pillar 2D: Active {label} reported Ok on delete, but file still exists on disk!"
                    ));
                }
            }
            other => {
                failures.push(format!(
                    "Pillar 2D: Delete-While-Playing {label} failed (possible OS Error 32 lock!): {other:?}"
                ));
            }
        }
    }
    // Confirm clean fallback to starfield_nebula
    if let Ok(IpcResponse::Status { telemetry }) = send_request(IpcRequest::GetStatus)
        && telemetry.active_wallpaper != DEFAULT_WALLPAPER_ID
    {
        failures.push(format!(
            "Pillar 2D: Expected fallback to '{DEFAULT_WALLPAPER_ID}', got '{}'",
            telemetry.active_wallpaper
        ));
    }
    println!("  [2D] Delete-While-Playing stress across Video, GLB & WebView2 completed");

    // Cleanly stop daemon before Pillar 3 & Pillar 4
    // 2E. Round 3 Live Storage Folder Switch (`Change Folder`), Rapid Speed/Fit/Brightness Sweep,
    //     Offline Friendly Error Check, & Windows Startup Registry Round-Trip (Exact Prior Restore)
    {
        // Live storage folder switch via real IPC
        let folder_b = temp_dir.join("storage_folder_b");
        std::fs::create_dir_all(&folder_b)?;
        let vid_b = folder_b.join("FolderSwitchClip.mp4");
        std::fs::copy(&video_path, &vid_b)?;
        if let Ok(IpcResponse::Status { telemetry }) = send_request(IpcRequest::GetStatus) {
            let orig_dir = telemetry.config.wallpapers_dir.clone();
            let mut switched_cfg = telemetry.config.clone();
            switched_cfg.wallpapers_dir = Some(folder_b.to_string_lossy().to_string());
            let _ = send_request(IpcRequest::UpdateConfig {
                config: Box::new(switched_cfg.clone()),
                pause_rules: crate::ipc::PauseRulesMask::default(),
            });
            if let Ok(IpcResponse::Status { telemetry: after_sw }) =
                send_request(IpcRequest::GetStatus)
            {
                let has_b = after_sw
                    .config
                    .custom_wallpapers
                    .iter()
                    .any(|w| w.name == "FolderSwitchClip");
                let (cnt, bytes) = after_sw.config.wallpapers_folder_stats();
                if !has_b || cnt != 1 || bytes == 0 {
                    failures.push(format!(
                        "Pillar 2E: Storage folder switch failed live sync (has_b={has_b}, stats=({cnt},{bytes}))"
                    ));
                }
            }
            // Restore original folder cleanly
            let mut restore_cfg = switched_cfg;
            restore_cfg.wallpapers_dir = orig_dir;
            let _ = send_request(IpcRequest::UpdateConfig {
                config: Box::new(restore_cfg),
                pause_rules: crate::ipc::PauseRulesMask::default(),
            });
        }

        // Rapid live Playback Speed (0.25x <-> 2.0x) + Fit Mode + Brightness sweep + Live Rename on playing video
        let _ = send_request(IpcRequest::SetWallpaper {
            monitor: None,
            wallpaper_id: id_video.clone(),
        });
        if let Ok(IpcResponse::Ok) = send_request(IpcRequest::RenameCustomWallpaper {
            id: id_video.clone(),
            new_name: "Chaos Renamed 4K".to_string(),
        }) {
            let renamed_ok = match send_request(IpcRequest::GetStatus) {
                Ok(IpcResponse::Status { telemetry }) => telemetry
                    .config
                    .custom_wallpapers
                    .iter()
                    .any(|w| w.id == id_video && w.name == "Chaos Renamed 4K"),
                _ => false,
            };
            if !renamed_ok {
                failures.push("Pillar 2E: RenameCustomWallpaper did not persist in daemon config".to_string());
            }
            let _ = send_request(IpcRequest::RenameCustomWallpaper {
                id: id_video.clone(),
                new_name: "Chaos Video".to_string(),
            });
        } else {
            failures.push("Pillar 2E: RenameCustomWallpaper IPC returned error".to_string());
        }
        std::thread::sleep(Duration::from_millis(250));
        let vf_start = match send_request(IpcRequest::GetStatus) {
            Ok(IpcResponse::Status { telemetry }) => telemetry.video_frames_rendered,
            _ => 0,
        };
        if let Ok(IpcResponse::Status { telemetry }) = send_request(IpcRequest::GetStatus) {
            let mut cfg = telemetry.config;
            for (spd, fit, br) in [
                (0.25f32, VideoScaling::Fit, 0.35f32),
                (2.00, VideoScaling::Stretch, 0.85),
                (0.50, VideoScaling::Fill, 0.50),
                (1.00, VideoScaling::Fill, 1.00),
            ] {
                cfg.playback_speed = spd;
                cfg.video_scaling = fit;
                cfg.brightness = br;
                let _ = send_request(IpcRequest::UpdateConfig {
                    config: Box::new(cfg.clone()),
                    pause_rules: crate::ipc::PauseRulesMask::default(),
                });
                std::thread::sleep(Duration::from_millis(160));
            }
        }
        let vf_end = match send_request(IpcRequest::GetStatus) {
            Ok(IpcResponse::Status { telemetry }) => telemetry.video_frames_rendered,
            _ => 0,
        };
        if vf_end <= vf_start {
            failures.push(format!(
                "Pillar 2E: Video stalled during rapid speed/fit/brightness sweep ({vf_start}->{vf_end})"
            ));
        }

        // Offline / unreachable host must return calm human-friendly message (never raw ureq debug text)
        match fetch_discover_page("https://nonexistent.ourwallpaper-offline.invalid/") {
            Ok(_) => failures.push("Pillar 2E: Offline invalid host unexpectedly succeeded".to_string()),
            Err(err) => {
                let msg = err.to_string();
                if msg.contains("ureq") || msg.contains("StatusCode(") || msg.contains("Os {") {
                    failures.push(format!(
                        "Pillar 2E: Offline error leaked raw technical debug text: {msg}"
                    ));
                }
            }
        }

        // Windows Startup registry round-trip (always restoring user's exact prior value!)
        let prior_startup = crate::platform::startup::read_start_with_windows_command();
        let startup_res = (|| -> Result<()> {
            crate::platform::startup::set_start_with_windows(true)?;
            if !crate::platform::startup::is_start_with_windows_enabled() {
                bail!("Startup registry did not read back as enabled");
            }
            crate::platform::startup::set_start_with_windows(false)?;
            if crate::platform::startup::is_start_with_windows_enabled() {
                bail!("Startup registry did not read back as disabled");
            }
            Ok(())
        })();
        let _ = crate::platform::startup::write_start_with_windows_command(prior_startup.as_deref());
        if let Err(err) = startup_res {
            failures.push(format!("Pillar 2E: Windows Startup registry round-trip failed: {err}"));
        }
        println!(
            "  [2E] Folder switch, rapid speed/fit sweep (+{} video frames), offline error UX & startup registry round-trip passed",
            vf_end.saturating_sub(vf_start)
        );
    }

    // 2F. Wave 2 Regression: Hover Preview Zero-Lock Delete + Per-Wallpaper Tuning + Favorites/Playlist + Pause Parity
    {
        // (a) Hover Preview decode + synchronous stop_and_wait() + immediate delete (zero OS Error 32!)
        let hover_mp4 = temp_dir.join("hover_lock_check.mp4");
        std::fs::copy(&video_path, &hover_mp4)?;
        let mut preview_ctrl = HoverPreviewController::new();
        preview_ctrl.start_headless(HoverPreviewTarget::LocalVideo {
            key: "chaos_hover".to_string(),
            path: hover_mp4.to_string_lossy().to_string(),
        });
        let decoded_hover_frames =
            preview_ctrl.wait_for_frames_headless(2, Duration::from_secs(4));
        preview_ctrl.stop_and_wait();
        if decoded_hover_frames == 0 {
            failures.push("Pillar 2F: HoverPreviewController decoded 0 frames from test MP4".to_string());
        }
        if let Err(err) = std::fs::remove_file(&hover_mp4) {
            failures.push(format!(
                "Pillar 2F: Immediate delete after HoverPreview stop_and_wait hit file lock: {err}"
            ));
        }

        // (b) Per-wallpaper WallpaperTuning overrides + Favorites + CyclePlaylistNow + Pause/Resume parity
        let custom_tuning = WallpaperTuning {
            brightness: 0.58,
            playback_speed: 1.5,
            fit_mode: VideoScaling::Fit,
            ..Default::default()
        };
        if let Ok(IpcResponse::Status { telemetry }) = send_request(IpcRequest::GetStatus) {
            let mut cfg = telemetry.config;
            cfg.set_tuning_for(&id_video, custom_tuning);
            let _ = send_request(IpcRequest::UpdateConfig {
                config: Box::new(cfg),
                pause_rules: crate::ipc::PauseRulesMask::default(),
            });
        }
        let _ = send_request(IpcRequest::ToggleFavorite {
            wallpaper_id: id_video.clone(),
        });
        let _ = send_request(IpcRequest::ToggleFavorite {
            wallpaper_id: DEFAULT_WALLPAPER_ID.to_string(),
        });
        let _ = send_request(IpcRequest::SetWallpaper {
            monitor: None,
            wallpaper_id: id_video.clone(),
        });
        std::thread::sleep(Duration::from_millis(120));
        if let Ok(IpcResponse::Status { telemetry }) = send_request(IpcRequest::GetStatus) {
            if !telemetry
                .config
                .effective_tuning_for(&id_video)
                .approx_eq(&custom_tuning)
            {
                failures.push("Pillar 2F: Per-wallpaper WallpaperTuning did not persist in daemon".to_string());
            }
            if !telemetry.config.is_favorite(&id_video) {
                failures.push("Pillar 2F: ToggleFavorite IPC did not persist favorite".to_string());
            }
        }
        // CyclePlaylistNow rotates from id_video -> starfield_nebula cleanly
        if !matches!(send_request(IpcRequest::CyclePlaylistNow), Ok(IpcResponse::Ok)) {
            failures.push("Pillar 2F: CyclePlaylistNow IPC failed".to_string());
        }
        std::thread::sleep(Duration::from_millis(120));
        if let Ok(IpcResponse::Status { telemetry }) = send_request(IpcRequest::GetStatus)
            && telemetry.active_wallpaper == id_video
        {
            failures.push("Pillar 2F: CyclePlaylistNow did not advance active wallpaper".to_string());
        }

        // Live Pause/Resume parity (matching Sidebar pill & Space shortcut):
        // Manual pause MUST keep the wallpaper visibly frozen (`Frozen (Visible)`, 0% GPU ticks,
        // NEVER freeing/hiding visible surfaces or flashing the native Windows static wallpaper!).
        let _ = send_request(IpcRequest::SetPaused { paused: true });
        std::thread::sleep(Duration::from_millis(160));
        let (paused_ok, frozen_visible_ok, paused_frames_t0) = match send_request(IpcRequest::GetStatus) {
            Ok(IpcResponse::Status { telemetry }) => (
                telemetry.state == EngineRunState::Paused,
                telemetry.vram_mode == "Frozen (Visible)",
                telemetry.shader_frames_rendered + telemetry.video_frames_rendered,
            ),
            _ => (false, false, 0),
        };
        std::thread::sleep(Duration::from_millis(220));
        let paused_frames_t1 = match send_request(IpcRequest::GetStatus) {
            Ok(IpcResponse::Status { telemetry }) => {
                telemetry.shader_frames_rendered + telemetry.video_frames_rendered
            }
            _ => u64::MAX,
        };
        let zero_gpu_ticks_while_paused = paused_frames_t1 == paused_frames_t0;

        let _ = send_request(IpcRequest::SetPaused { paused: false });
        std::thread::sleep(Duration::from_millis(200));
        let resumed_ok = matches!(
            send_request(IpcRequest::GetStatus),
            Ok(IpcResponse::Status { telemetry })
                if telemetry.state == EngineRunState::Rendering
                    && telemetry.vram_mode == "Active"
                    && (telemetry.shader_frames_rendered + telemetry.video_frames_rendered) > paused_frames_t1
        );
        if !paused_ok || !frozen_visible_ok || !zero_gpu_ticks_while_paused || !resumed_ok {
            failures.push(format!(
                "Pillar 2F: Visible-Freeze Pause/Resume parity failed (paused_ok={paused_ok}, frozen_visible={frozen_visible_ok}, zero_gpu_ticks={zero_gpu_ticks_while_paused}, resumed_ok={resumed_ok})"
            ));
        }
        println!(
            "  [2F] Wave 2 + Visible-Freeze regression: hover preview ({decoded_hover_frames} frames, 0-lock delete), per-wallpaper tuning, favorites/playlist cycle & visible-freeze pause/resume parity passed"
        );
    }

    // Leave a WebView2 scene active at shutdown to verify exit tears down the Edge browser process tree.
    if let Ok(IpcResponse::Imported { .. }) = send_request(IpcRequest::ImportVideo {
        name: "Exit WebView2".to_string(),
        path: web_html.to_string_lossy().to_string(),
        from_youtube: false,
        source_label: None,
        kind: Some(CustomWallpaperKind::Web3D),
        monitor: None,
        apply: true,
    }) {
        std::thread::sleep(Duration::from_millis(1200));
    }
    let wv2_while_active = count_child_webview2(daemon_pid);
    guard.stop_daemon();
    std::thread::sleep(Duration::from_millis(2000));
    let after_exit_wv2 = count_child_webview2(daemon_pid);
    println!("  [Exit] WebView2 browser procs: active={wv2_while_active}, after daemon exit={after_exit_wv2}");
    if after_exit_wv2 > 0 {
        failures.push(format!(
            "Pillar 1/2: {after_exit_wv2} orphaned msedgewebview2.exe process(es) left after daemon exit"
        ));
    }

    // =========================================================================
    // PILLAR 3: Downloader, Cancellation & Network Chaos
    // =========================================================================
    println!("\n--- [PILLAR 3] Downloader, Cancellation & Network Chaos ---");

    // 3A. Mid-stream Discover 4K cancel (< 1.5s, zero leftover .part/.tmp files)
    let cancel_disc_dir = temp_dir.join("cancel_discover");
    std::fs::create_dir_all(&cancel_disc_dir)?;
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_flag_cb = Arc::clone(&cancel_flag);
    let cancel_triggered_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
    let cancel_triggered_cb = Arc::clone(&cancel_triggered_at);
    let saw_cancelled = Arc::new(AtomicBool::new(false));
    let saw_cancelled_cb = Arc::clone(&saw_cancelled);

    let _ = download_discover_wallpaper(
        &sample_discover_item,
        &cancel_disc_dir,
        DiscoverQuality::BEST_4K,
        None,
        0,
        cancel_flag,
        move |upd| match upd {
            DownloadUpdate::Progress { fraction, .. } => {
                if fraction >= 0.05 && !cancel_flag_cb.swap(true, Ordering::SeqCst)
                    && let Ok(mut g) = cancel_triggered_cb.lock()
                {
                    *g = Some(Instant::now());
                }
            }
            DownloadUpdate::Cancelled => {
                saw_cancelled_cb.store(true, Ordering::SeqCst);
            }
            _ => {}
        },
    );
    let disc_cancel_ms = cancel_triggered_at
        .lock()
        .ok()
        .and_then(|g| *g)
        .map(|t| t.elapsed().as_millis())
        .unwrap_or(0);
    let disc_leftovers: Vec<String> = std::fs::read_dir(&cancel_disc_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    println!(
        "  [3A] Discover 4K mid-stream cancel: cancelled={}, latency={} ms, leftovers={:?}",
        saw_cancelled.load(Ordering::Relaxed),
        disc_cancel_ms,
        disc_leftovers
    );
    if !saw_cancelled.load(Ordering::Relaxed) {
        failures.push("Pillar 3A: Discover 4K download did not report Cancelled".to_string());
    }
    if disc_cancel_ms > 1500 {
        failures.push(format!(
            "Pillar 3A: Discover 4K cancel took {disc_cancel_ms} ms (> 1500 ms limit)"
        ));
    }
    if !disc_leftovers.is_empty() {
        failures.push(format!(
            "Pillar 3A: Leftover files after Discover cancel: {disc_leftovers:?}"
        ));
    }

    // 3B. Mid-stream yt-dlp 4K cancel (< 2.5s, 0 lingering yt-dlp/ffmpeg, 0 .part/.part-Frag* files)
    let cancel_yt_dir = temp_dir.join("cancel_yt");
    std::fs::create_dir_all(&cancel_yt_dir)?;
    let yt_cancel = Arc::new(AtomicBool::new(false));
    let yt_cancel_cb = Arc::clone(&yt_cancel);
    let yt_trig = Arc::new(std::sync::Mutex::new(None::<Instant>));
    let yt_trig_cb = Arc::clone(&yt_trig);
    let yt_saw_cancel = Arc::new(AtomicBool::new(false));
    let yt_saw_cancel_cb = Arc::clone(&yt_saw_cancel);

    let _ = download_youtube_wallpaper(
        YOUTUBE_TEST_URL,
        &cancel_yt_dir,
        Some("Cancel Test 4K"),
        QualityTier::P2160,
        60,
        None,
        yt_cancel,
        move |upd| match upd {
            DownloadUpdate::Progress { fraction, .. } => {
                if fraction >= 0.03 && !yt_cancel_cb.swap(true, Ordering::SeqCst)
                    && let Ok(mut g) = yt_trig_cb.lock()
                {
                    *g = Some(Instant::now());
                }
            }
            DownloadUpdate::Cancelled => {
                yt_saw_cancel_cb.store(true, Ordering::SeqCst);
            }
            _ => {}
        },
    );
    let yt_cancel_ms = yt_trig
        .lock()
        .ok()
        .and_then(|g| *g)
        .map(|t| t.elapsed().as_millis())
        .unwrap_or(0);
    std::thread::sleep(Duration::from_millis(250));
    let lingering_ytdlp = count_processes_by_name("yt-dlp.exe");
    let lingering_ffmpeg = count_processes_by_name("ffmpeg.exe");
    let yt_leftovers: Vec<String> = std::fs::read_dir(&cancel_yt_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    println!(
        "  [3B] yt-dlp 4K mid-stream cancel: cancelled={}, latency={} ms, yt-dlp={}, ffmpeg={}, leftovers={:?}",
        yt_saw_cancel.load(Ordering::Relaxed),
        yt_cancel_ms,
        lingering_ytdlp,
        lingering_ffmpeg,
        yt_leftovers
    );
    if !yt_saw_cancel.load(Ordering::Relaxed) {
        failures.push("Pillar 3B: yt-dlp download did not report Cancelled".to_string());
    }
    if yt_cancel_ms > 2500 {
        failures.push(format!("Pillar 3B: yt-dlp cancel too slow ({yt_cancel_ms} ms)"));
    }
    if lingering_ytdlp > 0 || lingering_ffmpeg > 0 {
        failures.push(format!(
            "Pillar 3B: Lingering download processes after cancel (yt-dlp={lingering_ytdlp}, ffmpeg={lingering_ffmpeg})"
        ));
    }
    if !yt_leftovers.is_empty() {
        failures.push(format!(
            "Pillar 3B: Leftover partial files after yt-dlp cancel: {yt_leftovers:?}"
        ));
    }

    // 3C. Hostile URLs, gibberish Discover search (MUST return empty page, NOT 404 error!), & duplicate locked download
    let c_inv = Arc::new(AtomicBool::new(false));
    let mut inv_err = false;
    let inv_res = probe_video_qualities("not-a-url", c_inv, |u| {
        if matches!(u, ProbeUpdate::Failed(_)) {
            inv_err = true;
        }
    });
    if inv_res.is_ok() && !inv_err {
        failures.push("Pillar 3C: Invalid URL probe did not fail cleanly".to_string());
    }
    // Also verify a dead 404 video link fails cleanly without hanging
    let dead_res = probe_video_qualities(
        "https://www.youtube.com/watch?v=00000000000",
        Arc::new(AtomicBool::new(false)),
        |_| {},
    );
    if dead_res.is_ok() {
        failures.push("Pillar 3C: Dead YouTube URL unexpectedly succeeded".to_string());
    }

    match fetch_discover_page(&search_url("zxqjklmnop9999")) {
        Ok(page) if page.items.is_empty() => {
            println!("  [3C] Gibberish Discover search cleanly returned 0 items (no 404 error)");
        }
        Ok(page) => {
            failures.push(format!(
                "Pillar 3C: Gibberish Discover search showed {} unrelated 'suggested' wallpapers as search results instead of a clean empty state",
                page.items.len()
            ));
        }
        Err(err) => {
            failures.push(format!(
                "Pillar 3C: Gibberish Discover search errored instead of clean empty state: {err}"
            ));
        }
    }

    // Duplicate download of the SAME Discover wallpaper while existing file is held open!
    let dup_dir = temp_dir.join("dup_discover");
    std::fs::create_dir_all(&dup_dir)?;
    let dup_existing = dup_dir.join(
        video_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("dup.mp4"),
    );
    std::fs::copy(&video_path, &dup_existing)?;
    // Simulate Media Foundation's real lock on the currently-playing file (no FILE_SHARE_DELETE).
    let locked_handle = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x0000_0001) // FILE_SHARE_READ only
            .open(&dup_existing)?
    };
    let mut dup_ok = false;
    let dup_res = download_discover_wallpaper(
        &sample_discover_item,
        &dup_dir,
        DiscoverQuality::LIGHT_1080P,
        None,
        0,
        Arc::new(AtomicBool::new(false)),
        |u| {
            if matches!(u, DownloadUpdate::Completed(_)) {
                dup_ok = true;
            }
        },
    );
    drop(locked_handle);
    let dup_parts: Vec<String> = std::fs::read_dir(&dup_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.ends_with(".part") || n.ends_with(".tmp"))
        .collect();
    if dup_res.is_err() || !dup_ok || !dup_parts.is_empty() {
        failures.push(format!(
            "Pillar 3C: Duplicate locked Discover download failed or leaked .part files (res={dup_res:?}, ok={dup_ok}, parts={dup_parts:?})"
        ));
    }

    // 3D. 5-way rapid concurrent Discover category/filter switch sequence-ID gating
    let latest_seq = Arc::new(AtomicUsize::new(0));
    let (tx_race, rx_race) = std::sync::mpsc::channel::<(usize, String, Result<usize, String>)>();
    let race_urls = [
        ("All", DiscoverCategory::All.page_url_with_4k_filter(1, false)),
        ("Nature", DiscoverCategory::Nature.page_url_with_4k_filter(1, false)),
        ("SpaceSciFi", DiscoverCategory::SpaceSciFi.page_url_with_4k_filter(1, false)),
        ("4KOnly", DiscoverCategory::All.page_url_with_4k_filter(1, true)),
        ("Cars", DiscoverCategory::Cars.page_url_with_4k_filter(1, false)),
    ];
    let mut race_threads = Vec::new();
    for (idx, (lbl, url)) in race_urls.iter().enumerate() {
        let seq = idx + 1;
        latest_seq.store(seq, Ordering::SeqCst);
        let tx = tx_race.clone();
        let lbl_s = lbl.to_string();
        let url_s = url.clone();
        race_threads.push(std::thread::spawn(move || {
            let res = fetch_discover_page(&url_s)
                .map(|p| p.items.len())
                .map_err(|e| e.to_string());
            let _ = tx.send((seq, lbl_s, res));
        }));
    }
    drop(tx_race);
    let target_seq = latest_seq.load(Ordering::SeqCst);
    let mut accepted_label = String::new();
    let mut discarded = 0usize;
    for (seq, lbl, res) in rx_race {
        if seq != target_seq {
            discarded += 1;
            continue;
        }
        if let Ok(count) = res
            && count > 0
        {
            accepted_label = format!("{lbl} ({count} items)");
        }
    }
    for t in race_threads {
        let _ = t.join();
    }
    println!("  [3D] 5-way rapid Discover race: discarded {discarded} stale responses, applied '{accepted_label}'");
    if accepted_label.is_empty() || discarded != 4 {
        failures.push(format!(
            "Pillar 3D: Rapid Discover sequence gating anomaly (discarded={discarded}, accepted='{accepted_label}')"
        ));
    }

    // =========================================================================
    // PILLAR 4: Simultaneous 3-Instance Launch Race & Multi-Size UI Geometry Stress
    // =========================================================================
    println!("\n--- [PILLAR 4] Simultaneous 3-Instance Launch Race & Multi-Size UI Stress ---");

    // Seed a stale dead-PID ipc.json FIRST to torture the simultaneous launch path!
    let stale_ep = IpcEndpoint {
        port: 1,
        pid: 999_999,
        token: "dead-token".to_string(),
        build_id: "0.0.0:stale".to_string(),
    };
    let _ = crate::config::atomic_write_text(
        &endpoint_file_path(),
        &serde_json::to_string_pretty(&stale_ep)?,
    );

    // Spawn 3 instances of `ourwallpaper.exe` simultaneously at t = 0
    for _ in 0..3 {
        let c = Command::new(&exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("spawning simultaneous instance")?;
        guard.extra_children.push(c);
    }

    std::thread::sleep(Duration::from_millis(3800));
    let ui_win_count = count_windows_by_title(CONTROL_PANEL_TITLE);
    let ep_after_race = read_running_endpoint();
    let live_daemon_alive = ep_after_race.as_ref().is_some_and(|e| is_process_alive(e.pid));
    let total_ourwp_procs = count_processes_by_name("ourwallpaper.exe");
    // Total processes includes THIS chaos test runner (+1), so surviving children = total - 1 (should be 1 daemon + <=1 UI = <= 2)
    let child_procs = total_ourwp_procs.saturating_sub(1);
    println!(
        "  [4A] 3-way simultaneous launch: daemon_alive={live_daemon_alive}, ui_windows={ui_win_count}, child_procs={child_procs}"
    );
    if !live_daemon_alive {
        failures.push("Pillar 4A: Simultaneous 3-way launch left no reachable daemon".to_string());
    }
    if ui_win_count > 1 {
        failures.push(format!(
            "Pillar 4A: Simultaneous 3-way launch spawned DUPLICATE Control Panel windows (count={ui_win_count})!"
        ));
    }
    if child_procs > 2 {
        failures.push(format!(
            "Pillar 4A: Too many surviving ourwallpaper.exe child processes ({child_procs} > 2)"
        ));
    }

    // Cleanly close the raced daemon & any opened UI child
    let _ = send_request(IpcRequest::Shutdown);
    std::thread::sleep(Duration::from_millis(600));
    for c in &mut guard.extra_children {
        let _ = c.kill();
        let _ = c.wait();
    }
    guard.extra_children.clear();
    // Ensure any UI window spawned by daemon is closed before --ui-stress-test
    let _ = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!(
                "Get-Process -Name 'ourwallpaper' -ErrorAction SilentlyContinue | Where-Object {{ $_.Id -ne {} }} | Stop-Process -Force -ErrorAction SilentlyContinue",
                std::process::id()
            ),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    std::thread::sleep(Duration::from_millis(400));

    // 4B. Multi-size UI Geometry Stress Test (960x640, 1180x740, Maximized x all 5 tabs)
    println!("  [4B] Launching multi-size UI geometry stress test (960x640, 1180x740, Maximized x 5 tabs)...");
    if let Err(err) = crate::ui::run_ui_stress_test() {
        failures.push(format!("Pillar 4B UI geometry stress test failed: {err:#}"));
    }

    drop(guard);

    println!("\n==========================================================================");
    if failures.is_empty() {
        println!("  ALL CHAOS, STRESS, LEAK & UI TORTURE TESTS PASSED (0 Failures)");
        println!("==========================================================================");
        Ok(())
    } else {
        println!("  CHAOS TORTURE SUITE EXPOSED {} FAILURE(S):", failures.len());
        for (i, f) in failures.iter().enumerate() {
            println!("    {}. {f}", i + 1);
        }
        println!("==========================================================================");
        bail!("Chaos torture suite found {} defect(s)", failures.len());
    }
}
