# OurWallpaper

**Ultra-lightweight, open-source live wallpaper engine for Windows 10 & Windows 11 (including 24H2+) written in pure Rust and `wgpu`.**

> **Zero Electron. Zero Chromium bundle. Zero external DLLs.**  
> Pure native GPU rendering (`DX12` / `Vulkan`), **native `wgpu` 3D `.glb`/`.gltf` & 2.5D/3D Parallax engine**, on-demand Windows 11 **WebView2 3D WebGL / Three.js** support (auto-suspended at 0% GPU on fullscreen games), native Windows Media Foundation hardware video decoding with **zero-overhead GPU NV12 BT.709 conversion & wall-clock PTS sync** (locked `1.00x` up to **4K 60 FPS**), multi-platform Video URL & Steam Workshop 3D/Web/Video importing, live folder sync, and an instant non-blocking 3-Pane Studio Control Panel that exits completely when closed.

---

## Highlights

- **Bulletproof Windows 10 & Windows 11 24H2+ Desktop Attachment:** Automatically detects whether Explorer uses the **Windows 11 24H2+ Raised Desktop** (`SHELLDLL_DefView` inside `Progman` with child `WorkerW`) or the **Classic Win10/Win11 `WorkerW`** hierarchy, keeping wallpapers strictly behind desktop icons, invisible to Alt+Tab/Taskbar, immune to `Win + D`, and cleanly restored on exit or panic.
- **Single-Binary Dual-Mode Architecture (`ourwallpaper.exe`):**
  - **Daemon Mode (`--daemon` / default):** Runs headlessly behind your desktop with a lightweight Win32 message loop, system tray icon, local TCP IPC, and single-instance Windows Named Mutex.
  - **Control Panel Mode (`--ui`):** Spawned on demand from the tray icon (or by re-launching `ourwallpaper.exe`). Closing the window terminates the UI process completely so background RAM returns to bare daemon levels.
- **Built-In Online 4K Wallpaper Browser (`Discover` Tab):** Browse curated **4K & HD live wallpapers** directly inside OurWallpaper across **Trending, Anime, Gaming, Sci-Fi & Cyberpunk, Cars, Nature, and Abstract**, with live online search, `Load More` pagination, fast cached async thumbnails (`%APPDATA%\OurWallpaper\cache\discover`), and **1-click `Download & Apply`** (4-connection parallel HTTP Range download with live `MB` + `MB/s` progress right on the card and instant `INSTALLED` badge detection).
- **Native `wgpu` 3D Model & Showcase Engine (`.glb` / `.gltf` + `Obsidian Crystal`):** Load any `.glb` or `.gltf` 3D model (auto-centered & normalized with directional + dual cyan/indigo rim lighting, `Depth32Float`, ACES tone mapping, live Brightness & Playback Speed, interactive desktop cursor 3D parallax, and offscreen `240×135` GPU previews). Ships with **Obsidian Crystal**, a built-in interactive 3D showcase ready on launch.
- **Interactive 3D WebGL / Three.js Wallpapers (Windows 11 WebView2):** Host local `index.html` or Steam Workshop `Type: Web` Three.js / WebGL 3D scenes inside a borderless child surface strictly behind `SHELLDLL_DefView`, with live desktop mouse forwarding, live Brightness control, clean zero-flicker switching back to `wgpu`, and instant suspension (`0% GPU`) on fullscreen games or battery.
- **5 Built-In 60+ FPS Showcase Shaders + Built-In 3D Showcase with Real GPU Previews:** Embedded directly in the binary with click-to-apply cards and async offscreen `240×135` `wgpu` snapshot previews.
- **Multi-Platform Video URL Importer & 1-Click Local Steam Workshop Scanner:** Paste links from **YouTube, X (Twitter), Instagram, TikTok, Reddit, Vimeo** & more into the always-visible auto-resetting URL bar (with 8× parallel fragment downloads, live `MB/s` + ETA, and 480p–4K 60 FPS quality picker), or click **Scan Local Steam Folders** to discover and import locally subscribed Steam Workshop (`431960` / `4056970`) Video, 3D Web, `.glb`/`.gltf`, and `.pkg` parallax wallpapers in 1 click.
- **Zero-Overhead GPU `NV12` Pipeline & Real-Time Wall-Clock PTS Sync (`1.00x` at 4K 60 FPS):** Plays `.mp4`, `.mkv`, `.webm`, and `.mov` (H.264, VP9, AV1) via **Windows Media Foundation** (`IMFSourceReader`), uploading native `Y` (`R8Unorm`) + `UV` (`Rg8Unorm`) planes directly to the GPU (62.5% less PCIe bandwidth than BGRA) with GPU BT.709 color conversion, pre-allocated reusable buffers, high-resolution waitable timer pacing, and stale-frame catch-up so 2K/4K 60fps always plays at true `1.00x` speed.
- **Live Wallpaper Folder Sync & Safe Delete Confirmation:** Videos downloaded or dropped into your Wallpapers folder automatically appear at the top of **Library** under **My Wallpapers** (newest first) with auto-generated thumbnails, and removed files are pruned automatically. Clicking `×` on any user video card opens an inline **Confirm Delete / Cancel** prompt before removing it from disk.
- **Wallpaper Engine-Style 3-Pane Studio Interface (`1180×740`):** Left Studio navigation sidebar with custom vector icons & collection counts, full-bleed `16:9` gallery cards with bottom gradient scrims, and an always-visible right **Active Wallpaper Inspector** featuring a live preview card, visual mini-monitor selector, and live **Brightness (`30%–100%`)**, **Playback Speed (`0.25×–2.00×`)**, **Fit Mode**, and **Auto-Pause** controls.
- **Smart Fullscreen / Game Pause, Battery Saver & Automatic VRAM Release:** Polls `SHQueryUserNotificationState`, `GetSystemPowerStatus`, and multi-monitor window geometry every 250ms to detect exclusive D3D games, borderless fullscreen games, fullscreen video players (YouTube/Chrome/Edge/Firefox/VLC), maximized apps, and laptop Battery / Windows Power Saver mode. Automatically halts rendering (**0% GPU**) and frees heavy VRAM buffers while paused, resuming in ~3–5 ms.
- **System Tray Quick-Switch Submenu & Explorer Restart Resilience:** Switch directly between user videos and built-in shaders from the system tray's **Switch Wallpaper** submenu, with automatic desktop re-attachment if Windows Explorer restarts or monitors hot-plug.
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
| `obsidian_crystal_3d` | **Obsidian Crystal (3D)** | Interactive native `wgpu` 3D obsidian prism with orbital metallic rings, crystal shards & cursor parallax |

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

# Automated Built-In Discover 4K catalog fetch, thumbnail decode & live MP4 download + decode check
.\target\release\ourwallpaper.exe --test-discover

# Automated 9-tier (480p30 -> 4K60) download + GPU NV12 upload & 1.00x speed check (cleans up temp files)
.\target\release\ourwallpaper.exe --test-youtube-qualities "https://www.youtube.com/watch?v=7fmW9faGDDI"

# Automated Steam Workshop metadata probe & local/direct import check (cleans up temp files)
.\target\release\ourwallpaper.exe --test-steam-workshop "https://steamcommunity.com/sharedfiles/filedetails/?id=3737783343"
```

---

## Usage & Data Paths
- **Double-click `ourwallpaper.exe`** to launch the background daemon with `Aurora Veil`.
- **Click the System Tray icon** (or re-launch `ourwallpaper.exe`) to open the 3-Pane Studio Control Panel (`1180×740`). Click any wallpaper card to apply it immediately.
- **Configuration:** `%APPDATA%\OurWallpaper\config.toml`
- **Default Wallpaper Folder:** `%APPDATA%\OurWallpaper\wallpapers\` *(customizable in **Settings**)*
- **Discover Thumbnail Cache:** `%APPDATA%\OurWallpaper\cache\discover\`
- **Diagnostic Log:** `%APPDATA%\OurWallpaper\ourwallpaper.log`

---

## License

Released under the [MIT License](LICENSE).
