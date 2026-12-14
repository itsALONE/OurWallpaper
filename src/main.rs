mod audio;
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

use anyhow::Result;
use platform::single_instance::{InstanceCheck, SingleInstanceGuard};
use platform::win32_desktop::{
    cleanup_desktop_and_restore_wallpaper, detach_console_if_owned, enable_dpi_awareness,
    install_safety_hooks,
};

fn print_usage() {
    println!(
        "OurWallpaper v{} — Ultra-Light GPU Live Wallpaper Engine for Windows\n\
         \n\
         USAGE:\n\
           ourwallpaper.exe                 Start daemon (or open Control Panel if already running)\n\
           ourwallpaper.exe --daemon        Run background wallpaper daemon explicitly\n\
           ourwallpaper.exe --ui            Open on-demand Control Panel UI\n\
           ourwallpaper.exe --smoke-test    Run automated desktop attachment, GPU render & VRAM check\n\
           ourwallpaper.exe --version       Print version information\n\
           ourwallpaper.exe --help          Show this help message",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> Result<()> {
    enable_dpi_awareness();

    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return Ok(());
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("ourwallpaper {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let debug_logs = args.iter().any(|a| a == "--debug");

    // Automated smoke test runs with console stdout/stderr intact.
    if args.iter().any(|a| a == "--smoke-test") {
        logging::init(true, debug_logs);
        install_safety_hooks();
        let res = smoke_test::run_smoke_test();
        if res.is_err() {
            cleanup_desktop_and_restore_wallpaper();
        }
        return res;
    }

    // On-demand Control Panel UI mode (`--ui`): terminates completely on close so daemon RAM stays minimal.
    if args.iter().any(|a| a == "--ui") {
        detach_console_if_owned();
        logging::init(false, debug_logs);
        return ui::run_control_panel();
    }

    // Default / `--daemon` mode:
    // Detach auto-created console window when double-clicked from Explorer or launched at Windows login,
    // while keeping stdout/stderr intact if invoked from an existing terminal.
    detach_console_if_owned();
    logging::init(true, debug_logs);
    install_safety_hooks();

    match SingleInstanceGuard::acquire()? {
        InstanceCheck::AlreadyRunning => {
            // Signal the running daemon to open the Control Panel UI (fallback: launch --ui directly).
            if ipc::send_request(ipc::IpcRequest::OpenUi).is_err() {
                let mut child = None;
                daemon::spawn_ui_process(&mut child);
            }
            Ok(())
        }
        InstanceCheck::Primary(_guard) => {
            let res = daemon::run_daemon();
            cleanup_desktop_and_restore_wallpaper();
            res
        }
    }
}
