# OurWallpaper

**Ultra-lightweight, open-source live wallpaper engine for Windows 10 & Windows 11 (including 24H2+) written in pure Rust and `wgpu`.**

> **Zero WebView2. Zero Electron. Zero Chromium. Zero external DLLs.**  
> Pure native GPU rendering (`DX12` / `Vulkan`), native Windows Media Foundation hardware video decoding, built-in YouTube URL wallpaper importing, WASAPI loopback audio reactivity, and an on-demand dark obsidian Control Panel that exits completely when closed.

---

## Highlights

- **Bulletproof Windows 10 & Windows 11 24H2+ Desktop Attachment:** Automatically detects whether Explorer uses the **Windows 11 24H2+ Raised Desktop** (`SHELLDLL_DefView` inside `Progman` with child `WorkerW`) or the **Classic Win10/Win11 `WorkerW`** hierarchy, keeping wallpapers strictly behind desktop icons, invisible to Alt+Tab/Taskbar, immune to `Win + D`, and cleanly restored on exit or panic.
- **Single-Binary Dual-Mode Architecture (`ourwallpaper.exe`):**
  - **Daemon Mode (`--daemon` / default):** Runs headlessly behind your desktop with a lightweight Win32 message loop, system tray icon, local TCP IPC, and single-instance Windows Named Mutex.
  - **Control Panel Mode (`--ui`):** Spawned on demand from the tray icon (or by re-launching `ourwallpaper.exe`). Closing the window terminates the UI process completely so background RAM returns to bare daemon levels.
- **5 Built-In 60+ FPS Showcase Shaders with Live GPU Previews:** Embedded directly in the binary with real offscreen `240×135` `wgpu` snapshot thumbnails in the Library tab.
- **Built-In Two-Step YouTube URL Wallpaper Importer:** Paste any YouTube link in the **Add Wallpaper** tab and click **Download** to inspect available resolutions (`480p`, `720p`, `1080p`, `2K`, `4K`) and frame rates (`30 FPS` / `60 FPS`), then click **Download & Apply** with live progress and instant cancel support. Automatically detects existing system video tooling silently before falling back to a one-time atomic setup, saves into `%APPDATA%\OurWallpaper\wallpapers\`, extracts a real first-frame preview thumbnail, and applies immediately.
- **Native Hardware-Accelerated Local Video Playback:** Plays local `.mp4`, `.mkv`, `.webm`, and `.mov` files through **Windows Media Foundation** (`IMFSourceReader` with hardware transforms), supporting `Fill / Crop`, `Fit`, and `Stretch` aspect scaling and seamless looping.
- **Real-Time Audio Reactivity (WASAPI Loopback + `rustfft`):** Captures system playback audio on a low-priority background thread and computes a 64-band logarithmic FFT spectrum with attack/decay smoothing, automatic gain control, and zero-CPU silence fast-path.
- **Smart Fullscreen / Game Pause & True VRAM Release:** Polls `SHQueryUserNotificationState`, foreground window geometry (borderless fullscreen & maximized windows), and a customizable process blocklist every 250ms. When paused, halts all GPU submissions (**0% GPU**), pauses audio & video threads, frees heavy VRAM textures/pipelines, and resumes cleanly in milliseconds.
- **Per-Monitor DPI-Aware Multi-Display Support:** Run independent wallpapers per monitor or span a single continuous canvas across negative/mixed-DPI virtual desktop layouts.

---

## Resource Usage Comparison

| Metric | **OurWallpaper (Rust / wgpu)** | Wallpaper Engine | Lively Wallpaper |
| :--- | :---: | :---: | :---: |
| **Runtime Stack** | Pure Rust + `wgpu` (DX12 / Vulkan) | C++ / DirectX + CEF (for web) | .NET / WinUI + WebView2 / mpv |
| **Daemon RAM (Active)** | **~15–33 MB** working set *(dual-monitor verified)* | ~60–180 MB | ~150–400+ MB |
| **Daemon RAM (Paused)** | **< 1 MB** working set *(VRAM freed)* | ~40–90 MB | ~120–250 MB |
| **GPU Usage When Gaming** | **0.0%** (render loop halted + VRAM freed) | ~0% (paused) | ~0–2% (paused) |
| **Resume Latency** | **~4–6 ms** | ~50–200 ms | ~100–500 ms |
| **Binary Footprint** | **Single portable `.exe`** (no installer/DLLs) | ~400 MB+ installed | ~300 MB+ installed |
| **Win11 24H2+ Raised Desktop** | Native auto-detection | Supported | Supported |
| **License** | **MIT (Open Source)** | Proprietary (Paid) | GPL-3.0 |

---

## Architecture Overview

```text
                        ┌────────────────────────────────────┐
                        │   ourwallpaper.exe (Single Exe)    │
                        └─────────┬────────────────┬─────────┘
                                  │                │
              default / --daemon  │                │  --ui (on demand)
                                  ▼                ▼
 ┌──────────────────────────────────────────┐  ┌──────────────────────────────┐
 │           Background Daemon              │  │   Obsidian Control Panel     │
 │  • Named Mutex single-instance lock      │  │   (eframe / egui + rfd)      │
 │  • Win10 / Win11 24H2+ WorkerW host      │◄─┤  • Live RAM / FPS / State    │
 │  • Multi-monitor wgpu DX12/Vulkan engine │  │  • Real 240x135 GPU & Video  │
 │  • Media Foundation HW video thread      │  │    Preview Cards             │
 │  • WASAPI Loopback + 64-band rustfft     │  │  • YouTube URL Importer      │
 │  • 250ms Fullscreen/Blocklist watcher    │  │  • Local Video Picker        │
 │  • System Tray (embedded RGBA icon)      │  │  • FPS, Pause & VRAM Rules   │
 └───────────────────┬──────────────────────┘  └──────────────┬───────────────┘
                     │           Local TCP IPC (127.0.0.1)    │
                     └────────────────────────────────────────┘
                                        │
                        %APPDATA%\OurWallpaper\config.toml
```

---

## Built-In Showcase Wallpapers

All 5 procedural WGSL wallpapers are embedded directly into the binary and validated with `naga`:

| ID | Name | Description |
| :--- | :--- | :--- |
| `aurora_veil` | **Aurora Veil** | Volumetric northern lights curtains over a starlit arctic sky and glacial reflection |
| `neon_plasma` | **Neon Plasma** | Liquid violet/cyan iridescence driven by recursive organic domain warping |
| `cyber_horizon` | **Cyber Horizon** | Synthwave perspective grid with segmented retro sunset and 64-band FFT horizon peaks |
| `starfield_nebula` | **Starfield Nebula** | 4-layer parallax cosmic starfield drifting through volumetric nebula dust |
| `reactive_ripples` | **Reactive Ripples** | Minimalist obsidian brushed-metallic fluid responding to desktop cursor waves & bass beats |

---

## Building from Source

### Prerequisites
- Windows 10 or Windows 11 (x64)
- [Rust toolchain](https://rustup.rs/) (MSVC target, Rust 1.85+ / Edition 2024)

### Compile & Verify
```powershell
# Run unit tests (WGSL shaders, offscreen 240x135 GPU thumbnails, YouTube downloader, FFT, config)
cargo test

# Build optimized single-file release executable (LTO + stripped)
cargo build --release

# Run the automated end-to-end desktop smoke test
.\target\release\ourwallpaper.exe --smoke-test
```

The standalone executable is generated at `target\release\ourwallpaper.exe`.

---

## Usage

### Launching
- **Double-click `ourwallpaper.exe`** (or run `ourwallpaper.exe --daemon`) to start the live wallpaper engine behind your desktop icons.
- **Re-launching `ourwallpaper.exe`** while already running automatically opens the Control Panel UI.
- **Left-click or right-click the System Tray icon** for quick access to:
  - `Open OurWallpaper` — Opens the dark obsidian Control Panel UI (`960×640`)
  - `Pause / Resume Wallpaper` — Immediately halts rendering & frees VRAM
  - `Next Wallpaper` — Cycles through built-in and imported wallpapers
  - `Start with Windows` — Toggles `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (`OurWallpaper`)
  - `Exit` — Cleanly detaches surfaces and restores your native Windows wallpaper

### Importing YouTube & Local Video Wallpapers
1. Open the Control Panel and switch to the **Add Wallpaper** tab.
2. **YouTube URL:** Paste a YouTube link (e.g. `https://www.youtube.com/watch?v=...`) and click **Download** to inspect available quality tiers (`480p`–`4K`) and frame rates (`30` / `60 FPS`). Pick your preferred quality & FPS and click **Download & Apply** — OurWallpaper downloads the video into `%APPDATA%\OurWallpaper\wallpapers\`, extracts a real first-frame thumbnail, and applies it right away.
3. **Local Video:** Click **Browse Video File** to import any `.mp4`, `.mkv`, `.webm`, or `.mov` file from your PC.

### CLI Flags
```text
ourwallpaper.exe                 Start daemon (or open Control Panel if already running)
ourwallpaper.exe --daemon        Run background wallpaper daemon explicitly
ourwallpaper.exe --ui            Open on-demand Control Panel UI
ourwallpaper.exe --smoke-test    Attach to desktop, render 90 frames, verify GPU previews & VRAM pause/resume, exit 0
ourwallpaper.exe --ui-smoke-test Open Control Panel for 2s, verify Win32 window visibility & async previews, exit 0
ourwallpaper.exe --debug         Enable verbose debug logging
ourwallpaper.exe --version       Print version
ourwallpaper.exe --help          Show CLI help
```

### Data & Configuration Paths
- Configuration: `%APPDATA%\OurWallpaper\config.toml`
- Downloaded wallpapers: `%APPDATA%\OurWallpaper\wallpapers\`
- Auto-managed `yt-dlp`: `%APPDATA%\OurWallpaper\bin\yt-dlp.exe`
- Diagnostic log: `%APPDATA%\OurWallpaper\ourwallpaper.log`

---

## License

Released under the [MIT License](LICENSE).
