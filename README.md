<p align="center"><img src="assets/icon_128.png" alt="" width="72" /></p>
<h1 align="center">OurWallpaper</h1>
<p align="center">Live wallpapers, still images and a native desktop clock for Windows 10 and 11.<br />Built with Rust, wgpu and Media Foundation.</p>

<p align="center">
  <a href="https://itsalone.github.io/OurWallpaper/"><img src="https://img.shields.io/badge/Official%20Website-3B82F6?style=flat-square" alt="Official website" /></a>
  <a href="https://github.com/itsALONE/OurWallpaper/releases/tag/v1.3.1"><img src="https://img.shields.io/badge/release-v1.3.1-2842E2?style=flat-square" alt="Release v1.3.1" /></a>
  <a href="#install-via-winget"><img src="https://img.shields.io/badge/winget-itsALONE.OurWallpaper-0078D4?style=flat-square" alt="WinGet package itsALONE.OurWallpaper" /></a>
  <a href="https://github.com/itsALONE/OurWallpaper/actions/workflows/ci.yml"><img src="https://img.shields.io/badge/CI-passing-10B981?style=flat-square" alt="CI" /></a>
  <img src="https://img.shields.io/badge/platform-Windows%2011%20%2F%2010%20x64-0EA5E9?style=flat-square" alt="Windows 11 / 10 x64" />
  <img src="https://img.shields.io/badge/size-~18.44%20MB%20Portable-10B981?style=flat-square" alt="~18.44 MB Portable" />
  <img src="https://img.shields.io/badge/stack-Rust%20%2B%20wgpu%20%2B%20Media%20Foundation-6366F1?style=flat-square" alt="Rust + wgpu + Media Foundation" />
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-64748B?style=flat-square" alt="MIT License" /></a>
</p>

<p align="center">
  <img src="assets/showcase-demo.webp" alt="OurWallpaper Obsidian Studio showing the sample Library, docked inspector and Clock tab" width="100%" />
</p>

---

## New in v1.3.1

- **Security & Supply-Chain Hardening:**
  - Hardened `yt-dlp` and `ffmpeg` subprocess execution: per-invocation `BCryptGenRandom` nonce markers ignored on `stderr` with strict `local_files::inside` boundary verification, `-nostdin -protocol_whitelist file` on `ffmpeg`, YouTube-host-only `--cookies-from-browser` scoping, strict `mp4|webm|mkv|mov` extension allowlist, and full `%SystemRoot%\System32\taskkill.exe` / `%SystemRoot%\explorer.exe` / `ShellExecuteW` (`steam://`) launches.
  - Hardened the built-in self-updater: gated `OURWALLPAPER_UPDATE_REPO` strictly behind `#[cfg(test)]`, and when running elevated (Administrator), verifies staged `%APPDATA%` executables against live GitHub Releases SHA-256 metadata for `itsALONE/OurWallpaper` before swapping.
  - Enforced bounded `project.json` reads (`2 MB`), `decode_limited` image pixel/byte caps, digits-only `publishedfileid`, and `inside_for_create` extraction boundaries in Steam Workshop imports, plus an 8K cap on dynamic Media Foundation format changes.
  - Eliminated idle 12 ms busy-polling in local IPC & Web3D loopback servers in favor of blocking `accept()` (`0` idle wakeups/s), added a total wall-clock slow-loris read deadline in IPC, and replaced `winget-releaser` in CI with a direct SHA-256-verified `komac` (`v2.17.2`) release step.
- **True `0% GPU` OLED Pure Black & Multi-Monitor Stability:**
  - Once **OLED Pure Black (`#000000`)** finishes its fade and presents its first `#000000` frame, `video_slots`, `Web3D`, and PDH sampling all pause cleanly at `0% GPU` / `0% VideoDecode` until user input resumes, with WGSL early-outs and unclamped `oled_mul` across `Scene3D`, `Parallax3D`, and `Web3D` so OLED Dim reaches 15% and Pure Black reaches exact `#000000`.
  - Hardened `win32_desktop.rs` (`pid/tid` guard before `SetWinEventHook`, `TaskbarCreated` `ChangeWindowMessageFilterEx`, `watch_shell_layers` shutdown/identity validation) and `daemon.rs` (covered-monitor VRAM release while paused, clean `last_paused_monitors` reset on renderer rebuilds), plus smooth cursor parallax and accurate HUD FPS reporting for static `StillMotionFx`, Discover thumbnail job cancellation, and throttled Discover cache eviction.

The local Windows x64 executable is **18,444,800 bytes** (`18.44 MB` / `17.59 MiB`, `--locked`, zero new crates). Verification passed **306 automated unit tests**, `cargo clippy --locked --all-targets -- -W clippy::all -D warnings` (0 warnings), `--smoke-test`, `--ui-smoke-test`, and **16/16 Studio layout stress checks** (`0.0px` overflow).

## Previously in v1.3.0

- **Real-Time GPU Visual Mastering & Static 4K/8K Live Overlays (`~0%` cost when off):**
  - Clean-room WGSL post-processing per wallpaper inside **Visual Adjustments**: multi-tap rotated **Debanding** (eliminates dark-scene 8-bit compression banding in 4K movies & anime), **CAS Sharpening** (`0%–100%` contrast-adaptive detail without haloing), and **Anime Clean-Sharp** (cel-zone smoothing + crisp ink edges), all `naga`-validated with a zero-overhead bypass path when disabled.
  - Lightweight **GPU Live Motion FX** for static 4K/8K image wallpapers (**Off**, **Subtle Parallax**, **Embers + Parallax**, **Rain + Parallax**, **Cinematic Glow**) that drop straight to `0% GPU` when paused or covered.
- **Seamless GPU Loop Crossfade & Non-Destructive Trim:**
  - Per-video **Start / End Trim** now pairs with a real GPU **Loop Crossfade** (**Off**, **0.5s**, **1.0s**, **2.0s**) that captures the outgoing loop tail directly on the GPU and blends smoothly into the loop start with zero jump cut, zero dip-to-black, and zero re-encoding.
- **Smart Focus Blur / Dim (Workspace Clarity):**
  - Opt-in **Settings** toggle that smoothly animates subtle GPU blur (`0–10 px`) and/or dimming (`0–60%`) on displays with visible non-desktop app windows using our existing single-pass GPU blur, then restores razor-sharp clarity automatically when the desktop is clear.
- **Complete OLED Care Suite + Smooth GPU Switch Transitions:**
  - Complements **OLED Pixel Shift** with **OLED Idle Auto-Dim / Pure Black (`#000000`)**: configurable keyboard/mouse inactivity timeout (**5m / 10m / 15m / 30m**) smoothly fades displays (and hides static clock/HUD tiles at `#000000`) and wakes instantaneously on input.
  - Choose **Instant**, **Smooth Crossfade**, or **Blur Dissolve** GPU transitions (`0.4s` / `0.8s` / `1.4s`) when switching wallpapers.
- **Smart Playlists, Auto-Shuffle & Custom Community Catalog URLs:**
  - Create named **Smart Playlists** with **15m / 30m / 1h / Daily** intervals, **Auto-Shuffle**, and **Rotate on Startup** using smooth GPU transitions.
  - Add or remove external HTTPS community `catalog.json` feeds right from **Discover → Catalogs (`Add Catalog URL`)** — strictly SSRF-protected via `egress.rs` with bounded JSON parsing so your catalog is never limited to the built-in 90 wallpapers.

The local Windows x64 executable is **18,561,024 bytes** (`18.56 MB` / `17.70 MiB`, `--locked`, zero new crates). Verification passed **300 automated unit tests** (including `naga` validation of all 6 WGSL shaders and headless GPU readback of mastering, live FX, blur dissolve, and `#000000` OLED black), `--smoke-test`, `--ui-smoke-test`, and **16/16 Studio layout stress checks** (`0.0px` overflow).

## Previously in v1.2.14

- **Hardened `yt-dlp` & `ffmpeg` subprocess lifecycle.** Every `yt-dlp` call now passes `--ignore-config` first (preventing local `yt-dlp.conf` files from altering flags or breaking JSON/`--print` output) plus `--socket-timeout 15`; spawned `yt-dlp` and `ffmpeg` child trees attach to a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Windows Job Object so closing or crashing Studio leaves zero orphan workers; stalled downloads (90s) and `ffmpeg` remux/transcode jobs (30s / 10min) terminate cleanly; and orphaned `.ourwallpaper-<dead_pid>-*` staging folders and `ourwallpaper.update.<dead_pid>.*.(part|exe)` artifacts are cleaned up automatically on startup.
- **Zero-blank VRAM-to-visible-pause recovery & Web3D crash self-healing.** Leaving occluded VRAM release into a visible pause (for example, exiting a fullscreen game onto Battery or Manual Pause) now wakes unpresented video displays for one freeze-frame before returning to 0% GPU. WebView2 3D scenes now listen to `ICoreWebView2::ProcessFailed` to rebuild automatically after `msedgewebview2.exe` crashes (with a crash-loop guard falling back cleanly to Starfield Nebula) and convert HiDPI mouse coordinates accurately to CSS viewport pixels.
- **Bounded Discover thumbnail LRU cache.** Discover thumbnails now queue on demand near the viewport and evict strictly via LRU (`<= 220` GPU textures) without per-frame allocations.

The local Windows x64 executable is **18,292,224 bytes**. Verification passed **293 automated unit tests**, **6 interactive dual-monitor GPU tests** (including VRAM-release-to-visible-pause video recovery and 600 simulated display timeouts with flat memory and handles), and **16/16 Studio layout stress checks** (`0.0px` overflow).

## Previously in v1.2.13

- **OneDrive Known Folder Move compatibility with intact symlink/junction protection.** Path validation inspects each reparse point's Windows tag (`IsReparseTagNameSurrogate`), allowing OneDrive cloud folders while still rejecting symbolic links and NTFS directory junctions.
- **Reliable Studio self-update, download stall recovery & visual-pause display rebuilds.** Deferred `--ui` relaunch drops the mutex first; read-only install directories fail fast; per-read HTTP stalls retry cleanly; and display rebuilds during visual pause present video and multi-still freeze-frames cleanly.
- **Live Studio previews & raised-desktop shell attachment (v1.2.12, [#6](https://github.com/itsALONE/OurWallpaper/pull/6) & [#7](https://github.com/itsALONE/OurWallpaper/pull/7) by [@onkeld2313](https://github.com/onkeld2313)).** Live Studio previews reuse the daemon decoder with `0%` extra Studio `VideoDecode`, and Windows 11 24H2+ raised desktops attach directly to `Progman` with a lightweight `SetWinEventHook` watcher.

## Quick Start

### Install via WinGet

```powershell
winget install itsALONE.OurWallpaper
```

Once installed, launch `ourwallpaper` from the terminal or Start menu (portable package — no bundled browser or background bloat).

### Portable Download (No Installer)

1. Download **`ourwallpaper.exe`** (or **`OurWallpaper-v1.3.1-win-x64.zip`**) from the [Latest Release](https://github.com/itsALONE/OurWallpaper/releases/latest).
2. Double-click **`ourwallpaper.exe`** — no installer or bundled browser required. Click the system tray icon (or re-launch `ourwallpaper.exe`) anytime to open the Control Panel.

### Verify the download

The portable executable is unsigned, so Windows SmartScreen may show a warning. Compare the SHA-256 of your download with [SHA256SUMS.txt](https://github.com/itsALONE/OurWallpaper/releases/download/v1.3.1/SHA256SUMS.txt). GitHub CLI can also verify the build provenance against the release workflow.

```powershell
Get-FileHash .\ourwallpaper.exe -Algorithm SHA256
gh attestation verify .\ourwallpaper.exe --repo itsALONE/OurWallpaper --source-ref refs/tags/v1.3.1
```

## Key Features

- **GPU Transitions (`Instant`, `Smooth Crossfade`, `Blur Dissolve`)** soften wallpaper changes at Fast (400 ms), Smooth (800 ms), or Cinematic (1,400 ms) speed.
- **Real-Time GPU Visual Mastering & Static 4K/8K Live Overlays** add per-wallpaper shader **Debanding**, **CAS Sharpening** (`0%–100%`), **Anime Clean-Sharp**, and static-image **Live Motion FX** (**Subtle Parallax**, **Embers**, **Rain**, **Cinematic Glow**) at ~0% cost when off and `0% GPU` when paused.
- **Seamless GPU Loop Crossfade & Non-Destructive Trim** pair per-video **Trim Start / End** with real GPU tail-to-start **Loop Crossfade** (`Off`, `0.5s`, `1.0s`, `2.0s`) — zero jump cut and zero re-encoding.
- **Smart Focus Blur / Dim** optionally softens or dims wallpapers per display while app windows are open and restores full clarity when the desktop is clear.
- **Complete OLED Care Suite** combines **OLED Pixel Shift** (clock & HUD) with **OLED Idle Auto-Dim / Pure Black (`#000000`)** (`5m–30m` inactivity timeout with instant wake on keyboard/mouse input).
- **Smart Playlists, Auto-Shuffle & Custom Catalog URLs** rotate named playlists on **15m / 30m / 1h / Daily** intervals or **On Startup**, and let you add external HTTPS community `catalog.json` feeds (strictly SSRF-protected via `egress.rs`) alongside the built-in 90 curated wallpapers.
- **Day/Night Wallpaper Schedule** switches one display or all displays at local times you choose. Settings shows the active phase and next switch. Covered displays catch up when they become visible.
- **System Monitor HUD** shows CPU, GPU, RAM, battery and, if you turn it on, the wallpaper's own frame rate on the desktop. Place it under the clock or in a corner. Sampling stops when the engine pauses.
- **Global hotkeys and tray actions** let you pause or resume, skip to the next wallpaper and toggle the widgets. Enable shortcuts in Settings to use `Ctrl+Alt+P`, `Ctrl+Alt+N` and `Ctrl+Alt+W`, or choose your own keys.
- **Verified yt-dlp downloads** pin the app-managed `yt-dlp.exe` to [2026.12.12](https://github.com/yt-dlp/yt-dlp/releases/tag/2026.12.12). OurWallpaper rejects downloads that fail the SHA-256 check before they can run.
- **Reproducible multi-DPI checks** cover 54 Studio screenshots and four HUD positions. Run [`pwsh -File .\scripts\verify-studio.ps1`](scripts/verify-studio.ps1) from the repository root on Windows.
- **[Smart Crop & Focal Point](#smart-crop--focal-point)** — Keep a subject in view across portrait and ultrawide displays. The GPU applies your focal point and 1.00×–2.50× zoom to videos and static JPG, PNG and WebP images without changing the source file.
- **Responsive Active Wallpaper inspector** — See the preview, target display and framing controls together. Drag the focal pad or type precise X and Y percentages. On smaller windows, scroll the inspector independently of the library.
- **[Native GPU Desktop Clock](#native-gpu-desktop-clock)** — Preview **Mond**, **Minimal**, or **Digital** in the Widgets tab. The wallpaper renderer draws the time and date directly with `wgpu` on your chosen displays.
- **4K 60 FPS Hardware Video Engine:** Decodes `.mp4`, `.mkv`, `.webm`, and `.mov` (H.264, VP9, AV1) natively via Windows Media Foundation (`IMFSourceReader`), uploading `NV12` (`Y` + `UV`) planes directly to the GPU with negotiated matrix and range conversion in WGSL and wall-clock PTS pacing locked to `1.00×`.
- **Native 3D & Interactive WebGL Scenes:** Render `.glb` / `.gltf` 3D models and 2.5D/3D parallax scenes natively in `wgpu` (`Depth32Float`, ACES tone mapping, cursor parallax), or host local interactive Three.js / WebGL `index.html` scenes via on-demand Windows 11 WebView2 (auto-suspended at `0%` GPU on fullscreen apps).
- **Curated `Discover` Gallery (90 Iconic Live Wallpapers):** Browse 90 visually audited, 100% family-friendly live wallpapers (**88 True 4K** + 2 HD, 15 per category) across **All, Nature, Cars, Movies & TV, Space & Sci-Fi, Gaming, and Abstract** (powered by [`catalog.json`](catalog.json) with instant offline fallback and zero hosted video files), featuring the **`[ 4K ] [ 1080p ] | [ Best Quality ]`** quality bar, custom **`Sort`** popover (**Largest ↔ Smallest**), custom **`Min – Max MB`** size range filter popover with quick presets, live hover motion previews (`> 350 ms`), crisp `640×360` thumbnails, 8-connection accelerated downloads, and honest Media Foundation ground-truth badges (`TRUE 4K · 3840×2160`).
- **Spatial Multi-Monitor Map:** Assign independent wallpapers per display or span a continuous canvas across mixed-DPI, portrait, or negative-offset virtual desktop layouts. The display map and the **Active wallpaper** card play videos live and freeze with the display they mirror.
- **Per-Wallpaper Visual Adjustments, Trim & Smooth Loop:** Fine-tune **Brightness**, **Contrast**, **Saturation**, and real-time single-pass GPU **Blur** per wallpaper inside bordered collapsible Right Inspector cards (zero CPU overhead, 1-click **Reset**), plus **Trim Start / End** and **Smooth Loop** (`0.35s` crossfade across loop seams) for videos, **Playback Speed**, **Fit Mode** (`Fill` / `Fit` / `Stretch`), Favorites, and timed **Auto-Cycle Playlists**.
- **Keyboard-First Studio Workflow:** Instant **`Ctrl+K`** fuzzy Command Palette, **`Space`** pause/resume toggle, **`Ctrl+1..5`** tab navigation, **`Ctrl+F`** search focus, right-click context menus, and global drag-and-drop import.
- **Smart Per-Monitor Auto-Pause + Seamless Static Boot Frame:** Detects fullscreen games and battery/power-saver states per monitor with a `500 ms` debounce. Frees VRAM at **`0.0%` GPU** behind occluded displays and freezes visibly when the desktop remains exposed. Turn on **Keep other displays playing** to pause only the covered display instead of all of them. Optionally sync a static PNG boot frame via **Sync Static Desktop Frame** for zero-flash Windows startup and lock-screen wake.
- **Library and folder sync** pick up supported files in your wallpaper folder. Removing a managed wallpaper sends it to the Recycle Bin. Removing an external wallpaper keeps the original file.
- **8× Accelerated Downloader, `Auto 80%` Bandwidth Cap & Clip-Before-Download:** Click **Paste** in **Add Wallpaper** to inspect links from **live wallpaper websites**, YouTube, X, Instagram, TikTok, or direct video URLs with live per-quality & per-FPS file sizes (`MB`/`GB`), automatic **Clip Segment** (`00:00 → 00:30` with `15s`/`30s`/`60s` presets) for long videos (`> 2 min`), native **8-connection HTTP Range acceleration** across direct & YouTube streams, and a smart **`Auto 80%`** bandwidth limiter in **Settings** (`Unlimited`, `Auto 80%`, `5–50 MB/s`) that measures your real line speed so browsing and gaming stay lag-free. Drop local `.mp4`/`.glb`/`.html` assets directly onto the window, or use the 1-click **Local Steam Workshop** folder scanner.
- **Hands-Free GitHub Auto-Updater & Quick Tray Controls:** Enable **Auto-Update** in **Settings → Updates** to automatically download and PE-verify new GitHub releases in the background with a one-click **Restart Now** banner (or automatic apply on exit), and control playback anytime from the Windows System Tray (**Open OurWallpaper**, **Next Wallpaper**, **Pause / Resume Engine**, **Switch Wallpaper**, **Pause on Fullscreen / Maximized**, **Keep other displays playing**, **Hide/Show Widgets**, **Start with Windows**, **Quit**).
- **Single-Binary Dual-Mode Footprint:** Closing the Control Panel exits the UI process completely, leaving only the headless `wgpu` daemon behind your Windows 10 or Windows 11 24H2+ desktop (`Starfield Nebula` included as the sole ultra-light built-in fallback).

---

## Security hardening

| Layer | What the app checks |
| --- | --- |
| 1. Web addresses | Native imports accept HTTP and HTTPS and check resolved destinations, including redirects. |
| 2. Network limits | Timeouts and byte limits apply to metadata and streamed downloads. |
| 3. Windows paths | File names are checked for reserved devices, alternate data streams and invalid characters. |
| 4. Library removal | The app checks the managed folder boundary and rejects links and junctions before recycling files. |
| 5. Images | Dimension, pixel and allocation limits apply before decoding. |
| 6. 3D models | Model resources stay within the scene directory or embedded data. Geometry, texture and hierarchy budgets limit work. |
| 7. Web scenes | The scene host restricts navigation and disables popups and downloads. |
| 8. Local IPC | Message and endpoint sizes are bounded. Busy connections can be declined without creating extra workers. |
| 9. Updates | The updater checks the repository, release version and SHA-256, then verifies the executable again before launch. |
| 10. Windows integration | Window text reads respect UTF-16 buffer lengths. Process queries use scoped handles. |

Native web requests use direct connections. If your network requires a proxy or your library uses a junction, use a supported local file in an ordinary folder.

## Benchmarks

Windows 11 Pro build 26300 · Intel Core i9-14900KF (32 threads) · NVIDIA GeForce RTX 4070 Ti SUPER · 2560×1440 + 1920×1080

| Scenario | Mean CPU | Working set | Private bytes | Observed activity |
| :--- | ---: | ---: | ---: | :--- |
| Fullscreen auto-pause, one display covered | 0.02% | 21.6 MiB | 144.0 MiB | 0 shader frames in 15.2 s |
| Starfield Nebula, both displays | 0.30% | 32.5 MiB | 145.0 MiB | 58.8 fps at a 60 fps cap |
| Same 3840×2160 H.264 video on both displays, 60 fps source | **0.92%** | 206.9 MiB | 477.5 MiB | 56.6 uploads/s, one shared decoder |

CPU is process time across all 32 threads after warmup. Memory is the final sample, not peak usage. The first two rows used the v1.2.7 release daemon in the tray with Studio closed, sampled for about 15 seconds each.

The video row used the interactive Rust playback test with a generated clip and four Studio open/close cycles over 90 seconds. On the same clip, mean CPU fell from **5.19% on v1.2.6 to 0.92% on v1.2.7** with DXVA hardware decoding. Windows reported 25–29% VideoDecode utilization in sampled intervals. Private memory rose from 327.5 to 477.5 MiB. The v1.2.6 run lasted 18 seconds with one Studio cycle. Studio ran in a separate process and is excluded.

**Portable build:** The local x64 executable is 17.59 MiB (18,444,800 bytes). No DLLs ship alongside it. These workloads use Windows graphics and media APIs without WebView2 or Chromium. Optional Web3D scenes use the Windows WebView2 runtime.

## Resource Usage Comparison

| Metric | **OurWallpaper v1.3.1** | Wallpaper Engine | Lively Wallpaper |
| :--- | :---: | :---: | :---: |
| **Runtime Stack** | Pure Rust + `wgpu` (DX12 / Vulkan) | C++ / DirectX + CEF | .NET / WinUI + WebView2 / mpv |
| **Daemon RAM (Active)** | Varies with codec, resolution and driver | ~60–180 MB | ~150–400+ MB |
| **Daemon RAM (Paused)** | Media buffers released when occluded | ~40–90 MB | ~120–250 MB |
| **GPU Usage When Gaming** | **0.0%** *(per-monitor auto-pause + VRAM release)* | ~0% | ~0–2% |
| **Resume Latency** | Depends on decoder and device | ~50–200 ms | ~100–500 ms |
| **Package Size** | **Single portable ~18.44 MB `.exe`** | ~400 MB+ installed | ~300 MB+ installed |
| **Win11 24H2+ Raised Desktop** | Native auto-detection | Supported | Supported |
| **License** | **MIT (Open Source)** | Proprietary | GPL-3.0 |

---

## Smart Crop & Focal Point

Apply a video or an image (JPG, PNG or WebP). In **Active wallpaper**, scroll below **Fit Mode** to **Smart Crop**. Drag the dot toward the subject or click **X** and **Y** to enter percentages. The top left is 0% / 0%. **Reset** restores the center and 1.00× zoom without changing the other wallpaper settings.

- **Fill** keeps every edge covered. When an axis already shows the entire picture, increase **Zoom** up to 2.50× to make room to pan. **Fit** can retain borders, and **Stretch** follows the display shape.
- Framing follows each wallpaper. **Per-Monitor** frames the same subject for each display shape. **Span All** uses one crop across the combined desktop.
- The GPU previews the crop as you drag. Releasing saves the setting. The original media stays unchanged.

## Native GPU Desktop Clock

Open **Widgets** with **Ctrl+4** or search for **Clock** in the **Ctrl+K** command palette. **Ctrl+5** opens Settings. The clock starts off. Preview a style, then turn on **Enable Desktop Clock** to show it on the desktop.

- **Mond** puts a wide geometric weekday above the date and time. **Minimal** keeps the date subtle. **Digital** emphasizes the time in bold.
- Choose 12- or 24-hour time and optional seconds. Pick a swatch or paste a `#RRGGBB` color. Incomplete edits leave your last valid color in place.
- Choose a position, then drag a percentage or click to type. Scale, opacity, shadow and offsets update live. On a single display, **Reset** restores the shared settings. With **All Displays** selected, **Reset** restores Mond and turns off the clock.

The overlay follows Windows local time and uses English day and month names. It draws on native video, image, shader, model and parallax wallpapers. Each targeted display gets its own clock, including in Span All. WebView wallpapers use a separate window. The clock freezes with playback, releases its GPU resources during pause and refreshes on resume. The static boot wallpaper stays free of timestamps.

The app code uses the MIT license. The unmodified [Orbitron](assets/fonts/Orbitron-OFL.txt) and [Outfit](assets/fonts/Outfit-OFL.txt) fonts retain the SIL Open Font License 1.1. Run `ourwallpaper.exe --font-licenses` to read both notices in the portable build.

## Build from Source

### Prerequisites
- Windows 10 or Windows 11 (`x64`)
- [Rust toolchain](https://rustup.rs/) (MSVC target, Edition 2024)

### Build & Verify
```powershell
# Build optimized single-file release executable (LTO + stripped)
cargo build --release

# Run 306 unit tests and check all targets
cargo clippy --locked --all-targets -- -W clippy::all -D warnings
cargo test --locked

# Optional interactive GPU tests create temporary wallpaper surfaces.
# Use two displays and a 3840x2160 H.264 clip for the full GPU suite.
$env:OURWALLPAPER_TEST_MP4 = 'C:\Media\sample.mp4'
cargo test --locked engine::renderer::tests::desktop_ -- --ignored --nocapture --test-threads=1

# Live desktop attachment, GPU render & VRAM pause/resume verification
.\target\release\ourwallpaper.exe --smoke-test

# Live 3-Pane Studio UI visibility & multi-size geometry verification
.\target\release\ourwallpaper.exe --ui-smoke-test
.\target\release\ourwallpaper.exe --ui-stress-test
```

### Data Paths
- **Configuration:** `%APPDATA%\OurWallpaper\config.toml`
- **Default Wallpaper Folder:** `%APPDATA%\OurWallpaper\wallpapers\` *(customizable in **Settings**)*
- **Thumbnail & Preview Cache:** `%APPDATA%\OurWallpaper\cache\`
- **Diagnostic Log:** `%APPDATA%\OurWallpaper\ourwallpaper.log`

---

## Disclaimer

OurWallpaper is an independent open-source engine and is not affiliated with, endorsed by, or sponsored by Valve Corporation or Steam. The repository hosts zero video files; the built-in Discover catalog links to publicly accessible third-party wallpaper streams, and users are solely responsible for any local files or custom URLs they choose to import.

## License

Copyright (c) 2026 itsALONE. Released under the [MIT License](LICENSE).
