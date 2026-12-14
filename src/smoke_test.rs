use crate::config::AppConfig;
use crate::engine::renderer::Renderer;
use crate::platform::win32_desktop::{
    cleanup_desktop_and_restore_wallpaper, current_process_memory_stats, discover_desktop_host,
    pump_win32_messages, trim_working_set,
};
use anyhow::{Context, Result};
use std::time::{Duration, Instant};

const SMOKE_SHADERTOY_GLSL: &str = r#"
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = fragCoord / iResolution.xy;
    vec3 col = 0.5 + 0.5 * cos(iTime * 1.5 + uv.xyx + vec3(0.0, 2.0, 4.0));
    fragColor = vec4(col, 1.0);
}
"#;

/// Automated end-to-end verification (`lumenwall.exe --smoke-test`):
/// 1. Discovers Windows desktop host (Classic WorkerW vs Windows 11 24H2+ Raised Desktop).
/// 2. Attaches real wgpu surface(s) behind desktop icons.
/// 3. Renders 90 frames on `aurora_veil`, measuring real FPS and RAM usage.
/// 4. Hot-switches shaders (`neon_plasma`, `cyber_horizon`) and verifies live GLSL/Shadertoy transpilation.
/// 5. Simulates a full Pause + True VRAM Release cycle, then Resumes and renders cleanly.
/// 6. Cleanly detaches windows, restores native Windows wallpaper, and exits with status 0.
pub fn run_smoke_test() -> Result<()> {
    println!("============================================================");
    println!("  LumenWall Automated End-to-End Smoke Test");
    println!("============================================================");

    let mut config = AppConfig::default();
    config.fps_cap = 0; // Uncapped during smoke test to measure real rendering throughput cleanly
    config.release_vram_on_pause = true;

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

    let zero_audio = [0.0f32; 64];

    // Trim cold one-time shader compiler pages after initial pipeline creation.
    trim_working_set();

    // Step 3: Render 90 real frames across `aurora_veil`
    let t_start = Instant::now();
    for _ in 0..90 {
        pump_win32_messages();
        renderer.render_frame(&zero_audio, 0.25, 0.18, 0.12, &config)?;
    }
    let elapsed_90 = t_start.elapsed().as_secs_f64();
    let fps_90 = 90.0 / elapsed_90.max(0.001);
    let mem_active = current_process_memory_stats();
    println!(
        "[3/6] Rendered 90 Frames      : aurora_veil in {:.2}s ({:.1} FPS) | RAM: {:.2} MB working set ({:.2} MB private)",
        elapsed_90, fps_90, mem_active.working_set_mb, mem_active.private_mb
    );

    // Step 4: Live shader hot-switching + live Shadertoy GLSL rendering on GPU
    for shader_id in ["neon_plasma", "cyber_horizon", "starfield_nebula", "reactive_ripples"] {
        renderer.apply_wallpaper(None, shader_id, &config)?;
        for _ in 0..10 {
            pump_win32_messages();
            renderer.render_frame(&zero_audio, 0.35, 0.25, 0.15, &config)?;
        }
    }
    let wgsl_bytes = renderer
        .apply_inline_shadertoy(SMOKE_SHADERTOY_GLSL)
        .context("Smoke-test live Shadertoy GLSL compilation failed")?;
    for _ in 0..10 {
        pump_win32_messages();
        renderer.render_frame(&zero_audio, 0.2, 0.2, 0.2, &config)?;
    }
    println!(
        "[4/6] Hot Shader Switching    : Passed all 5 built-in shaders + live Shadertoy GLSL render ({wgsl_bytes} bytes WGSL)"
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
        renderer.render_frame(&zero_audio, 0.1, 0.1, 0.1, &config)?;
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
