mod automation;
mod chaos_test;
mod config;
mod daemon;
mod engine;
mod ipc;
mod logging;
mod monitor;
mod platform;
mod smoke_test;
mod tray;
mod ui;
mod ui_studio;

use anyhow::Result;
use platform::single_instance::{InstanceCheck, SingleInstanceGuard};
use platform::win32_desktop::{
    block_overlay_injection,
    request_studio_activation, cleanup_desktop_and_restore_wallpaper, detach_console_if_owned,
    enable_dpi_awareness, install_safety_hooks, is_process_alive,
};

fn print_usage() {
    println!(
        "OurWallpaper v{} — Ultra-Light GPU Live Wallpaper Engine for Windows\n\
         \n\
         USAGE:\n\
           ourwallpaper.exe                              Start daemon (or open Control Panel if already running)\n\
           ourwallpaper.exe --daemon                     Run background wallpaper daemon explicitly\n\
           ourwallpaper.exe --ui                         Open on-demand Control Panel UI\n\
           ourwallpaper.exe --debug                      Enable verbose debug logging\n\
           ourwallpaper.exe --smoke-test                 Run automated desktop attachment, GPU render & VRAM check\n\
           ourwallpaper.exe --hud-status                 Print the current desktop HUD and schedule status\n\
           ourwallpaper.exe --ui-smoke-test              Launch Control Panel for 2s & verify Win32 window & layout\n\
           ourwallpaper.exe --ui-stress-test             Run multi-viewport (960x640, 1180x740, Maximized) UI stress test\n\
           ourwallpaper.exe --e2e-live-test [URL]        Full live E2E test: daemon + 2K 60fps video + shader + UI\n\
           ourwallpaper.exe --probe-url URL              Probe available resolutions & FPS for a video URL\n\
           ourwallpaper.exe --test-youtube-qualities URL Test 480p->4K 60fps download & decode with cleanup\n\
           ourwallpaper.exe --test-steam-workshop URL    Probe & download a Steam Workshop video with cleanup\n\
           ourwallpaper.exe --test-discover              Verify live Discover 4K catalog, thumbnails & MP4 decode\n\
           ourwallpaper.exe --font-licenses              Show desktop clock font licenses\n\
           ourwallpaper.exe --version                    Print version information\n\
           ourwallpaper.exe --help                       Show this help message",
        env!("CARGO_PKG_VERSION")
    );
}

fn install_ui_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log::error!("Studio panic (PID={}): {info}\n{}", std::process::id(),
            std::backtrace::Backtrace::force_capture());
        prev(info);
    }));
}

fn run_logged_daemon() -> Result<()> {
    let result = daemon::run_daemon();
    if let Err(err) = &result {
        log::error!("Daemon startup/runtime failure: {err:#}\n{}",
            std::backtrace::Backtrace::force_capture());
    }
    result
}

fn main() -> Result<()> {
    block_overlay_injection();
    enable_dpi_awareness();
    // Clean up any leftover `ourwallpaper.exe.old` from a prior built-in self-update.
    engine::updater::cleanup_stale_old_binary();

    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return Ok(());
    }
    if args.iter().any(|a| a == "--font-licenses") {
        println!("{}\n{}", include_str!("../assets/fonts/Orbitron-OFL.txt"),
            include_str!("../assets/fonts/Outfit-OFL.txt"));
        return Ok(());
    }

    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("ourwallpaper {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    if args.iter().any(|a| a == "--hud-status") {
        let ipc::IpcResponse::Status { telemetry: t } = ipc::send_request(ipc::IpcRequest::GetHudStatus)? else {
            anyhow::bail!("The running daemon does not support HUD diagnostics");
        };
        println!("{:?} · {} displays · {} covered", t.state, t.monitors.len(), t.paused_monitors.len());
        println!("{}", t.schedule_status);
        println!("{}", t.hud_text.as_deref().unwrap_or("HUD inactive or warming up"));
        return Ok(());
    }

    let debug_logs = args.iter().any(|a| a == "--debug");

    // Automated desktop engine smoke test (keeps console stdout/stderr intact).
    if args.iter().any(|a| a == "--smoke-test") {
        logging::init(true, debug_logs);
        install_safety_hooks();
        let res = smoke_test::run_smoke_test();
        if res.is_err() {
            cleanup_desktop_and_restore_wallpaper();
        }
        return res;
    }

    // Automated Control Panel UI window visibility smoke test.
    if args.iter().any(|a| a == "--ui-smoke-test") {
        logging::init(true, debug_logs);
        install_ui_panic_hook();
        return ui::run_ui_smoke_test();
    }

    // Automated multi-size (960x640, 1180x740, Maximized) x 5-tab UI geometry stress test.
    if args.iter().any(|a| a == "--ui-stress-test") {
        logging::init(true, debug_logs);
        install_ui_panic_hook();
        return ui::run_ui_stress_test();
    }

    // Adversarial Round 2 chaos, leak soak, fuzzing, cancellation, race & UI torture suite.
    if args.iter().any(|a| a == "--chaos-test") {
        logging::init(true, debug_logs);
        install_safety_hooks();
        let res = chaos_test::run_chaos_torture_suite();
        if res.is_err() {
            cleanup_desktop_and_restore_wallpaper();
        }
        return res;
    }

    // Full live end-to-end integration test (live daemon + 2K 60fps video + shader switch + UI check).
    if let Some(pos) = args.iter().position(|a| a == "--e2e-live-test") {
        logging::init(true, debug_logs);
        let url = args
            .get(pos + 1)
            .filter(|s| !s.starts_with('-'))
            .map(String::as_str)
            .unwrap_or("https://www.youtube.com/watch?v=7fmW9faGDDI");
        return smoke_test::run_e2e_live_test(url);
    }

    // Automated multi-quality YouTube download + Media Foundation decode test (480p -> 4K 60fps) with cleanup.
    if let Some(pos) = args.iter().position(|a| a == "--test-youtube-qualities") {
        let Some(url) = args.get(pos + 1).filter(|s| !s.starts_with('-')) else {
            anyhow::bail!("--test-youtube-qualities requires a video URL argument");
        };
        logging::init(true, debug_logs);
        return engine::youtube::run_all_qualities_decode_test(url);
    }

    // Automated live Discover 4K catalog, thumbnail & MP4 Media Foundation decode verification with cleanup.
    if args.iter().any(|a| a == "--test-discover") {
        logging::init(true, debug_logs);
        return engine::discover::run_discover_live_test();
    }

    // Automated Steam Workshop probe, 2-tier download/extraction, and Media Foundation decode test with cleanup.
    if let Some(pos) = args.iter().position(|a| a == "--test-steam-workshop") {
        let Some(url) = args.get(pos + 1).filter(|s| !s.starts_with('-')) else {
            anyhow::bail!("--test-steam-workshop requires a Steam Workshop URL argument");
        };
        logging::init(true, debug_logs);
        return engine::steam_workshop::run_steam_workshop_live_test(url);
    }

    // CLI helper to verify video quality/FPS metadata discovery cleanly without hanging.
    if let Some(pos) = args.iter().position(|a| a == "--probe-url") {
        let Some(url) = args.get(pos + 1).filter(|s| !s.starts_with('-')) else {
            anyhow::bail!("--probe-url requires a video URL argument");
        };
        logging::init(true, debug_logs);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let t0 = std::time::Instant::now();
        let mut probed: Option<engine::youtube::VideoProbeInfo> = None;
        engine::youtube::probe_video_qualities(url, cancel, |upd| match upd {
            engine::youtube::ProbeUpdate::Status(s) => println!("  [status] {s}"),
            engine::youtube::ProbeUpdate::Progress { fraction, message } => {
                println!("  [{:>3}%] {message}", (fraction * 100.0).round() as u32);
            }
            engine::youtube::ProbeUpdate::Ready(info) => {
                probed = Some(*info);
            }
            engine::youtube::ProbeUpdate::Cancelled => println!("  [cancelled]"),
            engine::youtube::ProbeUpdate::Failed(e) => eprintln!("  [error] {e}"),
        })?;
        if let Some(info) = probed {
            if let Some(ref ws) = info.steam_workshop {
                println!(
                    "Probed Steam Workshop '{}' in {:.2}s | {}",
                    info.title,
                    t0.elapsed().as_secs_f64(),
                    ws.badge_label()
                );
            } else {
                println!(
                    "Probed '{}' in {:.2}s | Default: {} @ {} FPS",
                    info.title,
                    t0.elapsed().as_secs_f64(),
                    info.default_tier.label(),
                    info.default_fps
                );
                for t in info.tiers {
                    println!(
                        "  - {:<5}: available={}, 60fps={}",
                        t.tier.label(),
                        t.available,
                        t.has_60fps
                    );
                }
            }
        }
        return Ok(());
    }

    // On-demand Control Panel UI mode (`--ui`): terminates completely on close so daemon RAM stays minimal.
    // Always initialize file logger + panic hook BEFORE launching eframe so any startup issue is logged.
    if args.iter().any(|a| a == "--ui") {
        let detached = detach_console_if_owned();
        logging::init_with_file(!detached, debug_logs, "ourwallpaper-ui.log");
        install_ui_panic_hook();
        let res = ui::run_control_panel();
        if let Err(ref err) = res {
            log::error!("Studio startup/runtime failure (PID={}): {err:#}\n{}",
                std::process::id(), std::backtrace::Backtrace::force_capture());
        }
        return res;
    }

    // Default / `--daemon` mode:
    // Detach auto-created console window when double-clicked from Explorer or launched at Windows login,
    // clearing PEB standard handles so child spawns never hit ERROR_NOT_SUPPORTED (os error 50).
    let explicit_daemon = args.iter().any(|a| a == "--daemon");
    let detached = detach_console_if_owned();
    logging::init(!detached, debug_logs);

    match SingleInstanceGuard::acquire()? {
        InstanceCheck::AlreadyRunning => {
            // Check build_id handshake: only treat ipc.json as an outdated live daemon if its PID
            // is actually still alive (prevents a stale crashed ipc.json from delaying fresh launches).
            let my_build = ipc::current_build_id();
            let running_stale = ipc::read_running_endpoint().is_some_and(|ep| {
                !ep.build_id.is_empty() && ep.build_id != my_build && is_process_alive(ep.pid)
            });

            if running_stale {
                log::info!("Detected outdated background daemon; replacing with newer build...");
                let _ = ipc::send_request(ipc::IpcRequest::Shutdown);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while std::time::Instant::now() < deadline {
                    std::thread::sleep(std::time::Duration::from_millis(120));
                    if let Ok(InstanceCheck::Primary(_new_guard)) = SingleInstanceGuard::acquire() {
                        install_safety_hooks();
                        let res = run_logged_daemon();
                        cleanup_desktop_and_restore_wallpaper();
                        return res;
                    }
                }
                log::warn!("Timed out waiting for outdated daemon to exit; aborting duplicate launch");
                return Ok(());
            }

            // Explicit `--daemon` launches (Windows startup, auto-updater, UI autostart) must remain
            // silent and never pop open the Control Panel when the same build is already running.
            if explicit_daemon {
                log::debug!("OurWallpaper daemon already running; ignoring duplicate --daemon launch");
                return Ok(());
            }

            // Wait briefly for either an existing Control Panel window OR a freshly launched primary
            // daemon finishing its DX12/IPC startup so simultaneous double-clicks never race.
            let ipc_deadline =
                std::time::Instant::now() + std::time::Duration::from_millis(1800);
            let mut ipc_ok = false;
            loop {
                if request_studio_activation(ui::CONTROL_PANEL_TITLE) {
                    return Ok(());
                }
                if matches!(
                    ipc::send_request(ipc::IpcRequest::OpenUi),
                    Ok(ipc::IpcResponse::Ok)
                ) {
                    ipc_ok = true;
                    break;
                }
                if std::time::Instant::now() >= ipc_deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(120));
            }
            if !ipc_ok && !request_studio_activation(ui::CONTROL_PANEL_TITLE) {
                daemon::open_studio_without_ipc().inspect_err(|err| {
                    log::error!("Fallback Studio startup failed: {err:#}");
                })?;
            }
            Ok(())
        }
        InstanceCheck::Primary(_guard) => {
            install_safety_hooks();
            let res = run_logged_daemon();
            cleanup_desktop_and_restore_wallpaper();
            res
        }
    }
}
