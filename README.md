<p align="center">
  <img src="assets/banner.png" alt="OurWallpaper Studio — Ultra-Light Open-Source 4K & 3D Live Wallpaper Engine" width="100%" />
</p>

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
- **Built-In Online 4K Wallpaper Browser (`Discover` Tab):** Browse curated **4K & 1080p live wallpapers** directly inside OurWallpaper across **Trending, Anime, Gaming, Movies & TV, Sci-Fi & Cyberpunk, Cars, Nature, and Abstract**, with crystal-clear **`Download Quality`** controls (**`Best Quality (True 4K)`** vs **`1080p (Light)`**) plus a **`4K Only`** catalog filter toggle, live online search, `Load More` pagination, crisp **`640×360` Lanczos3** cached async thumbnails (`%APPDATA%\OurWallpaper\cache\discover`), 1-click **`Download & Apply`** (4-connection parallel HTTP Range download with live `MB` + `MB/s` progress), and inline `×` delete with confirmation on installed cards.
- **Native `wgpu` 3D Model & Parallax Engine (`.glb` / `.gltf`):** Load any `.glb` or `.gltf` 3D model (auto-centered & normalized with directional + dual cyan/indigo rim lighting, `Depth32Float`, ACES tone mapping, live Brightness & Playback Speed, interactive desktop cursor 3D parallax, and crisp `640×360` offscreen GPU previews).
- **Interactive 3D WebGL / Three.js Wallpapers (Windows 11 WebView2):** Host local `index.html` or Steam Workshop `Type: Web` Three.js / WebGL 3D scenes inside a borderless child surface strictly behind `SHELLDLL_DefView`, with live desktop mouse forwarding, live Brightness control, clean zero-flicker switching back to `wgpu`, and instant suspension (`0% GPU`) on fullscreen games or battery.
- **Minimal Single Built-In Fallback (`Starfield Nebula`):** Keeps the Library ultra-clean and focused on your own videos & 3D scenes, backed by **Starfield Nebula** as the sole lightweight 60+ FPS GPU fallback shader.
- **Honest Ground-Truth Video Specs:** Reads real decoded pixel dimensions (`width × height`), FPS, and file size directly from Windows Media Foundation and displays verified badges (e.g., `TRUE 4K · 3840×2160 · 30 FPS · 54.0 MB`) in the Right Inspector and on installed cards.
- **Multi-Platform Video URL Importer & 1-Click Local Steam Workshop Scanner:** Paste links from **YouTube, X (Twitter), Instagram, TikTok, Reddit, Vimeo** & more into the always-visible auto-resetting URL bar (with 8× parallel fragment downloads, live `MB/s` + ETA, and 480p–4K 60 FPS quality picker), or click **Scan Local Steam Folders** to discover and import locally subscribed Steam Workshop (`431960` / `4056970`) Video, 3D Web, `.glb`/`.gltf`, and `.pkg` parallax wallpapers in 1 click.
- **Zero-Overhead GPU `NV12` Pipeline & Real-Time Wall-Clock PTS Sync (`1.00x` at 4K 60 FPS):** Plays `.mp4`, `.mkv`, `.webm`, and `.mov` (H.264, VP9, AV1) via **Windows Media Foundation** (`IMFSourceReader`), uploading native `Y` (`R8Unorm`) + `UV` (`Rg8Unorm`) planes directly to the GPU (62.5% less PCIe bandwidth than BGRA) with GPU BT.709 color conversion, pre-allocated reusable buffers, high-resolution waitable timer pacing, and stale-frame catch-up so 2K/4K 60fps always plays at true `1.00x` speed.
- **Live Wallpaper Folder Sync & Safe Delete Confirmation:** Videos downloaded or dropped into your Wallpapers folder automatically appear at the top of **Library** under **My Wallpapers** (newest first) with auto-generated thumbnails, and removed files are pruned automatically. Clicking `×` on any user video card opens an inline **Confirm Delete / Cancel** prompt before removing it from disk.
- **Wallpaper Engine-Style 3-Pane Studio Interface (`1180×740`, up to 4 columns maximized):** Native Windows 11 typography, unified flagship icon across executable/taskbar/tray/sidebar, live animated motion previews on hover (`> 350 ms` in `Discover` & `Library`), `Ctrl+K` fuzzy Command Palette, `Space` pause toggle & `Ctrl+1..4`/`Ctrl+F` shortcuts, Favorites & Auto-Cycle Playlists, per-wallpaper saved tuning (`Brightness`, `Playback Speed`, `Fit Mode`), interactive proportional Spatial Monitor Map, global drag-and-drop import, right-click context menus, and Recycle Bin safe deletion.
- **Smart Per-Monitor Fullscreen / Game Pause, 500 ms Debounce & Zero-Flash Visible Freeze:** Polls `SHQueryUserNotificationState`, `GetSystemPowerStatus`, and per-monitor window geometry with a 500 ms confirmation debounce (ignoring transient Shell/Snipping Tool/overlay windows). Pauses only occluded monitors on multi-monitor setups, keeps the last rendered frame visibly frozen (`0% GPU`) during Manual or Battery pause so the static native Windows wallpaper never flashes through, and frees heavy VRAM automatically when 100% occluded by fullscreen games.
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
| **Binary Footprint** | **Single portable ~15 MB `.exe`** (no installer/DLLs) | ~400 MB+ installed | ~300 MB+ installed |
| **Win11 24H2+ Raised Desktop** | Native auto-detection | Supported | Supported |
| **License** | **MIT (Open Source)** | Proprietary (Paid) | GPL-3.0 |

---

## Built-In Fallback Wallpaper

| ID | Name | Description |
| :--- | :--- | :--- |
| `starfield_nebula` | **Starfield Nebula** | 4-layer parallax cosmic starfield drifting through volumetric nebula dust |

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
- **Double-click `ourwallpaper.exe`** to launch the background daemon with `Starfield Nebula` (or your active saved wallpaper).
- **Click the System Tray icon** (or re-launch `ourwallpaper.exe`) to open the 3-Pane Studio Control Panel (`1180×740`). Click any wallpaper card to apply it immediately.
- **Configuration:** `%APPDATA%\OurWallpaper\config.toml`
- **Default Wallpaper Folder:** `%APPDATA%\OurWallpaper\wallpapers\` *(customizable in **Settings**)*
- **Discover Thumbnail Cache:** `%APPDATA%\OurWallpaper\cache\discover\`
- **Diagnostic Log:** `%APPDATA%\OurWallpaper\ourwallpaper.log`

---

## License

Released under the [MIT License](LICENSE).
