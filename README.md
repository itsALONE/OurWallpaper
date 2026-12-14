# LumenWall

**Ultra-lightweight, open-source live wallpaper engine for Windows 10 & Windows 11 (including 24H2+) written in pure Rust and `wgpu`.**

> **Zero WebView2. Zero Electron. Zero Chromium. Zero external DLLs.**  
> Pure native GPU rendering (`DX12` / `Vulkan`), native Windows Media Foundation hardware video decoding, WASAPI loopback audio FFT, and an on-demand dark obsidian Control Panel that exits completely when closed.

---

## Highlights

- **Bulletproof Windows 10 & Windows 11 24H2+ Desktop Attachment:** Automatically detects whether Explorer uses the **Windows 11 24H2+ Raised Desktop** (`SHELLDLL_DefView` inside `Progman` with layered/child `WorkerW`) or the **Classic Win10/Win11 `WorkerW`** hierarchy, keeping wallpapers strictly behind desktop icons, invisible to Alt+Tab/Taskbar, immune to `Win + D`, and cleanly restored on exit or panic.
- **Single-Binary Dual-Mode Architecture (`lumenwall.exe`):**
  - **Daemon Mode (`--daemon` / default):** Runs headlessly behind your desktop with a lightweight Win32 message loop, system tray icon, local TCP IPC, and single-instance Windows Named Mutex.
  - **Control Panel Mode (`--ui`):** Spawned on demand from the tray icon (or by re-launching `lumenwall.exe`). Closing the window terminates the UI process completely so background RAM returns to bare daemon levels.
- **5 Embedded 60+ FPS Procedural Showcase Shaders (WGSL):** Ready on first launch with zero asset downloads.
- **Built-in Shadertoy GLSL Importer (`naga`):** Paste any single-pass `mainImage(out vec4 fragColor, in vec2 fragCoord)` shader (or fetch by Shadertoy ID/URL with an optional API key), validate & transpile directly via `naga` (`glsl-in` → `wgsl-out`) into a live `wgpu` pipeline with clear diagnostics for unsupported multi-pass buffers.
- **Native Hardware-Accelerated Video Engine:** Plays local `.mp4`, `.mkv`, `.webm`, and `.mov` files through **Windows Media Foundation** (`IMFSourceReader` with hardware transforms), supporting `Fill / Crop`, `Fit`, and `Stretch` aspect scaling and seamless looping.
- **Real-Time Audio Reactivity (WASAPI Loopback + `rustfft`):** Captures system playback audio on a low-priority background thread and computes a 64-band logarithmic FFT spectrum with attack/decay smoothing, automatic gain control, and zero-CPU silence fast-path.
- **Smart Fullscreen / Game Pause & True VRAM Release:** Polls `SHQueryUserNotificationState`, foreground window geometry (borderless fullscreen & maximized windows), and a customizable process blocklist every 250ms. When paused, stops all GPU submissions (**0% GPU**), pauses audio & video threads, frees heavy VRAM textures/pipelines, and resumes cleanly in **~4 ms**.
- **Per-Monitor DPI-Aware Multi-Display Support:** Run independent wallpapers per monitor or span a single continuous canvas across negative/mixed-DPI virtual desktop layouts.

---

## Resource Usage Comparison

| Metric | **LumenWall (Rust / wgpu)** | Wallpaper Engine | Lively Wallpaper |
| :--- | :---: | :---: | :---: |
| **Runtime Stack** | Pure Rust + `wgpu` (DX12 / Vulkan) | C++ / DirectX + CEF (for web) | .NET / WinUI + WebView2 / mpv |
| **Daemon RAM (Active)** | **~15–33 MB** working set *(dual-monitor verified)* | ~60–180 MB | ~150–400+ MB |
| **Daemon RAM (Paused)** | **< 1 MB** working set *(VRAM freed)* | ~40–90 MB | ~120–250 MB |
| **GPU Usage When Gaming** | **0.0%** (render loop halted + VRAM freed) | ~0% (paused) | ~0–2% (paused) |
| **Resume Latency** | **~4 ms** | ~50–200 ms | ~100–500 ms |
| **Binary Footprint** | **Single ~16.7 MB `.exe`** (no installer/DLLs) | ~400 MB+ installed | ~300 MB+ installed |
| **Win11 24H2+ Raised Desktop** | Native auto-detection | Supported | Supported |
| **License** | **MIT (Open Source)** | Proprietary (Paid) | GPL-3.0 |

*Measured on Windows 11 (Build 26300 / 24H2+ Raised Desktop), dual-monitor `2560×1440` + `1920×1080`, RTX 4070 Ti SUPER via `target\release\lumenwall.exe --smoke-test`: 163.9 FPS uncapped across both displays, 32.91 MB initial active working set, 15.22 MB steady active working set after resume, 0.69 MB paused working set, 4.1 ms resume time.*

---

## Architecture Overview

```text
                        ┌────────────────────────────────────┐
                        │     lumenwall.exe (Single Exe)     │
                        └─────────┬────────────────┬─────────┘
                                  │                │
              default / --daemon  │                │  --ui (on demand)
                                  ▼                ▼
 ┌──────────────────────────────────────────┐  ┌──────────────────────────────┐
 │           Background Daemon              │  │   Obsidian Control Panel     │
 │  • Named Mutex single-instance lock      │  │   (eframe / egui + rfd)      │
 │  • Win10 / Win11 24H2+ WorkerW host      │◄─┤  • Live RAM / FPS / State    │
 │  • Multi-monitor wgpu DX12/Vulkan engine │  │  • Showcase & Custom Library │
 │  • Media Foundation HW video thread      │  │  • Shadertoy GLSL Importer   │
 │  • WASAPI Loopback + 64-band rustfft     │  │  • FPS, Pause & VRAM Rules   │
 │  • 250ms Fullscreen/Blocklist watcher    │  │  (Exits cleanly on close)    │
 │  • System Tray (embedded RGBA icon)      │  └──────────────┬───────────────┘
 └───────────────────┬──────────────────────┘                 │
                     │           Local TCP IPC (127.0.0.1)    │
                     └────────────────────────────────────────┘
                                        │
                          %APPDATA%\LumenWall\config.toml
```

---

## Built-In Showcase Shaders

All 5 procedural WGSL shaders are embedded directly into the binary and validated with `naga`:

| ID | Name | Description |
| :--- | :--- | :--- |
| `aurora_veil` | **Aurora Veil** | Volumetric northern lights curtains over a starlit arctic sky and glacial reflection |
| `neon_plasma` | **Neon Plasma** | Liquid violet/cyan iridescence driven by recursive organic domain warping |
| `cyber_horizon` | **Cyber Horizon** | Synthwave perspective grid with segmented retro sunset and 64-band FFT horizon peaks |
| `starfield_nebula` | **Starfield Nebula** | 4-layer parallax cosmic starfield drifting through volumetric nebula dust |
| `reactive_ripples` | **Reactive Ripples** | Minimalist obsidian brushed-metallic fluid responding to desktop cursor waves & bass beats |

### Shader Uniform Reference (WGSL & Shadertoy GLSL)

Every shader receives real-time inputs updated per frame:
- `iResolution` (`vec3`) — Surface width, height, aspect ratio
- `iTime` (`float`), `iTimeDelta` (`float`), `iFrame` (`int`) — Timing and frame counter
- `iMouse` (`vec4`) — Non-intrusive global desktop cursor mapped to surface pixels (`.xy`, bottom-left origin) and normalized `[0..1]` (`.zw`)
- `iAudioBass`, `iAudioMid`, `iAudioHigh` (`float`) — Smoothed AGC frequency band energies
- `iAudio[64]` / `lumenAudio(int band)` — 64-band logarithmic WASAPI FFT spectrum

---

## Building from Source

### Prerequisites
- Windows 10 or Windows 11 (x64)
- [Rust toolchain](https://rustup.rs/) (MSVC target, Rust 1.85+ / Edition 2024)

### Compile & Verify
```powershell
# Run unit tests (WGSL shaders, Shadertoy GLSL transpiler, FFT analyzer, TOML config)
cargo test

# Build optimized single-file release executable (LTO + stripped)
cargo build --release

# Run the automated end-to-end desktop smoke test
.\target\release\lumenwall.exe --smoke-test
```

The standalone executable is generated at `target\release\lumenwall.exe`.

---

## Usage

### Launching
- **Double-click `lumenwall.exe`** (or run `lumenwall.exe --daemon`) to start the live wallpaper engine behind your desktop icons.
- **Re-launching `lumenwall.exe`** while already running automatically opens the Control Panel UI.
- **Right-click / left-click the System Tray icon** for quick access to:
  - `Open LumenWall` — Opens the dark obsidian Control Panel UI
  - `Pause / Resume Wallpaper` — Immediately halts rendering & frees VRAM
  - `Next Wallpaper` — Cycles through built-in and imported wallpapers
  - `Start with Windows` — Toggles `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
  - `Exit` — Cleanly detaches surfaces and restores your native Windows wallpaper

### CLI Flags
```text
lumenwall.exe                 Start daemon (or open Control Panel if already running)
lumenwall.exe --daemon        Run background wallpaper daemon explicitly
lumenwall.exe --ui            Open on-demand egui Control Panel UI
lumenwall.exe --smoke-test    Attach to desktop, render 90 frames, test VRAM pause/resume, restore & exit 0
lumenwall.exe --debug         Enable verbose debug logging
lumenwall.exe --version       Print version
lumenwall.exe --help          Print CLI help
```

### Configuration & Logs
- Configuration: `%APPDATA%\LumenWall\config.toml`
- Imported shaders: `%APPDATA%\LumenWall\wallpapers\`
- Diagnostic log: `%APPDATA%\LumenWall\lumenwall.log`

---

## License

Released under the [MIT License](LICENSE).
