# OurWallpaper

**Ultra-lightweight, open-source live wallpaper engine for Windows 10 & Windows 11 (including 24H2+) written in pure Rust and `wgpu`.**

> **Zero WebView2. Zero Electron. Zero Chromium. Zero external DLLs.**  
> Pure native GPU rendering (`DX12` / `Vulkan`), native Windows Media Foundation hardware video decoding (up to **4K 60 FPS** via RGB32 & BT.709 NV12), built-in YouTube URL wallpaper importing, and an on-demand dark obsidian Control Panel that exits completely when closed.

---

## Highlights

- **Bulletproof Windows 10 & Windows 11 24H2+ Desktop Attachment:** Automatically detects whether Explorer uses the **Windows 11 24H2+ Raised Desktop** (`SHELLDLL_DefView` inside `Progman` with child `WorkerW`) or the **Classic Win10/Win11 `WorkerW`** hierarchy, keeping wallpapers strictly behind desktop icons, invisible to Alt+Tab/Taskbar, immune to `Win + D`, and cleanly restored on exit or panic.
- **Single-Binary Dual-Mode Architecture (`ourwallpaper.exe`):**
  - **Daemon Mode (`--daemon` / default):** Runs headlessly behind your desktop with a lightweight Win32 message loop, system tray icon, local TCP IPC, and single-instance Windows Named Mutex.
  - **Control Panel Mode (`--ui`):** Spawned on demand from the tray icon (or by re-launching `ourwallpaper.exe`). Closing the window terminates the UI process completely so background RAM returns to bare daemon levels.
- **5 Built-In 60+ FPS Showcase Wallpapers with Real GPU Previews:** Embedded directly in the binary with click-to-apply cards and async offscreen `240×135` `wgpu` snapshot previews.
- **Two-Step YouTube URL Wallpaper Importer (480p → 4K 60 FPS):** Paste any YouTube link in **Add Wallpaper**, inspect available resolutions (`480p`, `720p`, `1080p`, `2K`, `4K`) and frame rates (`30 FPS` / `60 FPS`), edit the custom display name, and click **Download & Apply** with live MB progress, instant cancel, automatic post-download playback verification, and real first-frame video thumbnails.
- **Native Hardware-Accelerated Video Engine (`RGB32` + `NV12` BT.709):** Plays `.mp4`, `.mkv`, `.webm`, and `.mov` (H.264, VP9, AV1) natively through **Windows Media Foundation** (`IMFSourceReader`), supporting `Fill / Crop`, `Fit`, and `Stretch` aspect scaling and seamless looping.
- **Smart Fullscreen / Game Pause & Automatic VRAM Release:** Polls `SHQueryUserNotificationState` and multi-monitor window geometry every 250ms to detect exclusive D3D games, borderless fullscreen games, fullscreen video players (YouTube/Chrome/Edge/Firefox/VLC), and maximized apps. Automatically halts rendering (**0% GPU**) and frees heavy VRAM buffers while paused, resuming in ~3–4 ms.
- **Configurable Wallpaper Storage Folder & Per-Monitor Multi-Display Support:** Choose any folder for saved wallpapers and run independent wallpapers per monitor or span a single continuous canvas across negative/mixed-DPI virtual desktop layouts.

---

## Resource Usage Comparison

| Metric | **OurWallpaper (Rust / wgpu)** | Wallpaper Engine | Lively Wallpaper |
| :--- | :---: | :---: | :---: |
| **Runtime Stack** | Pure Rust + `wgpu` (DX12 / Vulkan) | C++ / DirectX + CEF (for web) | .NET / WinUI + WebView2 / mpv |
| **Daemon RAM (Active)** | **~16–33 MB** working set *(dual-monitor verified)* | ~60–180 MB | ~150–400+ MB |
| **Daemon RAM (Paused)** | **< 1 MB** working set *(VRAM freed)* | ~40–90 MB | ~120–250 MB |
| **GPU Usage When Gaming** | **0.0%** (render loop halted + VRAM freed) | ~0% (paused) | ~0–2% (paused) |
| **Resume Latency** | **~3–4 ms** | ~50–200 ms | ~100–500 ms |
| **Binary Footprint** | **Single portable `.exe`** (no installer/DLLs) | ~400 MB+ installed | ~300 MB+ installed |
| **Win11 24H2+ Raised Desktop** | Native auto-detection | Supported | Supported |
| **License** | **MIT (Open Source)** | Proprietary (Paid) | GPL-3.0 |

---

## Built-In Showcase Wallpapers

| ID | Name | Description |
| :--- | :--- | :--- |
| `aurora_veil` | **Aurora Veil** | Volumetric northern lights curtains over a starlit arctic sky and glacial reflection |
| `neon_plasma` | **Neon Plasma** | Liquid violet/cyan iridescence driven by recursive organic domain warping |
| `cyber_horizon` | **Cyber Horizon** | Synthwave perspective grid with segmented retro sunset |
| `starfield_nebula` | **Starfield Nebula** | 4-layer parallax cosmic starfield drifting through volumetric nebula dust |
| `reactive_ripples` | **Reactive Ripples** | Minimalist obsidian brushed-metallic fluid responding to desktop cursor waves |

---

## Building & Verifying from Source

### Prerequisites
- Windows 10 or Windows 11 (x64)
- [Rust toolchain](https://rustup.rs/) (MSVC target, Rust 1.85+ / Edition 2024)

### Commands
```powershell
# Run unit tests (NV12 BT.709 conversion, WGSL shaders, GPU thumbnails, YouTube parser, config)
cargo test

# Build optimized single-file release executable (LTO + stripped)
cargo build --release

# Automated desktop attachment, rendering & VRAM pause/resume verification
.\target\release\ourwallpaper.exe --smoke-test

# Automated Control Panel window visibility & async thumbnail verification
.\target\release\ourwallpaper.exe --ui-smoke-test

# Automated 480p -> 4K 60fps YouTube download + Media Foundation decode check (cleans up temp files)
.\target\release\ourwallpaper.exe --test-youtube-qualities "https://www.youtube.com/watch?v=7fmW9faGDDI"
```

---

## Usage & Data Paths
- **Double-click `ourwallpaper.exe`** to launch the background daemon with `Aurora Veil`.
- **Click the System Tray icon** (or re-launch `ourwallpaper.exe`) to open the Control Panel (`960×640`). Click any wallpaper card to apply it immediately.
- **Configuration:** `%APPDATA%\OurWallpaper\config.toml`
- **Default Wallpaper Folder:** `%APPDATA%\OurWallpaper\wallpapers\` *(customizable in **Performance & Rules**)*
- **Diagnostic Log:** `%APPDATA%\OurWallpaper\ourwallpaper.log`

---

## License

Released under the [MIT License](LICENSE).
