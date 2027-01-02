use crate::config::{
    AppConfig, CustomWallpaper, CustomWallpaperKind, DEFAULT_WALLPAPER_ID, PlaylistCycler,
    deterministic_file_wallpaper_id, infer_wallpaper_kind_from_path,
    normalize_dir_key, normalize_path_key, sanitize_fps_cap,
};
use crate::engine::renderer::Renderer;
use crate::engine::scene3d::{ParallaxManifest, verify_gltf_loads};
use crate::engine::shaders::{builtin_ids, find_builtin};
use crate::engine::video::{
    HighResSleeper, VideoDecoder, VideoSpecs, probe_video_specs,
    verify_video_decodes,
};
use crate::ipc::{
    DaemonTelemetry, EngineRunState, IpcRequest, IpcResponse, IpcServer, current_build_id,
};
use crate::monitor::activity::{ActivityMonitor, PauseStateMachine};
use crate::platform::startup::{is_start_with_windows_enabled, set_start_with_windows};
use crate::platform::win32_desktop::{
    DesktopHost, ShellEventListener, StudioActivation, activate_studio, close_studio, studio_window,
    cleanup_desktop_and_restore_wallpaper, current_process_ram_mb, discover_desktop_host, is_process_alive,
    pump_win32_messages, request_shutdown, shutdown_requested, take_desktop_reattach_signal,
    trim_working_set,
};
use crate::tray::{SystemTray, TrayAction};
use crate::ui::CONTROL_PANEL_TITLE;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
// One encoder owns the temporary PNG. A burst replaces only the waiting
// job, never the file Windows is using. The lock is not held during GPU or SPI work.
struct StaticJob {
    gpu: Option<(wgpu::Device, wgpu::Queue)>,
    config: AppConfig,
    wallpaper: String,
    reply: Option<mpsc::Sender<IpcResponse>>,
}
impl StaticJob {
    fn finish(self, result: Result<()>) {
        if let Some(reply) = self.reply {
            let _ = reply.send(match result {
                Ok(()) => IpcResponse::Ok,
                Err(err) => IpcResponse::Error { message: format!("Static frame sync failed: {err}") },
            });
        } else if let Err(err) = result {
            log::warn!("Static frame sync failed: {err}");
        }
    }
}

#[derive(Default)]
struct StaticQueue {
    running: bool,
    pending: Option<StaticJob>,
    active_wallpaper: Option<String>,
    active_cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    cancelled: bool,
}

impl StaticQueue {
    fn enqueue(&mut self, job: StaticJob) -> bool {
        if let Some(old) = self.pending.replace(job) {
            old.finish(Err(anyhow::anyhow!("Superseded by a newer wallpaper")));
        }
        // Cancel any superseded in-flight render immediately so its video handle closes fast.
        if let Some(ref flag) = self.active_cancel {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        !std::mem::replace(&mut self.running, true)
    }

    fn take(&mut self) -> Option<(StaticJob, Arc<std::sync::atomic::AtomicBool>)> {
        self.cancelled = false;
        let job = self.pending.take();
        if let Some(job) = job {
            let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
            self.active_wallpaper = Some(job.wallpaper.clone());
            self.active_cancel = Some(Arc::clone(&cancel));
            self.running = true;
            Some((job, cancel))
        } else {
            self.running = false;
            self.active_wallpaper = None;
            self.active_cancel = None;
            None
        }
    }

    fn clear_active(&mut self) {
        self.active_wallpaper = None;
        self.active_cancel = None;
    }

    fn cancel_for(&mut self, wallpaper_id: &str) {
        if self.pending.as_ref().is_some_and(|j| j.wallpaper == wallpaper_id)
            && let Some(job) = self.pending.take()
        {
            job.finish(Err(anyhow::anyhow!("Static sync cancelled for removal")));
        }
        if self.active_wallpaper.as_deref() == Some(wallpaper_id) {
            self.cancelled = true;
            if let Some(ref flag) = self.active_cancel {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    fn publish(&self, staged: &std::path::Path, out: &std::path::Path) -> Result<()> {
        anyhow::ensure!(!self.cancelled && self.pending.is_none(), "Wallpaper changed while rendering");
        std::fs::rename(staged, out).context("Replacing static wallpaper")
    }
}

static STATIC_QUEUE: std::sync::LazyLock<Mutex<StaticQueue>> = std::sync::LazyLock::new(Default::default);
fn static_queue() -> std::sync::MutexGuard<'static, StaticQueue> {
    STATIC_QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

fn cancel_static_sync() {
    let mut queue = static_queue();
    queue.cancelled = true;
    if let Some(ref flag) = queue.active_cancel {
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    if let Some(job) = queue.pending.take() {
        job.finish(Err(anyhow::anyhow!("Static sync cancelled")));
    }
}

fn cancel_static_sync_for(wallpaper_id: &str) {
    static_queue().cancel_for(wallpaper_id);
}

fn wait_static_sync_idle_for(wallpaper_id: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let busy = static_queue().active_wallpaper.as_deref() == Some(wallpaper_id);
        if !busy {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn trigger_static_sync_async(renderer: &Renderer, config: AppConfig, wallpaper: String) {
    queue_static_frame(StaticJob { gpu: Some(renderer.static_gpu()), config, wallpaper, reply: None });
}

fn queue_static_frame(job: StaticJob) {
    let mut queue = static_queue();
    if !queue.enqueue(job) {
        return;
    }
    if let Err(err) = std::thread::Builder::new()
        .name("ourwallpaper-static-sync".into())
        .spawn(|| {
            let out = crate::config::static_sync_frame_path();
            let staged = out.with_extension(format!("{}.png", std::process::id()));
            loop {
                let Some((job, cancel)) = static_queue().take() else { break };
                let rendered = crate::engine::thumbnail::render_static_sync_frame_png_cancellable(
                    &job.config, &job.wallpaper, &staged, job.gpu.as_ref(), Some(&cancel),
                );
                // Clear active_wallpaper right after video extraction drops its Media Foundation
                // reader so any waiting deletion thread unblocks immediately.
                let result = rendered
                    .and_then(|()| static_queue().publish(&staged, &out))
                    .and_then(|()| crate::platform::win32_desktop::set_static_desktop_wallpaper(&out));
                static_queue().clear_active();
                if result.is_err() {
                    let _ = std::fs::remove_file(&staged);
                }
                job.finish(result);
            }
        })
    {
        queue.running = false;
        queue.clear_active();
        if let Some(job) = queue.pending.take() {
            job.finish(Err(err.into()));
        }
    }
}

struct VideoSlot {
    decoder: VideoDecoder,
    last_seq: u64,
    /// All render surface indices sharing this decoded video stream (1 decoder per unique video file).
    surface_indices: Vec<usize>,
}

const STUDIO_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, PartialEq)]
enum StudioState {
    Starting(Instant),
    Ready,
    Unresponsive(Instant),
    TimedOut,
}

impl StudioState {
    fn observe(&mut self, now: Instant, responsive: bool) {
        if responsive {
            *self = Self::Ready;
        } else {
            match self {
                Self::Ready => *self = Self::Unresponsive(now),
                Self::Starting(since) | Self::Unresponsive(since)
                    if now.saturating_duration_since(*since) >= STUDIO_TIMEOUT =>
                {
                    *self = Self::TimedOut;
                }
                _ => {}
            }
        }
    }
}

struct StudioChild {
    process: Child,
    state: StudioState,
}

/// Tray Quit closes Studio before the engine stops. A closing Studio sends its pending edits over
/// IPC and would start a new daemon if this one were already gone.
struct StudioQuit {
    deadline: Instant,
    closing: Option<u32>,
}

impl StudioQuit {
    fn new(now: Instant) -> Self {
        Self { deadline: now + Duration::from_secs(4), closing: None }
    }

    /// Returns `true` once the engine may stop. Never blocks the render/IPC loop.
    fn poll(&mut self, title: &str, child: &mut Option<StudioChild>, now: Instant) -> bool {
        if self.closing.is_none() {
            self.closing = studio_window(title, None).and_then(close_studio);
        }
        let waiting = match self.closing {
            Some(pid) => is_process_alive(pid),
            None => child.as_mut().is_some_and(|c| matches!(c.process.try_wait(), Ok(None))),
        };
        if waiting && now < self.deadline {
            return false;
        }
        // A Studio that never showed a window has no edits to lose.
        if waiting && self.closing.is_none() && let Some(mut c) = child.take() {
            log::warn!("Studio PID={} was still starting on quit, terminating it", c.process.id());
            let _ = c.process.kill();
        }
        true
    }
}

// Never wait synchronously on the UI thread from the render/IPC loop.
fn check_studio(existing: &mut Option<StudioChild>, activate: bool) -> Result<()> {
    let Some(child) = existing.as_mut() else { return Ok(()) };
    let pid = child.process.id();
    if let Some(status) = child.process.try_wait().context("Checking Studio process")? {
        if status.success() && child.state == StudioState::Ready {
            log::info!("Studio PID={pid} closed: {status}");
        } else {
            log::warn!("Studio PID={pid} exited during {:?}: {status}", child.state);
        }
        *existing = None;
        return Ok(());
    }
    let window = studio_window(CONTROL_PANEL_TITLE, Some(pid)).filter(|hwnd| {
        !unsafe { windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow(*hwnd) }.as_bool()
    });
    let was_ready = child.state == StudioState::Ready;
    child.state.observe(Instant::now(), window.is_some());
    if let Some(hwnd) = window {
        if !was_ready {
            log::info!("Studio PID={pid} first frame ready");
        }
        if activate && activate_studio(hwnd) == StudioActivation::Unavailable {
            anyhow::bail!("Could not restore Studio PID={pid}");
        }
    } else if child.state == StudioState::TimedOut {
        log::error!("Studio PID={pid} unresponsive for {STUDIO_TIMEOUT:?}, terminating owned child");
        child.process.kill().context("Stopping stuck Studio")?;
        // Keep the handle until Windows confirms exit, including its exit code.
        if let Some(status) = child.process.try_wait()? {
            log::warn!("Studio PID={pid} terminated: {status}");
            *existing = None;
        }
    }
    Ok(())
}

// A duplicate launcher can outlive an IPC timeout. Retain its child until
// the same readiness protocol succeeds or the startup deadline expires.
pub fn open_studio_without_ipc() -> Result<()> {
    let mut child = None;
    spawn_ui_process(&mut child)?;
    while let Some(studio) = child.as_ref() {
        match studio.state {
            StudioState::Ready => break,
            StudioState::TimedOut => anyhow::bail!("Studio startup timed out"),
            _ => {}
        }
        std::thread::sleep(Duration::from_millis(100));
        check_studio(&mut child, false)?;
        if child.is_none() && studio_window(CONTROL_PANEL_TITLE, None).is_none() {
            anyhow::bail!("Studio exited before signalling readiness");
        }
    }
    Ok(())
}

fn spawn_ui_process(existing: &mut Option<StudioChild>) -> Result<()> {
    check_studio(existing, true)?;
    if existing.is_some() {
        return Ok(());
    }
    if let Some(hwnd) = studio_window(CONTROL_PANEL_TITLE, None) {
        if activate_studio(hwnd) == StudioActivation::Unavailable {
            anyhow::bail!("Could not activate existing Studio window");
        }
        return Ok(());
    }

    let exe = std::env::current_exe().context("Failed to locate ourwallpaper.exe")?;
    let child = Command::new(&exe)
        .arg("--ui")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .with_context(|| format!("Failed to spawn Control Panel UI ({})", exe.display()))?;

    log::info!(
        "Spawned OurWallpaper Control Panel UI (PID={})",
        child.id()
    );
    *existing = Some(StudioChild {
        process: child,
        state: StudioState::Starting(Instant::now()),
    });
    Ok(())
}

// The renderer already changed. Tell the panel when the selection is only temporary.
fn persist_applied_wallpaper(config: &AppConfig, path: &std::path::Path) -> IpcResponse {
    match config.save_to_path(path) {
        Ok(()) => IpcResponse::Ok,
        Err(err) => {
            let message = format!("Applied wallpaper but could not save the selection: {err:#}");
            log::warn!("{message}");
            IpcResponse::Error { message }
        }
    }
}

// Publish a library edit to the renderer and tray only after the config is durable.
fn save_library_edit<T>(
    config: &mut AppConfig,
    path: &std::path::Path,
    edit: impl FnOnce(&mut AppConfig) -> std::result::Result<T, String>,
) -> std::result::Result<T, String> {
    let mut next = config.clone();
    let result = edit(&mut next)?;
    next.save_to_path(path).map_err(|err| format!("Could not save library changes: {err}"))?;
    *config = next;
    Ok(result)
}

// A removed entry is invisible to ordinary bundle checks while its worker runs.
struct RemovalScope {
    key: String,
    folder: bool,
}

impl RemovalScope {
    fn new(path: &str, folder: bool) -> Self {
        Self { key: normalize_dir_key(path), folder }
    }

    fn contains(&self, other: &Self) -> bool {
        self.key == other.key
            || (self.folder && other.key.strip_prefix(&self.key).is_some_and(|rest| rest.starts_with('\\')))
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.contains(other) || other.contains(self)
    }
}

struct PendingRemoval {
    scope: RemovalScope,
    entry: CustomWallpaper,
    position: usize,
    result: mpsc::Receiver<IpcResponse>,
    reply: mpsc::Sender<IpcResponse>,
}

impl PendingRemoval {
    // The decoder is detached immediately. Commit metadata only when the worker finishes.
    fn finish(&self, config: &mut AppConfig) -> Option<IpcResponse> {
        let response = match self.result.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => IpcResponse::Error {
                message: "Wallpaper removal worker stopped unexpectedly.".into(),
            },
            Ok(response) => response,
        };
        if !config.custom_wallpapers.iter().any(|w| w.id == self.entry.id) {
            if matches!(response, IpcResponse::Ok) {
                config.prune_wallpaper_metadata(&self.entry.id);
            } else {
                let pos = self.position.min(config.custom_wallpapers.len());
                config.custom_wallpapers.insert(pos, self.entry.clone());
            }
        }
        Some(response)
    }
}

/// Validate startup wallpaper selections so a missing or corrupt video file NEVER leaves
/// a red error banner or stalls desktop rendering on startup — silently falls back to `starfield_nebula`.
fn sanitize_startup_wallpapers(config: &mut AppConfig) {
    let mut changed = false;

    let is_valid = |id: &str, cfg: &AppConfig| -> bool {
        if find_builtin(id).is_some() {
            return true;
        }
        let Some(cw) = cfg.custom_wallpapers.iter().find(|w| w.id == id) else {
            return false;
        };
        if !std::path::Path::new(&cw.path).is_file() {
            log::warn!(
                "Startup wallpaper '{}' missing on disk ('{}'); falling back to {}",
                cw.name,
                cw.path,
                DEFAULT_WALLPAPER_ID
            );
            return false;
        }
        match cw.kind {
            CustomWallpaperKind::Image => {
                return validate_wallpaper_asset(std::path::Path::new(&cw.path), &cw.kind).is_ok();
            }
            CustomWallpaperKind::Video | CustomWallpaperKind::YouTubeVideo => {
                if let Err(err) = verify_video_decodes(&cw.path) {
                    log::warn!(
                        "Startup wallpaper '{}' ('{}') failed decode check ({err}); falling back to {}",
                        cw.name,
                        cw.path,
                        DEFAULT_WALLPAPER_ID
                    );
                    return false;
                }
            }
            CustomWallpaperKind::Scene3D => {
                if let Err(err) = verify_gltf_loads(&cw.path) {
                    log::warn!(
                        "Startup 3D wallpaper '{}' ('{}') failed glTF check ({err}); falling back to {}",
                        cw.name,
                        cw.path,
                        DEFAULT_WALLPAPER_ID
                    );
                    return false;
                }
            }
            CustomWallpaperKind::Web3D | CustomWallpaperKind::Parallax3D => {}
        }
        true
    };

    if !is_valid(&config.active_wallpaper, config) {
        config.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
        changed = true;
    }

    let bad_monitors: Vec<String> = config
        .per_monitor_wallpapers
        .iter()
        .filter(|(_, wp_id)| !is_valid(wp_id, config))
        .map(|(mon, _)| mon.clone())
        .collect();
    for mon in bad_monitors {
        config.per_monitor_wallpapers.remove(&mon);
        changed = true;
    }

    if changed {
        let _ = config.save();
    }
}

/// Validate a wallpaper asset before it is registered in the library. Returns decoded video specs
/// for videos (so the caller does not have to probe twice) and a user-friendly error otherwise.
pub fn validate_wallpaper_asset(
    path: &std::path::Path,
    kind: &CustomWallpaperKind,
) -> std::result::Result<Option<VideoSpecs>, String> {
    if !path.is_file() {
        return Err(format!("Wallpaper file not found: {}", path.display()));
    }
    if !crate::engine::local_files::ordinary(path)
        || (kind.is_video() && !crate::config::is_supported_video_file(path))
        || (!kind.is_video() && crate::config::infer_wallpaper_kind_from_path(path, false) != *kind)
    {
        return Err("Choose a supported local wallpaper file of the selected type.".into());
    }
    let path_str = path.to_string_lossy();
    match kind {
        CustomWallpaperKind::Image => crate::engine::thumbnail::load_still(path)
            .map(|_| None)
            .map_err(|e| format!("Cannot load image ({e})")),
        CustomWallpaperKind::Video | CustomWallpaperKind::YouTubeVideo => probe_video_specs(&path_str)
            .map(Some)
            .map_err(|e| format!("This video file can't be played (corrupt or unsupported): {e}")),
        CustomWallpaperKind::Scene3D => verify_gltf_loads(&path_str)
            .map(|_| None)
            .map_err(|e| format!("This 3D model can't be loaded (corrupt or unsupported): {e}")),
        CustomWallpaperKind::Web3D => {
            let is_html = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"));
            if is_html {
                Ok(None)
            } else {
                Err("3D Web wallpapers must point to an .html entry file".to_string())
            }
        }
        CustomWallpaperKind::Parallax3D => {
            let raw = crate::engine::local_files::read_small(path, 1024 * 1024)
                .map_err(|e| format!("Can't read parallax scene manifest: {e}"))?;
            let manifest: ParallaxManifest = serde_json::from_slice(&raw)
                .map_err(|e| format!("Invalid parallax scene manifest: {e}"))?;
            let base = path.parent().unwrap_or(std::path::Path::new("."));
            let any_layer = manifest
                .layers
                .iter()
                .take(6).any(|l| crate::engine::local_files::inside(base, &base.join(&l.path)) && base.join(&l.path).is_file());
            if any_layer {
                Ok(None)
            } else {
                Err("Parallax scene has no readable image layers".to_string())
            }
        }
    }
}

// An unchanged video/still or an unavailable swapchain skips present(),
// so even an uncapped renderer needs a wait on those ticks.
fn frame_limit(requested: u32, transitioning: bool, drew: bool) -> u32 {
    if transitioning { 60 }
    else if requested == 0 && !drew { 120 }
    else { sanitize_fps_cap(requested) }
}

fn should_attempt_gpu_rebuild(
    device_lost: bool,
    last_attempt: Option<Instant>,
    now: Instant,
) -> bool {
    if !device_lost {
        return false;
    }
    last_attempt.is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_secs(2))
}

const WEB3D_CRASH_WINDOW: Duration = Duration::from_secs(60);
const WEB3D_MAX_REBUILDS_IN_WINDOW: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Web3DRecoveryAction {
    Rebuild,
    FallbackToDefault,
}

#[derive(Default)]
struct Web3DCrashGuard {
    crashes_by_wallpaper: HashMap<String, Vec<Instant>>,
}

impl Web3DCrashGuard {
    fn record_crash(&mut self, wallpaper_id: &str, now: Instant) -> Web3DRecoveryAction {
        let history = self
            .crashes_by_wallpaper
            .entry(wallpaper_id.to_string())
            .or_default();
        history.retain(|&t| now.saturating_duration_since(t) <= WEB3D_CRASH_WINDOW);
        history.push(now);
        if history.len() <= WEB3D_MAX_REBUILDS_IN_WINDOW {
            Web3DRecoveryAction::Rebuild
        } else {
            Web3DRecoveryAction::FallbackToDefault
        }
    }
}

/// Briefly wake any paused video decoder whose visible desktop surface does not yet have a
/// presented swapchain frame so `finish_frozen_videos` can present 1 freeze-frame before
/// returning to 0% GPU/CPU.
fn wake_unpresented_frozen_videos(
    renderer: &Renderer,
    video_slots: &HashMap<String, VideoSlot>,
    hidden: &HashSet<String>,
) -> bool {
    let mut waking_video = false;
    for slot in video_slots.values() {
        let needs_visible_frame = slot.surface_indices.iter().any(|&idx| {
            !renderer.has_presented_surface(idx)
                && renderer.surfaces.get(idx).is_some_and(|s| {
                    !hidden.contains(&s.monitor_name)
                        && (s.monitor_name != "SpanAll" || hidden.is_empty())
                })
        });
        if needs_visible_frame {
            slot.decoder.set_paused(false);
            waking_video = true;
        }
    }
    waking_video
}

/// Prepare a newly rebuilt `Renderer` while the engine is paused.
/// On visible freeze (`!can_release_vram`), render any immediately ready shaders/3D scenes,
/// kick off still loads, and briefly wake unpresented video decoders so `finish_frozen_videos`
/// presents one freeze-frame before unloading back to 0% GPU/CPU.
fn prepare_rebuilt_renderer_for_pause(
    renderer: &mut Renderer,
    video_slots: &HashMap<String, VideoSlot>,
    config: &AppConfig,
    can_release_vram: bool,
    hidden: &HashSet<String>,
) {
    if can_release_vram {
        renderer.release_vram_for_pause();
        return;
    }
    let _ = renderer.render_frame(config, hidden);
    if !wake_unpresented_frozen_videos(renderer, video_slots, hidden) {
        renderer.pause_visible_freeze();
    }
}

/// Transition a paused renderer into visible-freeze mode (e.g., exiting a fullscreen game onto
/// Battery or Manual Pause). If VRAM was previously released, rebuilds pipelines, renders ready
/// non-video surfaces, and wakes any visible unpresented video decoders for a single freeze-frame
/// instead of leaving video displays blank.
fn transition_paused_to_visible_freeze(
    renderer: &mut Renderer,
    video_slots: &HashMap<String, VideoSlot>,
    config: &AppConfig,
    occluded_monitors: &HashSet<String>,
) {
    let empty_mask = HashSet::new();
    let hidden = if config.monitor_layout == crate::config::MonitorLayout::SpanAll
        && !span_fully_covered(&renderer.monitors, occluded_monitors)
    {
        &empty_mask
    } else {
        occluded_monitors
    };
    if renderer.is_vram_released() {
        let _ = renderer.resume_from_pause();
        let _ = renderer.render_frame(config, hidden);
    }
    // Free GPU textures on occluded gaming monitors while leaving visible secondary
    // displays cleanly frozen on their last presented swapchain frame.
    if !hidden.is_empty() {
        renderer.release_occluded_monitor_vram(hidden);
    }
    if wake_unpresented_frozen_videos(renderer, video_slots, hidden) {
        return;
    }
    renderer.pause_visible_freeze();
    trim_working_set();
}

#[allow(clippy::too_many_arguments)]
fn recover_failed_web3d_surfaces(
    renderer: &mut Renderer,
    config: &mut AppConfig,
    video_slots: &mut HashMap<String, VideoSlot>,
    tray: &mut Option<SystemTray>,
    crash_guard: &mut Web3DCrashGuard,
    last_error: &mut Option<String>,
    paused: bool,
    can_release_vram: bool,
    hidden: &HashSet<String>,
    pause_reason: &str,
) -> bool {
    let failed = renderer.failed_web3d_surfaces();
    if failed.is_empty() {
        return false;
    }
    let now = Instant::now();
    let mut fell_back = false;
    let mut rebuilt_any = false;

    for (mon_name, wp_id) in failed {
        let action = crash_guard.record_crash(&wp_id, now);
        let wp_name = config
            .custom_wallpapers
            .iter()
            .find(|w| w.id == wp_id)
            .map(|w| w.name.clone())
            .unwrap_or_else(|| wp_id.clone());

        let should_fallback = match action {
            Web3DRecoveryAction::Rebuild => {
                log::warn!(
                    "WebView2 3D process failed on '{mon_name}' for '{wp_name}'; rebuilding Web3D surface..."
                );
                match renderer.apply_wallpaper(Some(&mon_name), &wp_id, config) {
                    Ok(()) => {
                        rebuilt_any = true;
                        false
                    }
                    Err(err) => {
                        log::error!(
                            "WebView2 3D rebuild failed on '{mon_name}' for '{wp_name}': {err}; falling back"
                        );
                        true
                    }
                }
            }
            Web3DRecoveryAction::FallbackToDefault => {
                log::error!(
                    "WebView2 3D wallpaper '{wp_name}' on '{mon_name}' crashed repeatedly; falling back to {DEFAULT_WALLPAPER_ID}"
                );
                true
            }
        };

        if should_fallback {
            let fallback_id = failed_selection(config, &mon_name, &wp_id);
            let _ = renderer.apply_wallpaper(Some(&mon_name), &fallback_id, config);
            *last_error = Some(format!(
                "Interactive 3D scene '{wp_name}' crashed repeatedly; switched to Starfield Nebula."
            ));
            fell_back = true;
        }
    }

    if fell_back {
        sync_video_decoders(renderer, video_slots, config, paused);
        if let Some(t) = tray.as_mut() {
            t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
            t.set_status_tooltip(&active_wallpaper_display_name(config), paused, pause_reason);
        }
        let _ = config.save();
    }

    if (rebuilt_any || fell_back) && paused {
        prepare_rebuilt_renderer_for_pause(renderer, video_slots, config, can_release_vram, hidden);
    }

    true
}

/// Complete single-frame presentation for video surfaces that were rebuilt during a visible pause,
/// then immediately re-pause & unload decoders back to 0% GPU / 0% CPU.
fn finish_frozen_videos(
    renderer: &mut Renderer,
    video_slots: &mut HashMap<String, VideoSlot>,
    config: &AppConfig,
    hidden: &HashSet<String>,
    deadline: &mut Option<Instant>,
) {
    if video_slots.values().all(|s| s.decoder.is_paused()) {
        *deadline = None;
        return;
    }
    let cap = *deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(3));
    let timed_out = Instant::now() >= cap;
    let slot_all_visible_presented = |r: &Renderer, indices: &[usize]| {
        indices.iter().all(|&idx| {
            r.has_presented_surface(idx)
                || r.surfaces.get(idx).is_none_or(|s| {
                    hidden.contains(&s.monitor_name)
                        || (s.monitor_name == "SpanAll" && !hidden.is_empty())
                })
        })
    };

    let mut uploaded = false;
    for (key, slot) in video_slots.iter_mut() {
        if slot.decoder.is_paused() {
            continue;
        }
        if timed_out
            || slot.decoder.last_error().is_some()
            || slot_all_visible_presented(renderer, &slot.surface_indices)
        {
            slot.decoder.set_paused(true);
            continue;
        }
        if slot.decoder.visit_newer(&mut slot.last_seq, |frame| {
            renderer.upload_shared_video_frame(key, &slot.surface_indices, frame, config, hidden);
        }) {
            uploaded = true;
        }
    }

    if uploaded {
        let mut skip = hidden.clone();
        for (idx, s) in renderer.surfaces.iter().enumerate() {
            if renderer.has_presented_surface(idx) {
                skip.insert(s.monitor_name.clone());
            }
        }
        let _ = renderer.render_frame(config, &skip);
        for slot in video_slots.values() {
            if !slot.decoder.is_paused()
                && slot_all_visible_presented(renderer, &slot.surface_indices)
            {
                slot.decoder.set_paused(true);
            }
        }
    }

    if video_slots.values().all(|s| s.decoder.is_paused()) {
        *deadline = None;
        let unload_deadline = Instant::now() + Duration::from_millis(80);
        for slot in video_slots.values() {
            let rem = unload_deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let _ = slot.decoder.wait_until_unloaded(rem);
        }
        renderer.pause_visible_freeze();
        trim_working_set();
    }
}

fn rebuild_renderer_after_device_lost(
    host: &mut DesktopHost,
    renderer: &mut Renderer,
    config: &AppConfig,
    video_slots: &mut HashMap<String, VideoSlot>,
    paused: bool,
    can_release_vram: bool,
    hidden: &HashSet<String>,
) -> Result<()> {
    log::warn!(
        "GPU device lost (driver reset / TDR / Win+Ctrl+Shift+B); rebuilding wgpu device & desktop surfaces..."
    );
    let new_host = discover_desktop_host().unwrap_or(*host);
    let new_renderer = Renderer::new(&new_host, config)?;
    *host = new_host;
    video_slots.clear();
    *renderer = new_renderer;
    sync_video_decoders(renderer, video_slots, config, paused);
    if paused {
        prepare_rebuilt_renderer_for_pause(renderer, video_slots, config, can_release_vram, hidden);
    } else {
        let _ = renderer.render_frame(config, hidden);
    }
    log::info!(
        "GPU device-lost recovery succeeded [mode: {} | monitors: {}]",
        renderer.attach_mode.label(),
        renderer.monitors.len()
    );
    Ok(())
}

fn ensure_desktop_attached(
    host: &mut DesktopHost,
    renderer: &mut Renderer,
    config: &AppConfig,
    video_slots: &mut HashMap<String, VideoSlot>,
    paused: bool,
    can_release_vram: bool,
    hidden: &HashSet<String>,
) -> bool {
    if !host.has_new_shell_layer() && renderer.ensure_surfaces_visible(host) {
        return false;
    }
    log::warn!("Desktop wallpaper host changed or lost (Explorer restart / Win+D); re-attaching...");
    if let Ok(new_host) = discover_desktop_host() {
        match renderer.reattach(&new_host, config) {
            Ok(new_renderer) => {
                *host = new_host;
                video_slots.clear();
                *renderer = new_renderer;
                sync_video_decoders(renderer, video_slots, config, paused);
                if paused {
                    prepare_rebuilt_renderer_for_pause(
                        renderer,
                        video_slots,
                        config,
                        can_release_vram,
                        hidden,
                    );
                }
                return true;
            }
            Err(err) => {
                log::warn!("Desktop re-attach renderer rebuild failed: {err}");
            }
        }
    }
    false
}

fn active_wallpaper_display_name(config: &AppConfig) -> String {
    if let Some(cw) = config
        .custom_wallpapers
        .iter()
        .find(|w| w.id == config.active_wallpaper)
    {
        return cw.name.clone();
    }
    find_builtin(&config.active_wallpaper)
        .map(|b| b.name.to_string())
        .unwrap_or_else(|| "Starfield Nebula".to_string())
}

#[cfg(test)]
pub(crate) fn merge_ui_settings(config: &mut AppConfig, new_cfg: AppConfig) {
    merge_ui_settings_with_mask(config, new_cfg, crate::ipc::PauseRulesMask::default());
}

pub(crate) fn merge_ui_settings_with_mask(
    config: &mut AppConfig,
    new_cfg: AppConfig,
    pause_rules: crate::ipc::PauseRulesMask,
) {
    // Merge UI-controlled settings cleanly without clobbering daemon-authoritative
    // active selections, tray-toggled auto-pause rules, or background-probed video specs.
    config.monitor_layout = new_cfg.monitor_layout;
    config.fps_cap = new_cfg.fps_cap;
    if pause_rules.pause_mode {
        config.pause_mode = new_cfg.pause_mode;
    }
    if pause_rules.keep_other_displays {
        config.keep_other_displays_running = new_cfg.keep_other_displays_running;
    }
    config.pause_on_battery = new_cfg.pause_on_battery;
    config.gpu_preference = new_cfg.gpu_preference;
    config.oled_pixel_shift = new_cfg.oled_pixel_shift;
    config.oled_idle = new_cfg.oled_idle;
    config.focus_blur = new_cfg.focus_blur;
    config.mouse_reactive = new_cfg.mouse_reactive;
    config.video_scaling = new_cfg.video_scaling;
    config.brightness = new_cfg.brightness;
    config.playback_speed = new_cfg.playback_speed;
    config.wallpapers_dir = new_cfg.wallpapers_dir;
    config.wallpaper_overrides = new_cfg.wallpaper_overrides;
    config.favorites = new_cfg.favorites;
    config.playlist_interval_mins = new_cfg.playlist_interval_mins;
    config.playlist_source = new_cfg.playlist_source;
    config.playlists = new_cfg.playlists;
    config.active_playlist_id = new_cfg.active_playlist_id;
    config.playlist_shuffle = new_cfg.playlist_shuffle;
    config.playlist_on_startup = new_cfg.playlist_on_startup;
    config.custom_catalog_urls = new_cfg.custom_catalog_urls;
    config.clock = new_cfg.clock;
    config.stats = new_cfg.stats;
    config.stats_all_displays = new_cfg.stats_all_displays;
    config.display_clocks = new_cfg.display_clocks;
    config.display_stats = new_cfg.display_stats;
    config.schedule = new_cfg.schedule;
    config.transition = new_cfg.transition;
    config.transition_style = new_cfg.transition_style;
    config.shortcuts = new_cfg.shortcuts;
    config.auto_update = new_cfg.auto_update;
    config.sync_static_wallpaper = new_cfg.sync_static_wallpaper;
    config.pause_apps = new_cfg.pause_apps;
    config.never_pause_apps = new_cfg.never_pause_apps;
    config.max_download_size_mb = new_cfg.max_download_size_mb;
    config.download_speed_limit_kbps = new_cfg.download_speed_limit_kbps;
    config.download_speed_auto_80 = new_cfg.download_speed_auto_80;
    config.download_speed_measured_mbps = new_cfg.download_speed_measured_mbps;
    config.youtube_cookies_browser = new_cfg.youtube_cookies_browser;
    config.sanitize_and_migrate();
}

enum MediaProbe {
    Specs(String, String),
    ActiveFiles(Vec<(String, String)>),
}

fn playlist_changed(current: &AppConfig, next: &AppConfig) -> bool {
    current.playlist_interval_mins != next.playlist_interval_mins
        || current.playlist_source != next.playlist_source
        || current.active_playlist_id != next.active_playlist_id
        || current.playlist_shuffle != next.playlist_shuffle
        || current.playlist_on_startup != next.playlist_on_startup
        || current.playlists != next.playlists
}

fn failed_selection(config: &mut AppConfig, name: &str, failed: &str) -> String {
    if config.per_monitor_wallpapers.get(name).map(String::as_str) == Some(failed) {
        config.per_monitor_wallpapers.remove(name);
    }
    if config.active_wallpaper == failed {
        config.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
    }
    config.wallpaper_for_monitor(name).to_string()
}

// Reserve before sending, including jobs queued behind a slow Media Foundation reader.
fn queue_missing_specs(
    library: &[CustomWallpaper],
    pending: &Mutex<HashSet<String>>,
    cooldown: &HashMap<String, Instant>,
    tx: &mpsc::Sender<MediaProbe>,
    limit: usize,
) {
    let mut ids = pending.lock().unwrap_or_else(|e| e.into_inner());
    let mut queued = 0;
    for item in library {
        if queued >= limit { break; }
        if !item.kind.is_video() || (item.video_width.is_some() && item.video_height.is_some())
            || cooldown.contains_key(&item.id) || !ids.insert(item.id.clone())
        {
            continue;
        }
        if tx.send(MediaProbe::Specs(item.id.clone(), item.path.clone())).is_err() {
            ids.remove(&item.id);
            break;
        }
        queued += 1;
    }
}

// None is an explicit all-display request. Never widen a missing target.
fn valid_target<'a>(
    requested: Option<&str>,
    span: bool,
    mut connected: impl Iterator<Item = &'a str>,
) -> bool {
    requested.is_none_or(|name| !span && connected.any(|id| id == name))
}

/// An All Displays change is a per-surface operation. An occluded monitor
/// keeps its resources asleep and catches up only when it becomes visible.
#[derive(Default)]
pub(crate) struct ScheduledDisplays {
    pending: HashSet<String>,
}

impl ScheduledDisplays {
    pub(crate) fn apply(
        &mut self,
        renderer: &mut Renderer,
        config: &mut AppConfig,
        hidden: &HashSet<String>,
        night: bool,
        boundary: bool,
    ) -> Result<bool, &'static str> {
        let schedule = &config.schedule;
        let id = &schedule.period(night).wallpaper;
        let mut visible = Vec::new();
        let mut connected = false;
        if boundary { self.pending.clear(); }
        for s in &renderer.surfaces {
            let name = &s.monitor_name;
            if !schedule.applies(name) { continue; }
            connected = true;
            let covered = if name == "SpanAll" { !hidden.is_empty() } else { hidden.contains(name) };
            if covered {
                if boundary && s.wallpaper_id != *id {
                    self.pending.insert(name.clone());
                }
                continue;
            }
            let catch_up = self.pending.remove(name) && config.wallpaper_for_monitor(name) == id;
            visible.push((name.clone(), (boundary || catch_up) && s.wallpaper_id != *id));
        }
        if !connected { return Err("Day / Night · Waiting for display"); }
        if visible.is_empty() { return Err("Day / Night · Target paused"); }

        let available = find_builtin(id).is_some() || config.custom_wallpapers.iter().any(|item| {
            let path = std::path::Path::new(&item.path);
            item.id == *id && path.is_file() && crate::engine::local_files::ordinary(path)
        });
        if !available { return Err("Day / Night · Wallpaper unavailable"); }
        let mut changed = false;
        for (name, needs_switch) in visible {
            if !needs_switch { continue; }
            renderer.apply_wallpaper(Some(&name), id, config).map_err(|err| {
                log::warn!("Scheduled wallpaper unavailable on {name}: {err}");
                "Day / Night · Wallpaper unavailable"
            })?;
            changed = true;
        }
        // This choice is derived from the saved schedule. Startup re-evaluates
        // local time, so it need not rewrite the user's config at a boundary.
        if boundary {
            if let Some(name) = &schedule.monitor {
                config.per_monitor_wallpapers.insert(name.clone(), id.clone());
            } else {
                config.active_wallpaper.clone_from(id);
                config.per_monitor_wallpapers.clear();
            }
        }
        Ok(changed)
    }
}

fn phase_status(schedule: &crate::automation::Schedule, night: bool) -> String {
    let next = schedule.period(!night).start;
    let phase = if night { "Night" } else { "Day" };
    format!("Day / Night · {phase} active · Next {:02}:{:02}", next/60, next%60)
}


pub fn run_daemon() -> Result<()> {
    let mut config = AppConfig::load();
    crate::engine::youtube::cleanup_stale_download_staging_dirs(&config.resolved_wallpapers_dir());
    if config.sync_wallpapers_folder() {
        let _ = config.save();
    }
    sanitize_startup_wallpapers(&mut config);

    // Optional Smart Playlist `On Startup` rotation (advances or shuffles once on daemon launch).
    let mut playlist_cycler = PlaylistCycler::new();
    if config.playlist_on_startup
        && !config.schedule.enabled
        && let Some(candidate) = playlist_cycler.pick_next(&config)
        && let Some(valid_next) = pick_valid_playlist_candidate(&config, &candidate)
    {
        config.active_wallpaper = valid_next;
        config.per_monitor_wallpapers.clear();
        let _ = config.save();
    }

    let mut host = discover_desktop_host().context("Desktop attachment discovery failed")?;
    let mut renderer =
        Renderer::new(&host, &config).context("wgpu renderer initialization failed")?;
    trim_working_set();
    let ipc = IpcServer::start().context("IPC server initialization failed")?;
    let build_id = current_build_id();

    let mut tray = match SystemTray::new(
        is_start_with_windows_enabled(),
        &config.custom_wallpapers,
        &config.active_wallpaper,
    ) {
        Ok(t) => Some(t),
        Err(err) => {
            log::warn!("System tray unavailable ({err}); continuing without tray icon");
            None
        }
    };

    let mut next_tray_retry = Instant::now() + Duration::from_secs(5);
    let mut shell_listener = match ShellEventListener::new() {
        Ok(l) => Some(l),
        Err(err) => {
            log::warn!("Shell event listener unavailable ({err}); relying on periodic health checks");
            None
        }
    };

    let sleeper = HighResSleeper::new();
    let mut activity = ActivityMonitor::new();
    let mut video_slots: HashMap<String, VideoSlot> = HashMap::new();
    sync_video_decoders(&renderer, &mut video_slots, &config, false);

    let mut ui_child = None;
    let mut studio_quit = None;
    let mut next_ui_check = Instant::now();
    let mut pause_sm = PauseStateMachine::new();
    let mut shortcuts = crate::automation::Registrations::default();
    shortcuts.install(config.shortcuts);
    let mut widgets_hidden = false;
    let mut timer = crate::automation::ScheduleTimer::default();
    let mut night = None;
    let mut schedule_status = String::from("Day / Night · Off");
    let mut scheduled = ScheduledDisplays::default();
    let mut tray_state: Option<(bool, String, (crate::config::PauseMode, bool))> = None;
    let mut check_on_resume = true;
    let mut last_auto_pause_all = false;
    let mut last_auto_reason = String::new();
    let mut last_paused_monitors: HashSet<String> = HashSet::new();
    let mut effective_paused = false;
    let mut effective_can_release_vram = false;
    let mut pause_reason = String::new();
    let mut last_error: Option<String> = None;
    let mut last_zorder_check = Instant::now();
    let mut frozen_video_deadline: Option<Instant> = None;
    let mut last_folder_sync = Instant::now();
    // At most one scan and one result, even when many clients poll status.
    let mut folder_job: Option<std::sync::mpsc::Receiver<crate::config::FolderScan>> = None;
    let mut removals = Vec::<PendingRemoval>::new();

    // Dedicated background metadata probe worker so `GetStatus` NEVER runs Media Foundation
    // synchronously on the render thread (eliminates 100-600ms frame freezes during folder sync).
    let (probe_req_tx, probe_req_rx) = mpsc::channel::<MediaProbe>();
    let (missing_tx, missing_rx) = mpsc::channel();
    let mut next_file_check = Some(Instant::now() + Duration::from_secs(10));
    let (probe_res_tx, probe_res_rx) = mpsc::channel::<(String, String, Option<VideoSpecs>)>();
    let probed_ids_inflight: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let mut failed_probes = HashMap::<String, Instant>::new();
    let probe_worker = std::thread::Builder::new()
        .name("ourwallpaper-meta-probe".to_string())
        .spawn(move || {
            while let Ok(probe) = probe_req_rx.recv() {
                let (id, path) = match probe {
                    MediaProbe::Specs(id, path) => (id, path),
                    MediaProbe::ActiveFiles(mut files) => {
                        files.retain(|(_, path)| crate::config::confirmed_missing(std::path::Path::new(path)));
                        let _ = missing_tx.send(files);
                        continue;
                    }
                };
                if shutdown_requested() { break; }
                let specs = probe_video_specs(&path).ok();
                let _ = probe_res_tx.send((id, path, specs));
            }
        })
        .ok();
    let mut startup_probe_pending = true;
    let mut trimmed_after_first_video = false;

    if let Some(ref t) = tray {
        t.set_status_tooltip(&active_wallpaper_display_name(&config), false, "");
    }

    // Optional hands-free background startup auto-update check + staging when opted in.
    if config.auto_update {
        let _ = std::thread::Builder::new()
            .name("ourwallpaper-auto-update-stage".to_string())
            .spawn(|| {
                if let Ok(crate::engine::updater::UpdateCheckResult::UpdateAvailable(rel)) =
                    crate::engine::updater::check_for_updates()
                {
                    log::info!(
                        "Auto-Update found OurWallpaper v{} ({}); downloading & staging in background...",
                        rel.version,
                        rel.asset_name
                    );
                    if let Err(err) = crate::engine::updater::download_and_stage_update(&rel, |_| {}) {
                        log::warn!("Background update staging failed: {err}");
                    }
                }
            });
    }

    let mut smoothed_fps = 0.0f32;
    let mut fps_frames = 0u32;
    let mut fps_window_start = Instant::now();
    let mut last_gpu_rebuild_attempt: Option<Instant> = None;
    let mut web3d_crash_guard = Web3DCrashGuard::default();

    log::info!(
        "OurWallpaper daemon active [mode: {} | monitors: {} | wallpaper: {} | RAM: {:.1} MB]",
        renderer.attach_mode.label(),
        renderer.monitors.len(),
        config.active_wallpaper,
        current_process_ram_mb()
    );

    while !shutdown_requested() {
        let frame_start = Instant::now();

        // 1. Pump Win32 window & tray messages.
        pump_win32_messages();

        // 2. Real-time shell event (`WM_DISPLAYCHANGE`, `WM_DPICHANGED`, `TaskbarCreated`)
        // plus periodic lightweight Explorer-restart, display hot-plug & Z-order check (every 1s).
        // Release the child process handle promptly, even if Studio is never reopened.
        if frame_start >= next_ui_check && let Some(listener) = &mut shell_listener {
            listener.refresh_session();
        }
        if frame_start >= next_ui_check {
            next_ui_check = frame_start + Duration::from_secs(1);
            if let Err(err) = check_studio(&mut ui_child, false) {
                log::error!("Studio health check failed: {err:#}");
            }
        }
        pause_sm.set_visibility(crate::platform::win32_desktop::desktop_visibility());
        let shell_changed = take_desktop_reattach_signal();
        let power_changed = crate::platform::win32_desktop::take_power_change();
        if shell_changed || power_changed {
            activity.refresh_shell();
        }
        // Explorer may not have a notification area yet during Windows login.
        if tray.is_none() && frame_start >= next_tray_retry {
            next_tray_retry = frame_start + Duration::from_secs(30);
            if let Ok(t) = SystemTray::new(
                is_start_with_windows_enabled(), &config.custom_wallpapers, &config.active_wallpaper,
            ) {
                t.set_paused_label(effective_paused);
                t.set_status_tooltip(&active_wallpaper_display_name(&config), effective_paused, &pause_reason);
                tray_state = None;
                tray = Some(t);
            }
        }
        if shell_changed || last_zorder_check.elapsed() >= Duration::from_secs(1) {
            last_zorder_check = Instant::now();
            recover_failed_web3d_surfaces(
                &mut renderer,
                &mut config,
                &mut video_slots,
                &mut tray,
                &mut web3d_crash_guard,
                &mut last_error,
                effective_paused,
                effective_can_release_vram,
                &last_paused_monitors,
                &pause_reason,
            );
            if ensure_desktop_attached(
                &mut host,
                &mut renderer,
                &config,
                &mut video_slots,
                effective_paused,
                effective_can_release_vram,
                &last_paused_monitors,
            ) {
                last_paused_monitors.clear();
            }
            if effective_paused && effective_can_release_vram && !renderer.is_vram_released() {
                renderer.release_vram_for_pause();
            }
        }

        // Drain any completed background video spec probes non-blockingly (zero render-thread I/O stall).
        let mut specs_updated = false;
        while let Ok((wp_id, path, maybe_specs)) = probe_res_rx.try_recv() {
            // Hold the reservation until the daemon has consumed the result.
            // Otherwise a concurrent library refresh can queue the same clip again.
            probed_ids_inflight.lock().unwrap_or_else(|e| e.into_inner()).remove(&wp_id);
            if maybe_specs.is_none() {
                failed_probes.insert(wp_id.clone(), Instant::now() + Duration::from_secs(60));
            }
            if let Some(specs) = maybe_specs
                && let Some(cw) = config
                    .custom_wallpapers
                    .iter_mut()
                    .find(|w| w.id == wp_id && w.path == path && w.kind.is_video())
            {
                cw.video_width = Some(specs.width);
                cw.video_height = Some(specs.height);
                cw.video_fps = Some(specs.fps);
                cw.file_size_bytes = Some(specs.file_size_bytes);
                specs_updated = true;
            }
        }
        if specs_updated {
            let _ = config.save();
        }

        // 3. Handle System Tray actions.
        let mut tray_actions = tray
            .as_ref()
            .map(|t| t.poll_actions())
            .unwrap_or_default();
        shortcuts.drain(&mut tray_actions);
        for action in tray_actions {
            match action {
                TrayAction::OpenUi => {
                    if let Err(err) = spawn_ui_process(&mut ui_child) {
                        log::error!("{err:#}");
                        last_error = Some(err.to_string());
                    }
                }
                TrayAction::ToggleWidgets => widgets_hidden = !widgets_hidden,
                TrayAction::TogglePause => {
                    let now_paused = pause_sm.toggle(last_auto_pause_all, &last_auto_reason);
                    let (_, _, next_reason) = pause_sm.evaluate(
                        last_auto_pause_all,
                        effective_can_release_vram,
                        &last_auto_reason,
                    );
                    if let Some(ref t) = tray {
                        t.set_paused_label(now_paused);
                        t.set_status_tooltip(
                            &active_wallpaper_display_name(&config),
                            now_paused,
                            &next_reason,
                        );
                    }
                }
                TrayAction::SelectWallpaper(wp_id) => {
                    let prev_active = config.active_wallpaper.clone();
                    let prev_per_mon = config.per_monitor_wallpapers.clone();
                    if ensure_desktop_attached(
                        &mut host,
                        &mut renderer,
                        &config,
                        &mut video_slots,
                        effective_paused,
                        effective_can_release_vram,
                        &last_paused_monitors,
                    ) {
                        last_paused_monitors.clear();
                    }
                    config.active_wallpaper = wp_id.clone();
                    config.per_monitor_wallpapers.clear();
                    if let Err(err) = renderer.apply_wallpaper(None, &wp_id, &config) {
                        config.active_wallpaper = prev_active;
                        config.per_monitor_wallpapers = prev_per_mon;
                        last_error = Some(err.to_string());
                        if let Some(ref mut t) = tray {
                            t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
                            t.set_paused_label(effective_paused);
                        }
                    } else {
                        last_error = None;
                        pause_sm.clear_manual_pause();
                        effective_paused = false;
                        effective_can_release_vram = false;
                        pause_reason.clear();
                        sync_video_decoders(&renderer, &mut video_slots, &config, false);
                        playlist_cycler.reset(Instant::now());
                        for slot in video_slots.values() {
                            slot.decoder.set_paused(false);
                        }
                        activity.invalidate();
                        if let Some(ref mut t) = tray {
                            t.set_paused_label(false);
                            t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
                            t.set_status_tooltip(&active_wallpaper_display_name(&config), false, "");
                        }
                        let _ = config.save();
                        if config.sync_static_wallpaper {
                            trigger_static_sync_async(&renderer, config.clone(), config.active_wallpaper.clone());
                        }
                    }
                }
                TrayAction::NextWallpaper => {
                    let all_builtins = builtin_ids();
                    if let Some(next) = pick_next_cycle_wallpaper(&config, &all_builtins) {
                        let prev_active = config.active_wallpaper.clone();
                        let prev_per_mon = config.per_monitor_wallpapers.clone();
                        if ensure_desktop_attached(
                            &mut host,
                            &mut renderer,
                            &config,
                            &mut video_slots,
                            effective_paused,
                            effective_can_release_vram,
                            &last_paused_monitors,
                        ) {
                            last_paused_monitors.clear();
                        }
                        config.active_wallpaper = next.clone();
                        config.per_monitor_wallpapers.clear();
                        if let Err(err) = renderer.apply_wallpaper(None, &next, &config) {
                            config.active_wallpaper = prev_active;
                            config.per_monitor_wallpapers = prev_per_mon;
                            last_error = Some(err.to_string());
                            if let Some(ref mut t) = tray {
                                t.sync_wallpapers(
                                    &config.custom_wallpapers,
                                    &config.active_wallpaper,
                                );
                                t.set_paused_label(effective_paused);
                            }
                        } else {
                            last_error = None;
                            pause_sm.clear_manual_pause();
                            effective_paused = false;
                            effective_can_release_vram = false;
                            pause_reason.clear();
                            sync_video_decoders(&renderer, &mut video_slots, &config, false);
                            playlist_cycler.reset(Instant::now());
                            for slot in video_slots.values() {
                                slot.decoder.set_paused(false);
                            }
                            activity.invalidate();
                            if let Some(ref mut t) = tray {
                                t.set_paused_label(false);
                                t.sync_wallpapers(
                                    &config.custom_wallpapers,
                                    &config.active_wallpaper,
                                );
                                t.set_status_tooltip(
                                    &active_wallpaper_display_name(&config),
                                    false,
                                    "",
                                );
                            }
                            let _ = config.save();
                            if config.sync_static_wallpaper {
                                trigger_static_sync_async(
                                    &renderer,
                                    config.clone(),
                                    config.active_wallpaper.clone(),
                                );
                            }
                        }
                    }
                }
                action @ (TrayAction::SetPauseMode(_) | TrayAction::KeepOtherDisplays(_)) => {
                    match action {
                        TrayAction::SetPauseMode(mode) => config.pause_mode = mode,
                        TrayAction::KeepOtherDisplays(keep) => config.keep_other_displays_running = keep,
                        _ => {}
                    }
                    activity.invalidate();
                    if let Err(err) = config.save() {
                        last_error = Some(err.to_string());
                    }
                }
                TrayAction::ToggleStartWithWindows(enabled) => {
                    if let Err(err) = set_start_with_windows(enabled) {
                        last_error = Some(err.to_string());
                        if let Some(ref t) = tray {
                            t.set_startup_checked(is_start_with_windows_enabled());
                        }
                    }
                }
                TrayAction::Exit => {
                    studio_quit.get_or_insert_with(|| StudioQuit::new(Instant::now()));
                }
            }
        }
        if let Some(quit) = &mut studio_quit
            && quit.poll(CONTROL_PANEL_TITLE, &mut ui_child, Instant::now())
        {
            request_shutdown();
        }

        if let Some(rx) = &folder_job {
            match rx.try_recv() {
                Ok(scan) if removals.is_empty() => {
                    folder_job = None;
                    let prev_active = config.active_wallpaper.clone();
                    let prev_per_mon = config.per_monitor_wallpapers.clone();
                    let synced = scan.merge(&mut config);
                    failed_probes.retain(|_, deadline| *deadline > frame_start);
                    queue_missing_specs(&config.custom_wallpapers, &probed_ids_inflight, &failed_probes, &probe_req_tx, 16);
                    if synced {
                        let _ = config.save();
                        if config.active_wallpaper != prev_active
                            || config.per_monitor_wallpapers != prev_per_mon
                        {
                            let mons: Vec<String> = renderer
                                .surfaces
                                .iter()
                                .map(|s| s.monitor_name.clone())
                                .collect();
                            for mon in mons {
                                let want = config.wallpaper_for_monitor(&mon).to_string();
                                let cur = renderer
                                    .surfaces
                                    .iter()
                                    .find(|s| s.monitor_name == mon)
                                    .map(|s| s.wallpaper_id.as_str());
                                if cur != Some(want.as_str()) {
                                    let _ = renderer.apply_wallpaper(
                                        Some(&mon),
                                        &want,
                                        &config,
                                    );
                                }
                            }
                        }
                        sync_video_decoders(
                            &renderer,
                            &mut video_slots,
                            &config,
                            effective_paused,
                        );
                        if let Some(ref mut t) = tray {
                            t.sync_wallpapers(
                                &config.custom_wallpapers,
                                &config.active_wallpaper,
                            );
                            t.set_status_tooltip(
                                &active_wallpaper_display_name(&config),
                                effective_paused,
                                &pause_reason,
                            );
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                _ => folder_job = None,
            }
        }

        removals.retain(|job| {
            let Some(mut response) = job.finish(&mut config) else { return true };
            if let Some(t) = tray.as_mut() {
                t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
            }
            if let Err(err) = config.save() {
                let action = if matches!(response, IpcResponse::Ok) {
                    "Wallpaper removed"
                } else {
                    "Removal failed"
                };
                response = IpcResponse::Error {
                    message: format!("{action}. Could not save the library: {err}"),
                };
            }
            let _ = job.reply.send(response);
            false
        });

        // 4. Process inbound IPC commands from the Control Panel UI.
        while let Ok(cmd) = ipc.rx.try_recv() {
            let reply = match cmd.request {
                IpcRequest::Ping => IpcResponse::Ok,
                // The connection thread serves these. Only a surplus watcher gets here.
                IpcRequest::WatchPreviews => IpcResponse::Error {
                    message: "Too many live preview connections".into(),
                },
                IpcRequest::OpenUi => match spawn_ui_process(&mut ui_child) {
                    Ok(()) => IpcResponse::Ok,
                    Err(err) => {
                        let msg = format!("{err:#}");
                        log::error!("{msg}");
                        IpcResponse::Error { message: msg }
                    }
                },
                request @ (IpcRequest::GetStatus | IpcRequest::GetHudStatus) => {
                    if matches!(request, IpcRequest::GetStatus) && removals.is_empty()
                        && folder_job.is_none() && last_folder_sync.elapsed() >= Duration::from_secs(4)
                    {
                        last_folder_sync = Instant::now();
                        let snapshot = config.clone();
                        let (tx, rx) = std::sync::mpsc::sync_channel(1);
                        if std::thread::Builder::new().name("folder-scan".into()).spawn(move || {
                            let _ = tx.send(crate::config::FolderScan::run(snapshot));
                        }).is_ok() {
                            folder_job = Some(rx);
                        }
                    }
                    let (reported_paused, _, reported_reason) = pause_sm.evaluate(
                        last_auto_pause_all,
                        effective_can_release_vram,
                        &last_auto_reason,
                    );
                    let telemetry = DaemonTelemetry {
                        shortcut_issues: shortcuts.issues,
                        widgets_hidden,
                        schedule_status: schedule_status.clone(),
                        hud_text: renderer.hud_text(),
                        displayed_wallpapers: renderer.surfaces.iter()
                            .map(|s| (s.monitor_name.clone(), s.wallpaper_id.clone())).collect(),
                        ram_mb: current_process_ram_mb(),
                        fps: if reported_paused { 0.0 } else { smoothed_fps },
                        state: if reported_paused {
                            EngineRunState::Paused
                        } else {
                            EngineRunState::Rendering
                        },
                        pause_reason: reported_reason,
                        active_wallpaper: config.active_wallpaper.clone(),
                        vram_mode: renderer.vram_mode_label_for(reported_paused).to_string(),
                        attach_mode: renderer.attach_mode,
                        monitors: renderer.monitors.clone(),
                        paused_monitors: activity.covered_monitors(pause_sm.is_auto_suppressed()),
                        video_frames_rendered: renderer.video_frames_rendered,
                        shader_frames_rendered: renderer.shader_frames_rendered,
                        build_id: build_id.clone(),
                        last_error: last_error.clone(),
                        start_with_windows: is_start_with_windows_enabled(),
                        config: config.clone(),
                    };
                    IpcResponse::Status {
                        telemetry: Box::new(telemetry),
                    }
                }
                IpcRequest::SetWallpaper {
                    monitor,
                    wallpaper_id,
                } => 'apply: {
                    let prev_active = config.active_wallpaper.clone();
                    let prev_per_mon = config.per_monitor_wallpapers.clone();
                    if ensure_desktop_attached(
                        &mut host,
                        &mut renderer,
                        &config,
                        &mut video_slots,
                        effective_paused,
                        effective_can_release_vram,
                        &last_paused_monitors,
                    ) {
                        last_paused_monitors.clear();
                    }
                    if !valid_target(
                        monitor.as_deref(),
                        config.monitor_layout == crate::config::MonitorLayout::SpanAll,
                        renderer.surfaces.iter().map(|s| s.monitor_name.as_str()),
                    ) {
                        break 'apply IpcResponse::Error {
                            message: "The selected display is no longer available. Choose a display and try again.".into(),
                        };
                    }
                    let effective_monitor = monitor;
                    if let Some(ref mon) = effective_monitor {
                        config
                            .per_monitor_wallpapers
                            .insert(mon.clone(), wallpaper_id.clone());
                    } else {
                        config.active_wallpaper = wallpaper_id.clone();
                        config.per_monitor_wallpapers.clear();
                    }
                    match renderer.apply_wallpaper(effective_monitor.as_deref(), &wallpaper_id, &config) {
                        Ok(()) => {
                            last_error = None;
                            pause_sm.clear_manual_pause();
                            effective_paused = false;
                            effective_can_release_vram = false;
                            pause_reason.clear();
                            sync_video_decoders(&renderer, &mut video_slots, &config, false);
                            playlist_cycler.reset(Instant::now());
                            for slot in video_slots.values() {
                                slot.decoder.set_paused(false);
                            }
                            activity.invalidate();
                            if let Some(ref mut t) = tray {
                                t.set_paused_label(false);
                                t.sync_wallpapers(
                                    &config.custom_wallpapers,
                                    &config.active_wallpaper,
                                );
                                t.set_status_tooltip(
                                    &active_wallpaper_display_name(&config),
                                    false,
                                    "",
                                );
                            }
                            let result = persist_applied_wallpaper(&config, &crate::config::config_file_path());
                            if config.sync_static_wallpaper {
                                trigger_static_sync_async(&renderer, config.clone(), wallpaper_id.clone());
                            }
                            log::info!(
                                "Applied wallpaper '{}' (target={:?})",
                                wallpaper_id,
                                effective_monitor
                            );
                            result
                        }
                        Err(err) => {
                            // Roll back config so a failed switch never corrupts saved/active selection.
                            config.active_wallpaper = prev_active;
                            config.per_monitor_wallpapers = prev_per_mon;
                            if let Some(ref mut t) = tray {
                                t.sync_wallpapers(
                                    &config.custom_wallpapers,
                                    &config.active_wallpaper,
                                );
                                t.set_paused_label(effective_paused);
                            }
                            let msg = err.to_string();
                            last_error = Some(msg.clone());
                            IpcResponse::Error { message: msg }
                        }
                    }
                }
                IpcRequest::NextWallpaper => {
                    let all_builtins = builtin_ids();
                    if let Some(next) = pick_next_cycle_wallpaper(&config, &all_builtins) {
                        let prev_active = config.active_wallpaper.clone();
                        let prev_per_mon = config.per_monitor_wallpapers.clone();
                        if ensure_desktop_attached(
                            &mut host,
                            &mut renderer,
                            &config,
                            &mut video_slots,
                            effective_paused,
                            effective_can_release_vram,
                            &last_paused_monitors,
                        ) {
                            last_paused_monitors.clear();
                        }
                        config.active_wallpaper = next.clone();
                        config.per_monitor_wallpapers.clear();
                        match renderer.apply_wallpaper(None, &next, &config) {
                            Ok(()) => {
                                last_error = None;
                                pause_sm.clear_manual_pause();
                                effective_paused = false;
                                effective_can_release_vram = false;
                                pause_reason.clear();
                                sync_video_decoders(&renderer, &mut video_slots, &config, false);
                                playlist_cycler.reset(Instant::now());
                                for slot in video_slots.values() {
                                    slot.decoder.set_paused(false);
                                }
                                activity.invalidate();
                                if let Some(ref mut t) = tray {
                                    t.set_paused_label(false);
                                    t.sync_wallpapers(
                                        &config.custom_wallpapers,
                                        &config.active_wallpaper,
                                    );
                                    t.set_status_tooltip(
                                        &active_wallpaper_display_name(&config),
                                        false,
                                        "",
                                    );
                                }
                                let result = persist_applied_wallpaper(&config, &crate::config::config_file_path());
                                if config.sync_static_wallpaper {
                                    trigger_static_sync_async(
                                        &renderer,
                                        config.clone(),
                                        config.active_wallpaper.clone(),
                                    );
                                }
                                result
                            }
                            Err(err) => {
                                config.active_wallpaper = prev_active;
                                config.per_monitor_wallpapers = prev_per_mon;
                                if let Some(ref mut t) = tray {
                                    t.sync_wallpapers(
                                        &config.custom_wallpapers,
                                        &config.active_wallpaper,
                                    );
                                    t.set_paused_label(effective_paused);
                                }
                                let msg = err.to_string();
                                last_error = Some(msg.clone());
                                IpcResponse::Error { message: msg }
                            }
                        }
                    } else {
                        IpcResponse::Ok
                    }
                }
                IpcRequest::ToggleWidgets => {
                    widgets_hidden = !widgets_hidden;
                    IpcResponse::Ok
                }
                IpcRequest::CyclePlaylistNow => {
                    if let Some(next_id) = pick_next_valid_playlist_wallpaper(&config) {
                        let prev_active = config.active_wallpaper.clone();
                        let prev_per_mon = config.per_monitor_wallpapers.clone();
                        if ensure_desktop_attached(
                            &mut host,
                            &mut renderer,
                            &config,
                            &mut video_slots,
                            effective_paused,
                            effective_can_release_vram,
                            &last_paused_monitors,
                        ) {
                            last_paused_monitors.clear();
                        }
                        config.active_wallpaper = next_id.clone();
                        config.per_monitor_wallpapers.clear();
                        match renderer.apply_wallpaper(None, &next_id, &config) {
                            Ok(()) => {
                                last_error = None;
                                pause_sm.clear_manual_pause();
                                effective_paused = false;
                                effective_can_release_vram = false;
                                pause_reason.clear();
                                sync_video_decoders(&renderer, &mut video_slots, &config, false);
                                playlist_cycler.reset(Instant::now());
                                for slot in video_slots.values() {
                                    slot.decoder.set_paused(false);
                                }
                                activity.invalidate();
                                if let Some(ref mut t) = tray {
                                    t.set_paused_label(false);
                                    t.sync_wallpapers(
                                        &config.custom_wallpapers,
                                        &config.active_wallpaper,
                                    );
                                    t.set_status_tooltip(
                                        &active_wallpaper_display_name(&config),
                                        false,
                                        "",
                                    );
                                }
                                let result = persist_applied_wallpaper(&config, &crate::config::config_file_path());
                                if config.sync_static_wallpaper {
                                    trigger_static_sync_async(
                                        &renderer,
                                        config.clone(),
                                        config.active_wallpaper.clone(),
                                    );
                                }
                                result
                            }
                            Err(err) => {
                                config.active_wallpaper = prev_active;
                                config.per_monitor_wallpapers = prev_per_mon;
                                if let Some(ref mut t) = tray {
                                    t.sync_wallpapers(
                                        &config.custom_wallpapers,
                                        &config.active_wallpaper,
                                    );
                                    t.set_paused_label(effective_paused);
                                }
                                IpcResponse::Error {
                                    message: err.to_string(),
                                }
                            }
                        }
                    } else {
                        IpcResponse::Ok
                    }
                }
                IpcRequest::ToggleFavorite { wallpaper_id } => {
                    match save_library_edit(&mut config, &crate::config::config_file_path(), |cfg| {
                        Ok(cfg.toggle_favorite(&wallpaper_id))
                    }) {
                        Ok(_) => IpcResponse::Ok,
                        Err(message) => IpcResponse::Error { message },
                    }
                }
                IpcRequest::TogglePause => {
                    let now_paused = pause_sm.toggle(last_auto_pause_all, &last_auto_reason);
                    let (_, _, next_reason) = pause_sm.evaluate(
                        last_auto_pause_all,
                        effective_can_release_vram,
                        &last_auto_reason,
                    );
                    if let Some(ref t) = tray {
                        t.set_paused_label(now_paused);
                        t.set_status_tooltip(
                            &active_wallpaper_display_name(&config),
                            now_paused,
                            &next_reason,
                        );
                    }
                    IpcResponse::Ok
                }
                IpcRequest::SetPaused { paused } => {
                    pause_sm.set_manual(paused, last_auto_pause_all, &last_auto_reason);
                    let (now_paused, _, next_reason) = pause_sm.evaluate(
                        last_auto_pause_all,
                        effective_can_release_vram,
                        &last_auto_reason,
                    );
                    if let Some(ref t) = tray {
                        t.set_paused_label(now_paused);
                        t.set_status_tooltip(
                            &active_wallpaper_display_name(&config),
                            now_paused,
                            &next_reason,
                        );
                    }
                    IpcResponse::Ok
                }
                IpcRequest::SetStartWithWindows { enabled } => {
                    match set_start_with_windows(enabled) {
                        Ok(()) => {
                            if let Some(ref t) = tray {
                                t.set_startup_checked(enabled);
                            }
                            IpcResponse::Ok
                        }
                        Err(err) => IpcResponse::Error {
                            message: err.to_string(),
                        },
                    }
                }
                IpcRequest::PreviewFraming { wallpaper_id, framing } => {
                    // Never mutate persisted settings, reopen a decoder or rebuild
                    // tray entries for intermediate pointer positions.
                    renderer.framing_preview = Some((wallpaper_id, framing.sanitized(), Instant::now()));
                    IpcResponse::Ok
                }
                IpcRequest::UpdateConfig {
                    config: new_cfg,
                    pause_rules,
                } => {
                    renderer.framing_preview = None;
                    let new_cfg = *new_cfg;
                    let rules_changed = (pause_rules.pause_mode
                        && config.pause_mode != new_cfg.pause_mode)
                        || (pause_rules.keep_other_displays
                            && config.keep_other_displays_running
                                != new_cfg.keep_other_displays_running)
                        || config.pause_on_battery != new_cfg.pause_on_battery
                        || config.pause_apps != new_cfg.pause_apps
                        || config.never_pause_apps != new_cfg.never_pause_apps;
                    let prev_layout = config.monitor_layout;
                    let cap_changed = (config.fps_cap == 0) != (new_cfg.fps_cap == 0);
                    let prev_gpu = config.gpu_preference;
                    let layout_changed = new_cfg.monitor_layout != config.monitor_layout
                        || new_cfg.gpu_preference != prev_gpu;
                    let old_dir = config.resolved_wallpapers_dir();
                    let new_dir = new_cfg.resolved_wallpapers_dir();
                    let folder_changed = new_cfg.wallpapers_dir != config.wallpapers_dir;
                    let prev_active = config.active_wallpaper.clone();
                    let prev_per_mon = config.per_monitor_wallpapers.clone();

                    let prev_sync_static = config.sync_static_wallpaper;
                    if new_cfg.shortcuts != config.shortcuts {
                        shortcuts.install(new_cfg.shortcuts);
                    }
                    if renderer.monitors.iter().any(|m| {
                        let before = config.widgets_for(m.widget_id(), m.is_primary);
                        let after = new_cfg.widgets_for(m.widget_id(), m.is_primary);
                        before.0.enabled != after.0.enabled || before.1.enabled != after.1.enabled
                    }) {
                        widgets_hidden = false;
                    }
                    if playlist_changed(&config, &new_cfg)
                    {
                        playlist_cycler.reset(Instant::now());
                    }
                    if new_cfg.schedule != config.schedule || layout_changed {
                        timer.invalidate();
                        scheduled.pending.clear();
                        night = None;
                        playlist_cycler.reset(Instant::now());
                    }
                    merge_ui_settings_with_mask(&mut config, new_cfg, pause_rules);
                    if prev_sync_static && !config.sync_static_wallpaper {
                        cancel_static_sync();
                    }
                    if !prev_sync_static && config.sync_static_wallpaper {
                        trigger_static_sync_async(&renderer, config.clone(), config.active_wallpaper.clone());
                    }

                    if folder_changed {
                        let _ = config.switch_wallpapers_dir(&old_dir, &new_dir);
                    }
                    sync_video_decoders(&renderer, &mut video_slots, &config, effective_paused);
                    if folder_changed
                        && !layout_changed
                        && (config.active_wallpaper != prev_active
                            || config.per_monitor_wallpapers != prev_per_mon)
                    {
                        let mons: Vec<String> = renderer
                            .surfaces
                            .iter()
                            .map(|s| s.monitor_name.clone())
                            .collect();
                        for mon in mons {
                            let want = config.wallpaper_for_monitor(&mon).to_string();
                            let _ = renderer.apply_wallpaper(Some(&mon), &want, &config);
                        }
                        sync_video_decoders(&renderer, &mut video_slots, &config, effective_paused);
                    }
                    if let Some(ref mut t) = tray {
                        t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
                        t.set_status_tooltip(
                            &active_wallpaper_display_name(&config),
                            effective_paused,
                            &pause_reason,
                        );
                    }
                    // Tuning and favorite changes must not reset the pause debounce timer.
                    if rules_changed || layout_changed {
                        activity.invalidate();
                    }
                    let mut layout_error = None;
                    if layout_changed {
                        let candidate_host = discover_desktop_host().unwrap_or(host);
                        match renderer.reattach(&candidate_host, &config) {
                            Ok(new_renderer) => {
                                host = candidate_host;
                                video_slots.clear();
                                renderer = new_renderer;
                                let hidden_snapshot = last_paused_monitors.clone();
                                last_paused_monitors.clear();
                                sync_video_decoders(
                                    &renderer,
                                    &mut video_slots,
                                    &config,
                                    effective_paused,
                                );
                                if effective_paused {
                                    prepare_rebuilt_renderer_for_pause(
                                        &mut renderer,
                                        &video_slots,
                                        &config,
                                        effective_can_release_vram,
                                        &hidden_snapshot,
                                    );
                                }
                                last_error = None;
                            }
                            Err(err) => {
                                config.monitor_layout = prev_layout;
                                config.gpu_preference = prev_gpu;
                                layout_error =
                                    Some(format!("Failed to rebuild monitor layout: {err}"));
                            }
                        }
                    }
                    if cap_changed && (!layout_changed || layout_error.is_some()) {
                        renderer.sync_present_mode(config.fps_cap);
                    }
                    // Persist the final layout only once, after a successful rebuild or rollback.
                    if let Err(err) = config.save() {
                        let message = format!("Failed to save settings: {err:#}");
                        log::warn!("{message}");
                        IpcResponse::Error { message }
                    } else if let Some(message) = layout_error {
                        last_error = Some(message.clone());
                        IpcResponse::Error { message }
                    } else {
                        IpcResponse::Ok
                    }
                }
                IpcRequest::ImportVideo {
                    name,
                    path,
                    from_youtube,
                    source_label,
                    kind,
                    monitor,
                    apply,
                } => 'import: {
                    let candidate = RemovalScope::new(&path, false);
                    if removals.iter().any(|job| job.scope.overlaps(&candidate)) {
                        break 'import IpcResponse::Error {
                            message: "This wallpaper is still being removed. Try again when removal finishes.".into(),
                        };
                    }
                    let path_ref = std::path::Path::new(&path);
                    let resolved_kind = kind
                        .unwrap_or_else(|| infer_wallpaper_kind_from_path(path_ref, from_youtube));
                    // Validate BEFORE registering so corrupt / truncated / fake assets never land in the
                    // library, never become the active wallpaper, and never trigger a black-screen fallback.
                    let probed_specs = match validate_wallpaper_asset(path_ref, &resolved_kind) {
                        Ok(specs) => specs,
                        Err(message) => {
                            log::warn!("Rejected wallpaper import '{path}': {message}");
                            break 'import IpcResponse::Error { message };
                        }
                    };
                    {
                        let clean_name = if name.trim().is_empty() {
                            path_ref
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("Wallpaper")
                                .to_string()
                        } else {
                            name.trim().to_string()
                        };
                        let description = source_label
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| match resolved_kind {
                                CustomWallpaperKind::Scene3D => "Local 3D Model (.glb/.gltf)".to_string(),
                                CustomWallpaperKind::Web3D => "Interactive 3D WebGL Scene".to_string(),
                                CustomWallpaperKind::Parallax3D => "3D Parallax Scene".to_string(),
                                CustomWallpaperKind::YouTubeVideo => "Imported from Video URL".to_string(),
                                CustomWallpaperKind::Image => "Local image".to_string(),
                                CustomWallpaperKind::Video => "Local hardware-accelerated video".to_string(),
                            });

                        let (video_width, video_height, video_fps, file_size_bytes) =
                            if let Some(specs) = probed_specs {
                                (
                                    Some(specs.width),
                                    Some(specs.height),
                                    Some(specs.fps),
                                    Some(specs.file_size_bytes),
                                )
                            } else {
                                (
                                    None,
                                    None,
                                    None,
                                    std::fs::metadata(path_ref).ok().map(|m| m.len()),
                                )
                            };

                        let target_key = normalize_path_key(&path);
                        let id = if let Some(pos) = config
                            .custom_wallpapers
                            .iter()
                            .position(|w| normalize_path_key(&w.path) == target_key)
                        {
                            // Update custom display name and move to front (newest first).
                            let mut existing = config.custom_wallpapers.remove(pos);
                            existing.name = clean_name.clone();
                            existing.kind = resolved_kind.clone();
                            existing.description = description;
                            existing.video_width = video_width;
                            existing.video_height = video_height;
                            existing.video_fps = video_fps;
                            existing.file_size_bytes = file_size_bytes;
                            let existing_id = existing.id.clone();
                            config.custom_wallpapers.insert(0, existing);
                            existing_id
                        } else {
                            let new_id = deterministic_file_wallpaper_id(&path);
                            config.custom_wallpapers.insert(
                                0,
                                CustomWallpaper {
                                    id: new_id.clone(),
                                    name: clean_name.clone(),
                                    kind: resolved_kind.clone(),
                                    path: path.clone(),
                                    description,
                                    video_width,
                                    video_height,
                                    video_fps,
                                    file_size_bytes,
                                },
                            );
                            new_id
                        };

                        if apply {
                            let prev_active = config.active_wallpaper.clone();
                            let prev_per_mon = config.per_monitor_wallpapers.clone();
                            if ensure_desktop_attached(
                                &mut host,
                                &mut renderer,
                                &config,
                                &mut video_slots,
                                effective_paused,
                                effective_can_release_vram,
                                &last_paused_monitors,
                            ) {
                                last_paused_monitors.clear();
                            }
                            if !valid_target(
                                monitor.as_deref(),
                                config.monitor_layout == crate::config::MonitorLayout::SpanAll,
                                renderer.surfaces.iter().map(|s| s.monitor_name.as_str()),
                            ) {
                                if let Some(t) = tray.as_mut() {
                                    t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
                                }
                                if let Err(err) = config.save() {
                                    break 'import IpcResponse::Error { message: err.to_string() };
                                }
                                break 'import IpcResponse::Error {
                                    message: "Wallpaper added to the library. Select a connected display to apply it.".into(),
                                };
                            }
                            let effective_monitor = monitor;
                            if let Some(ref mon) = effective_monitor {
                                config
                                    .per_monitor_wallpapers
                                    .insert(mon.clone(), id.clone());
                            } else {
                                config.active_wallpaper = id.clone();
                                config.per_monitor_wallpapers.clear();
                            }
                            if let Err(err) =
                                renderer.apply_wallpaper(effective_monitor.as_deref(), &id, &config)
                            {
                                config.active_wallpaper = prev_active;
                                config.per_monitor_wallpapers = prev_per_mon;
                                let msg = err.to_string();
                                last_error = Some(msg.clone());
                                if let Some(ref mut t) = tray {
                                    t.sync_wallpapers(
                                        &config.custom_wallpapers,
                                        &config.active_wallpaper,
                                    );
                                    t.set_paused_label(effective_paused);
                                }
                                let _ = config.save();
                                break 'import IpcResponse::Error { message: msg };
                            } else {
                                last_error = None;
                                pause_sm.clear_manual_pause();
                                effective_paused = false;
                                effective_can_release_vram = false;
                                pause_reason.clear();
                                sync_video_decoders(&renderer, &mut video_slots, &config, false);
                                playlist_cycler.reset(Instant::now());
                                for slot in video_slots.values() {
                                    slot.decoder.set_paused(false);
                                }
                                activity.invalidate();
                                if let Some(ref t) = tray {
                                    t.set_paused_label(false);
                                    t.set_status_tooltip(
                                        &active_wallpaper_display_name(&config),
                                        false,
                                        "",
                                    );
                                }
                            }
                        }
                        if let Some(ref mut t) = tray {
                            t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
                        }
                        let save_result = config.save();
                        let action_word = if apply { "Applied" } else { "Added" };
                        let kind_word = match resolved_kind {
                            CustomWallpaperKind::Image => "image",
                            CustomWallpaperKind::Scene3D => "3D scene",
                            CustomWallpaperKind::Web3D => "3D Web wallpaper",
                            CustomWallpaperKind::Parallax3D => "3D parallax wallpaper",
                            CustomWallpaperKind::Video | CustomWallpaperKind::YouTubeVideo => {
                                "video wallpaper"
                            }
                        };
                        match save_result {
                            Ok(()) => IpcResponse::Imported {
                                id,
                                message: format!("{action_word} {kind_word} '{clean_name}'."),
                            },
                            Err(err) => IpcResponse::Error {
                                message: format!("Imported '{clean_name}' for this session, but saving failed: {err}"),
                            },
                        }
                    }
                }
                IpcRequest::RenameCustomWallpaper { id, new_name } => {
                    match save_library_edit(&mut config, &crate::config::config_file_path(), |cfg| {
                        cfg.rename_custom_wallpaper(&id, &new_name)
                    }) {
                        Ok(clean_name) => {
                            if let Some(ref mut t) = tray {
                                t.sync_wallpapers(
                                    &config.custom_wallpapers,
                                    &config.active_wallpaper,
                                );
                                t.set_status_tooltip(
                                    &active_wallpaper_display_name(&config),
                                    effective_paused,
                                    &pause_reason,
                                );
                            }
                            log::info!("Renamed wallpaper '{id}' -> '{clean_name}'");
                            IpcResponse::Ok
                        }
                        Err(message) => IpcResponse::Error { message },
                    }
                }
                IpcRequest::RemoveCustomWallpaper {
                    id,
                    delete_file,
                    use_recycle_bin,
                } => {
                    let Some(position) = config.custom_wallpapers.iter().position(|w| w.id == id) else {
                        let _ = cmd.reply_tx.send(IpcResponse::Error {
                            message: "Wallpaper no longer available or already being removed.".into(),
                        });
                        continue;
                    };
                    let delete_job = delete_file.then(|| config.removal_target(&config.custom_wallpapers[position]));
                    if let Some((target, _)) = &delete_job
                        && !crate::engine::local_files::inside(&config.resolved_wallpapers_dir(), target)
                    {
                        let _ = cmd.reply_tx.send(IpcResponse::Error {
                            message: "Only managed files in the wallpaper folder can be deleted.".into(),
                        });
                        continue;
                    }
                    let scope = match &delete_job {
                        Some((target, folder)) => RemovalScope::new(&target.to_string_lossy(), *folder),
                        None => RemovalScope::new(&config.custom_wallpapers[position].path, false),
                    };
                    if removals.iter().any(|job| job.scope.overlaps(&scope)) {
                        let _ = cmd.reply_tx.send(IpcResponse::Error {
                            message: "Another removal is using this wallpaper or its folder. Please retry shortly.".into(),
                        });
                        continue;
                    }
                    let entry = config.custom_wallpapers.remove(position);
                    let target_path = entry.path.clone();

                    let global_deleted = config.active_wallpaper == id;
                    if global_deleted {
                        config.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
                    }
                    let affected_monitors: Vec<String> = config
                        .per_monitor_wallpapers
                        .iter()
                        .filter(|(_, v)| v.as_str() == id.as_str())
                        .map(|(k, _)| k.clone())
                        .collect();
                    for mon in &affected_monitors {
                        config.per_monitor_wallpapers.remove(mon);
                    }

                    // Detach ANY active VideoDecoder / WebView2 / 3D surface holding this wallpaper
                    // immediately on the render loop, moving removed `VideoSlot`s off-thread so
                    // joining Media Foundation + moving a 500 MB+ file to Recycle Bin NEVER freezes
                    // the daemon render loop or other IPC commands!
                    let surfaces_using_id: Vec<String> = renderer
                        .surfaces
                        .iter()
                        .filter(|s| s.wallpaper_id == id)
                        .map(|s| s.monitor_name.clone())
                        .collect();
                    let was_web3d_active = entry.kind == CustomWallpaperKind::Web3D
                        && !surfaces_using_id.is_empty();
                    for mon in surfaces_using_id {
                        let fallback_wp = config.wallpaper_for_monitor(&mon).to_string();
                        let _ = renderer.apply_wallpaper(Some(&mon), &fallback_wp, &config);
                    }
                    let mut removed_slots: Vec<VideoSlot> = Vec::new();
                    {
                        let key = normalize_path_key(&target_path);
                        let keys_to_remove: Vec<String> = video_slots
                            .iter()
                            .filter(|(_, slot)| normalize_path_key(&slot.decoder.path) == key)
                            .map(|(k, _)| k.clone())
                            .collect();
                        for k in keys_to_remove {
                            if let Some(slot) = video_slots.remove(&k) {
                                removed_slots.push(slot);
                            }
                        }
                    }
                    sync_video_decoders(&renderer, &mut video_slots, &config, effective_paused);
                    if let Some(ref mut t) = tray {
                        t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
                        t.set_status_tooltip(
                            &active_wallpaper_display_name(&config),
                            effective_paused,
                            &pause_reason,
                        );
                    }
                    // Cancel any queued or in-flight static-sync frame render for this wallpaper
                    // so its Media Foundation reader releases the OS file handle before deletion.
                    cancel_static_sync_for(&id);
                    let (reply_tx, result) = mpsc::channel();
                    removals.push(PendingRemoval { scope, entry, position, result, reply: cmd.reply_tx });
                    let probe_inflight = Arc::clone(&probed_ids_inflight);
                    let target_id = id.clone();
                    let _ = std::thread::Builder::new()
                        .name("ourwallpaper-delete".to_string())
                        .spawn(move || {
                            // Drop detached `VideoDecoder`s right here off-thread so every daemon
                            // `IMFSourceReader` & OS file handle is 100% closed before Recycle Bin!
                            drop(removed_slots);

                            // Wait briefly if `ourwallpaper-static-sync` is currently reading this wallpaper.
                            wait_static_sync_idle_for(&target_id, Duration::from_millis(1500));

                            // Wait briefly if `probe_worker` is currently probing this wallpaper ID.
                            let probe_deadline = Instant::now() + Duration::from_millis(1500);
                            while probe_inflight
                                .lock()
                                .is_ok_and(|set| set.contains(&target_id))
                                && Instant::now() < probe_deadline
                            {
                                std::thread::sleep(Duration::from_millis(25));
                            }
                            if was_web3d_active {
                                // Allow out-of-process msedgewebview2.exe a short beat to release folder locks.
                                std::thread::sleep(Duration::from_millis(220));
                            }

                            let resp = if let Some((del_path, is_dir)) = delete_job {
                                match crate::config::delete_path_for_user(
                                    &del_path,
                                    is_dir,
                                    use_recycle_bin,
                                ) {
                                    Ok(recycled) => {
                                        log::info!(
                                            "{} {} '{}'",
                                            if recycled {
                                                "Moved to Recycle Bin"
                                            } else {
                                                "Deleted"
                                            },
                                            if is_dir {
                                                "3D scene folder"
                                            } else {
                                                "wallpaper file"
                                            },
                                            del_path.display()
                                        );
                                        IpcResponse::Ok
                                    }
                                    Err(err) => {
                                        log::warn!(
                                            "Failed to delete '{}': {err}",
                                            del_path.display()
                                        );
                                        IpcResponse::Error {
                                            message: format!(
                                                "Could not delete {}: {err}",
                                                if is_dir {
                                                    "scene folder"
                                                } else {
                                                    "wallpaper file"
                                                }
                                            ),
                                        }
                                    }
                                }
                            } else {
                                IpcResponse::Ok
                            };
                            let _ = reply_tx.send(resp);
                        });
                    continue;
                }
                IpcRequest::SyncStaticFrame { wallpaper_id } => {
                    let target_id = wallpaper_id
                        .filter(|id| !id.trim().is_empty())
                        .unwrap_or_else(|| config.active_wallpaper.clone());
                    queue_static_frame(StaticJob {
                        gpu: Some(renderer.static_gpu()),
                        config: config.clone(),
                        wallpaper: target_id,
                        reply: Some(cmd.reply_tx),
                    });
                    continue;
                }
                IpcRequest::Shutdown => {
                    request_shutdown();
                    IpcResponse::Ok
                }
            };
            let _ = cmd.reply_tx.send(reply);
        }

        if shutdown_requested() {
            break;
        }

        // 5. Per-monitor Smart Pause, Focus Blur occupancy & Battery/Power-Saver evaluation (500ms debounced).
        let decision = activity.poll(
            config.pause_mode,
            config.keep_other_displays_running,
            config.pause_on_battery,
            renderer.monitors.len(),
            &config.pause_apps,
            &config.never_pause_apps,
            config.focus_blur.enabled,
        );
        let idle_secs = if config.oled_idle.enabled {
            crate::monitor::activity::system_idle_duration().as_secs()
        } else {
            0
        };
        renderer.update_workspace_state(&decision.occupied_monitors, idle_secs);
        last_auto_pause_all = decision.pause_all;
        if last_auto_reason != decision.reason {
            last_auto_reason.clone_from(&decision.reason);
        }
        let (should_pause_all, can_release_vram, next_reason) = pause_sm.evaluate(
            decision.pause_all,
            decision.can_release_vram,
            &decision.reason,
        );

        if should_pause_all != effective_paused
            || (effective_paused && can_release_vram != effective_can_release_vram)
        {
            let was_paused = effective_paused;
            let prev_reason = pause_reason.clone();
            effective_paused = should_pause_all;
            effective_can_release_vram = effective_paused && can_release_vram;
            pause_reason = next_reason;

            if let Some(ref t) = tray {
                t.set_paused_label(effective_paused);
                t.set_status_tooltip(
                    &active_wallpaper_display_name(&config),
                    effective_paused,
                    &pause_reason,
                );
            }

            if effective_paused {
                let mode_desc = if effective_can_release_vram {
                    "VRAM release (100% occluded)"
                } else {
                    "Visible freeze (desktop stays visible, 0% GPU)"
                };
                if decision.diagnostic.is_empty() {
                    log::info!("Pausing OurWallpaper ({pause_reason}) [{mode_desc}]");
                } else {
                    log::info!(
                        "Pausing OurWallpaper ({pause_reason}) [{mode_desc} | {}]",
                        decision.diagnostic
                    );
                }
                for slot in video_slots.values_mut() {
                    slot.decoder.set_paused(true);
                }
                // Wait briefly for Media Foundation readers & DXVA pools to finish dropping
                // before trimming working set so RAM drops immediately upon entering a game!
                // All readers were signalled together. Share one deadline across displays.
                let deadline = Instant::now() + Duration::from_millis(80);
                for slot in video_slots.values() {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() { break; }
                    let _ = slot.decoder.wait_until_unloaded(remaining);
                }
                if effective_can_release_vram {
                    renderer.release_vram_for_pause();
                } else {
                    let no_occluded = HashSet::new();
                    let occluded = if pause_sm.is_auto_suppressed() {
                        &no_occluded
                    } else {
                        &decision.paused_monitors
                    };
                    transition_paused_to_visible_freeze(
                        &mut renderer,
                        &video_slots,
                        &config,
                        occluded,
                    );
                }
                smoothed_fps = 0.0;
                fps_frames = 0;
                fps_window_start = Instant::now();
            } else if was_paused {
                log::info!("Resuming OurWallpaper (was: '{prev_reason}')");
                if ensure_desktop_attached(
                    &mut host,
                    &mut renderer,
                    &config,
                    &mut video_slots,
                    false,
                    false,
                    &HashSet::new(),
                ) {
                    last_paused_monitors.clear();
                }
                if renderer.is_vram_released() {
                    if let Err(err) = renderer.resume_from_pause() {
                        log::error!("Failed to resume renderer: {err}");
                        last_error = Some(err.to_string());
                    }
                } else {
                    renderer.resume_from_visible_freeze();
                }
                for slot in video_slots.values() {
                    slot.decoder.set_paused(false);
                }
                fps_frames = 0;
                fps_window_start = Instant::now();
            }
        } else if pause_reason != next_reason {
            pause_reason = next_reason;
            if let Some(ref t) = tray {
                t.set_status_tooltip(
                    &active_wallpaper_display_name(&config),
                    effective_paused,
                    &pause_reason,
                );
            }
        }

        // When user explicitly overrides auto-pause via manual Resume, clear per-monitor occlusion mask too.
        let empty_mask = HashSet::new();
        let active_paused_mons = if pause_sm.is_auto_suppressed()
            || (config.monitor_layout == crate::config::MonitorLayout::SpanAll
                && !span_fully_covered(&renderer.monitors, &decision.paused_monitors))
        {
            &empty_mask
        } else {
            &decision.paused_monitors
        };

        // Log per-monitor Auto-Pause transitions & pause/unload decoders whose surfaces are all occluded.
        if !effective_paused {
            if active_paused_mons != &last_paused_monitors {
                check_on_resume = true;
                if active_paused_mons.is_empty() {
                    log::info!("Per-monitor Auto-Pause disengaged (all monitors visible)");
                } else {
                    log::info!(
                        "Per-monitor Auto-Pause engaged ({} | {}) — other monitors stay active",
                        decision.reason,
                        decision.diagnostic
                    );
                    renderer.release_occluded_monitor_vram(active_paused_mons);
                }
                last_paused_monitors.clone_from(active_paused_mons);
            }
            let oled_settled = renderer.is_oled_pure_black_settled();
            for slot in video_slots.values_mut() {
                let all_occluded = oled_settled
                    || (!slot.surface_indices.is_empty()
                        && slot.surface_indices.iter().all(|&idx| {
                            renderer.surfaces.get(idx).is_some_and(|s| {
                                if s.monitor_name == "SpanAll" {
                                    !active_paused_mons.is_empty()
                                } else {
                                    active_paused_mons.contains(&s.monitor_name)
                                }
                            })
                        }));
                slot.decoder.set_paused(all_occluded);
            }
        } else if effective_can_release_vram {
            last_paused_monitors.clear();
        } else if active_paused_mons != &last_paused_monitors {
            if !active_paused_mons.is_empty() {
                renderer.release_occluded_monitor_vram(active_paused_mons);
            }
            last_paused_monitors.clone_from(active_paused_mons);
        }

        if config.schedule.enabled && config.schedule.day.start != config.schedule.night.start {
            let force = power_changed || shell_changed || check_on_resume;
            if effective_paused {
                if schedule_status != "Day / Night · Engine paused" {
                    schedule_status = "Day / Night · Engine paused".into();
                }
            } else if !config.schedule.target_connected(renderer.surfaces.iter().map(|s| s.monitor_name.as_str()))
            {
                // Hot-unplug can occur in the middle of a successful period.
                if schedule_status != "Day / Night · Waiting for display" {
                    schedule_status = "Day / Night · Waiting for display".into();
                    night = None;
                    timer.invalidate();
                }
            } else {
                let boundary = timer.check(&config.schedule, force);
                let catch_up = force && !scheduled.pending.is_empty();
                if let Some(is_night) = boundary.or(night.filter(|_| catch_up)) {
                    let result = scheduled.apply(&mut renderer, &mut config, active_paused_mons,
                        is_night, boundary.is_some());
                    match result {
                        Err(status) => {
                            schedule_status = status.into();
                            night = None;
                            timer.retry();
                        }
                        Ok(changed) => {
                            night = Some(is_night);
                            schedule_status = phase_status(&config.schedule, is_night);
                            if changed {
                                sync_video_decoders(&renderer, &mut video_slots, &config, false);
                                if config.schedule.monitor.is_none() && config.sync_static_wallpaper && boundary.is_some() {
                                    trigger_static_sync_async(&renderer, config.clone(), config.active_wallpaper.clone());
                                }
                            }
                            if let Some(t) = &mut tray {
                                t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
                                t.set_status_tooltip(&active_wallpaper_display_name(&config), false, "");
                            }
                        }
                    }
                } else if force && let Some(current) = night {
                    schedule_status = phase_status(&config.schedule, current);
                }
            }
        } else {
            let status = if config.schedule.enabled {
                "Day / Night · Set distinct times"
            } else {
                "Day / Night · Off"
            };
            if schedule_status != status { schedule_status = status.into(); }
            night = None;
        }
        check_on_resume = effective_paused;
        let pause_rules = (config.pause_mode, config.keep_other_displays_running);
        if tray_state.as_ref().is_none_or(|(hidden, label, rules)| {
            *hidden != widgets_hidden || label != &schedule_status || *rules != pause_rules
        }) && let Some(t) = &tray {
            t.set_widgets(widgets_hidden, &schedule_status);
            t.set_pause_rules(pause_rules.0, pause_rules.1);
            tray_state = Some((widgets_hidden, schedule_status.clone(), pause_rules));
        }

        renderer.widgets_hidden = widgets_hidden;
        // A partially covered span still presents its shared wallpaper.
        // Suppress only the overlay tiles behind each fullscreen window.
        if config.monitor_layout == crate::config::MonitorLayout::SpanAll {
            renderer.mask_span_widgets(if pause_sm.is_auto_suppressed() {
                &empty_mask
            } else {
                &decision.paused_monitors
            });
        }
        renderer.night = night;
        // 6. True 0% GPU / 0% CPU / 0 MB/s Disk idle sleep when globally paused.
        if effective_paused {
            // An IPC change can build fresh resources without a pause-state transition.
            if effective_can_release_vram {
                frozen_video_deadline = None;
                for slot in video_slots.values() {
                    if !slot.decoder.is_paused() {
                        slot.decoder.set_paused(true);
                    }
                }
                if !renderer.is_vram_released() { renderer.release_vram_for_pause(); }
            } else {
                finish_frozen_videos(
                    &mut renderer,
                    &mut video_slots,
                    &config,
                    active_paused_mons,
                    &mut frozen_video_deadline,
                );
                renderer.finish_frozen_stills(&config, active_paused_mons);
            }
            let sleep_ms = if !effective_can_release_vram
                && renderer.has_unpresented_videos(active_paused_mons)
                && !video_slots.values().all(|s| s.decoder.is_paused())
            {
                16
            } else {
                120
            };
            std::thread::sleep(Duration::from_millis(sleep_ms));
            continue;
        }
        frozen_video_deadline = None;

        // Defer startup probes until the tray, IPC and pause decision are ready.
        if startup_probe_pending {
            startup_probe_pending = false;
            queue_missing_specs(&config.custom_wallpapers, &probed_ids_inflight, &failed_probes, &probe_req_tx, 8);
        }

        // 6B. Auto-Cycle Playlist rotation (strictly skipped while paused or any monitor occluded).
        if !config.schedule.enabled && active_paused_mons.is_empty()
            && let Some(due_id) =
                playlist_cycler.next_due_at(&config, effective_paused, Instant::now())
            && let Some(valid_next) = pick_valid_playlist_candidate(&config, &due_id)
        {
            let prev_active = config.active_wallpaper.clone();
            let prev_per_mon = config.per_monitor_wallpapers.clone();
            config.active_wallpaper = valid_next.clone();
            config.per_monitor_wallpapers.clear();
            if renderer
                .apply_wallpaper(None, &valid_next, &config)
                .is_ok()
            {
                sync_video_decoders(&renderer, &mut video_slots, &config, false);
                if let Some(ref mut t) = tray {
                    t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
                    t.set_status_tooltip(&active_wallpaper_display_name(&config), false, "");
                }
                let _ = config.save();
                if config.sync_static_wallpaper {
                    trigger_static_sync_async(&renderer, config.clone(), valid_next.clone());
                }
                log::info!("Auto-cycle playlist switched wallpaper -> '{valid_next}'");
            } else {
                config.active_wallpaper = prev_active;
                config.per_monitor_wallpapers = prev_per_mon;
            }
        }

        // 7. Upload freshly decoded 256-byte-aligned NV12/BGRA video frames ONCE per unique video path
        // into shared wgpu textures (skipping occluded/paused monitors to avoid wasted DX12 upload heaps).
        // Stills and scenes are loaded lazily. If the initial load and the
        // delayed retry both failed, use the same fallback as a dead decoder.
        let mut fallback_indices: Vec<usize> = renderer.surfaces.iter().enumerate()
            .filter_map(|(idx, surface)| surface.restore_failed().then_some(idx))
            .collect();
        // Cached images and scenes may need no reads for days. Check only
        // active paths on the existing worker, even with Studio closed.
        if let Ok(missing) = missing_rx.try_recv() {
            next_file_check = Some(Instant::now() + Duration::from_secs(10));
            for (id, path) in missing {
                if config.custom_wallpapers.iter().any(|w| w.id == id && w.path == path) {
                    fallback_indices.extend(renderer.surfaces.iter().enumerate()
                        .filter_map(|(i, s)| (s.wallpaper_id == id).then_some(i)));
                }
            }
        }
        if next_file_check.is_some_and(|next| frame_start >= next) {
            let files: Vec<_> = config.custom_wallpapers.iter()
                .filter(|w| renderer.surfaces.iter().any(|s| s.wallpaper_id == w.id))
                .map(|w| (w.id.clone(), w.path.clone())).collect();
            next_file_check = if files.is_empty() {
                Some(frame_start + Duration::from_secs(10))
            } else {
                let _ = probe_req_tx.send(MediaProbe::ActiveFiles(files));
                None
            };
        }
        let mut failed_keys = Vec::new();
        for (key, slot) in &mut video_slots {
            // Leave an occluded decoder asleep. Do not swap the last in-flight frame
            // back into its just-released buffer or fall back until it is visible.
            if slot.decoder.is_paused() {
                continue;
            }
            if slot.decoder.visit_newer(&mut slot.last_seq, |frame| {
                renderer.upload_shared_video_frame(
                    key, &slot.surface_indices, frame, &config, active_paused_mons,
                );
            }) {
                if !trimmed_after_first_video {
                    trimmed_after_first_video = true;
                    trim_working_set();
                }
            } else if let Some(err) = slot.decoder.last_error() {
                log::warn!(
                    "Video decoder '{}' failed ({err}); falling back to {DEFAULT_WALLPAPER_ID}",
                    slot.decoder.path
                );
                failed_keys.push(key.clone());
                fallback_indices.extend(slot.surface_indices.iter().copied());
            }
        }
        if !fallback_indices.is_empty() {
            for key in failed_keys {
                video_slots.remove(&key);
            }
            fallback_indices.sort_unstable();
            fallback_indices.dedup();
            for idx in fallback_indices {
                if let Some((mon_name, failed_wp)) = renderer
                    .surfaces
                    .get(idx)
                    .map(|s| (s.monitor_name.clone(), s.wallpaper_id.clone()))
                {
                    let fallback_id = failed_selection(&mut config, &mon_name, &failed_wp);
                    let _ = renderer.apply_wallpaper(Some(&mon_name), &fallback_id, &config);
                }
            }
            sync_video_decoders(&renderer, &mut video_slots, &config, effective_paused);
            if let Some(ref mut t) = tray {
                t.sync_wallpapers(&config.custom_wallpapers, &config.active_wallpaper);
                t.set_status_tooltip(
                    &active_wallpaper_display_name(&config),
                    effective_paused,
                    &pause_reason,
                );
            }
            let _ = config.save();
        }

        // 8. Render one GPU frame across all visible (non-covered) desktop surfaces.
        let before = (renderer.shader_frames_rendered, renderer.video_frames_rendered);
        if !renderer.needs_device_rebuild()
            && let Err(err) = renderer.render_frame(&config, active_paused_mons)
        {
            log::warn!("Render frame warning: {err}");
        }
        let drew = before != (renderer.shader_frames_rendered, renderer.video_frames_rendered);
        // Self-heal cleanly after GPU driver resets (`Win+Ctrl+Shift+B` / TDR / `DXGI_ERROR_DEVICE_REMOVED`)
        // with a 2s cooldown so persistent hardware removal never spins 100% CPU.
        if should_attempt_gpu_rebuild(
            renderer.needs_device_rebuild(),
            last_gpu_rebuild_attempt,
            Instant::now(),
        ) {
            last_gpu_rebuild_attempt = Some(Instant::now());
            match rebuild_renderer_after_device_lost(
                &mut host,
                &mut renderer,
                &config,
                &mut video_slots,
                effective_paused,
                effective_can_release_vram,
                active_paused_mons,
            ) {
                Ok(()) => {
                    last_paused_monitors.clear();
                    last_error = None;
                    trim_working_set();
                }
                Err(err) => {
                    log::warn!("GPU device-lost auto-rebuild failed (will retry in 2s): {err}");
                }
            }
        }

        // True 0% GPU / 0% VideoDecode / 0% CPU idle sleep once OLED Pure Black has settled.
        if renderer.is_oled_pure_black_settled() {
            for slot in video_slots.values() {
                if !slot.decoder.is_paused() {
                    slot.decoder.set_paused(true);
                }
            }
            smoothed_fps = 0.0;
            fps_frames = 0;
            fps_window_start = Instant::now();
            std::thread::sleep(Duration::from_millis(120));
            continue;
        }

        // 9. Rolling FPS calculation and smooth FPS-cap pacing.
        fps_frames += u32::from(drew);
        let win_elapsed = fps_window_start.elapsed();
        if win_elapsed >= Duration::from_millis(500) {
            let inst_fps = fps_frames as f32 / win_elapsed.as_secs_f32();
            smoothed_fps = if smoothed_fps <= 0.1 {
                inst_fps
            } else {
                smoothed_fps * 0.4 + inst_fps * 0.6
            };
            fps_frames = 0;
            fps_window_start = Instant::now();
        }

        let effective_fps_cap = frame_limit(config.fps_cap, renderer.transitioning(), drew);
        if effective_fps_cap > 0 {
            let target = Duration::from_secs_f64(1.0 / effective_fps_cap as f64);
            while !shutdown_requested() {
                let spent = frame_start.elapsed();
                if spent >= target {
                    break;
                }
                let rem = target - spent;
                // Sleep in responsive <= 20ms slices so low FPS caps (15-29 FPS) stay exact
                // while Win32 window messages, tray clicks, and shutdown remain instant.
                sleeper.sleep(rem.min(Duration::from_millis(20)));
                if frame_start.elapsed() < target {
                    pump_win32_messages();
                }
            }
        }
    }

    log::info!("Shutting down OurWallpaper daemon and restoring native Windows desktop...");
    cancel_static_sync();
    drop(probe_req_tx);
    if let Some(handle) = probe_worker {
        let _ = handle.join();
    }
    video_slots.clear();
    drop(renderer);
    if let Some(ref t) = tray {
        t.hide_before_exit();
    }
    drop(tray);
    pump_win32_messages();
    cleanup_desktop_and_restore_wallpaper();
    if let Some(staged) = crate::engine::updater::find_pending_staged_update()
        && let Err(err) = crate::engine::updater::apply_staged_update(&staged, false, false)
    {
        log::warn!("Could not apply staged update v{} on daemon exit: {err}", staged.version);
    }
    Ok(())
}

/// Choose the next distinct valid wallpaper for `Next Wallpaper` (tray or Control Panel).
/// Returns `None` cleanly when the library has `0` or `1` total wallpaper (avoiding redundant
/// surface rebuilds) and skips over missing/corrupt custom files automatically.
fn pick_next_cycle_wallpaper(config: &AppConfig, builtins: &[&str]) -> Option<String> {
    if !config.favorites.is_empty()
        && let Some(next) = pick_next_valid_playlist_wallpaper(config)
        && next != config.active_wallpaper
    {
        return Some(next);
    }
    let ids = config.all_wallpaper_ids(builtins);
    if ids.len() <= 1 {
        return None;
    }
    let cur = ids
        .iter()
        .position(|x| x == &config.active_wallpaper)
        .unwrap_or(0);
    for offset in 1..ids.len() {
        let cand = &ids[(cur + offset) % ids.len()];
        if cand == &config.active_wallpaper {
            continue;
        }
        if find_builtin(cand).is_some() {
            return Some(cand.clone());
        }
        if let Some(cw) = config.custom_wallpapers.iter().find(|w| w.id == *cand)
            && std::path::Path::new(&cw.path).is_file()
        {
            return Some(cand.clone());
        }
    }
    None
}

fn pick_valid_playlist_candidate(config: &AppConfig, start_id: &str) -> Option<String> {
    let candidates = config.playlist_candidates();
    if candidates.is_empty() {
        return None;
    }
    let start_idx = candidates
        .iter()
        .position(|id| id == start_id)
        .unwrap_or(0);
    for offset in 0..candidates.len() {
        let id = &candidates[(start_idx + offset) % candidates.len()];
        if candidates.len() > 1 && id == &config.active_wallpaper {
            continue;
        }
        if id == DEFAULT_WALLPAPER_ID {
            return Some(id.clone());
        }
        if let Some(cw) = config.custom_wallpapers.iter().find(|w| w.id == *id)
            && std::path::Path::new(&cw.path).is_file()
        {
            return Some(id.clone());
        }
    }
    None
}

fn pick_next_valid_playlist_wallpaper(config: &AppConfig) -> Option<String> {
    let next = config.next_playlist_wallpaper_id()?;
    pick_valid_playlist_candidate(config, &next)
}

// A spanned desktop is one shared surface. Releasing it for one covered
// display would also blank or freeze every visible part of the canvas.
fn span_fully_covered(
    monitors: &[crate::platform::win32_desktop::MonitorDesc],
    covered: &HashSet<String>,
) -> bool {
    !monitors.is_empty() && monitors.iter().all(|m| covered.contains(&m.device_name))
}

fn sync_video_decoders(
    renderer: &Renderer,
    video_slots: &mut HashMap<String, VideoSlot>,
    config: &AppConfig,
    initially_paused: bool,
) {
    let mut desired: HashMap<String, (String, crate::config::WallpaperTuning, Vec<usize>)> =
        HashMap::new();
    for idx in 0..renderer.surfaces.len() {
        if let Some(path) = renderer.surface_video_path(idx) {
            let key = normalize_path_key(path);
            let tuning = renderer
                .surfaces
                .get(idx)
                .map(|s| config.effective_tuning_for(&s.wallpaper_id))
                .unwrap_or_default();
            desired
                .entry(key)
                .or_insert_with(|| (path.to_string(), tuning, Vec::new()))
                .2
                .push(idx);
        }
    }

    let gpu = renderer.playback_gpu();
    video_slots.retain(|key, slot| desired.contains_key(key) && slot.decoder.uses_device(&gpu));

    for (key, (path, tuning, indices)) in desired {
        if let Some(slot) = video_slots.get_mut(&key) {
            slot.surface_indices = indices;
            slot.decoder.set_playback_speed(tuning.playback_speed);
            slot.decoder.set_trim_and_loop(
                tuning.trim_start_pct,
                tuning.trim_end_pct,
                tuning.effective_loop_crossfade_ms() > 0,
            );
            if initially_paused {
                slot.decoder.set_paused(true);
            }
        } else {
            let decoder = VideoDecoder::start_playback(
                path,
                tuning.playback_speed,
                tuning.trim_start_pct,
                tuning.trim_end_pct,
                tuning.effective_loop_crossfade_ms() > 0,
                initially_paused,
                Some(gpu.clone()),
            );
            video_slots.insert(
                key,
                VideoSlot {
                    decoder,
                    last_seq: 0,
                    surface_indices: indices,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_static_sync_keeps_only_latest_and_preserves_previous_png() {
        let dir = std::env::temp_dir().join(format!("ow_boot_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("boot.png");
        let staged = dir.join("candidate.png");
        std::fs::write(&out, b"valid").unwrap();
        std::fs::write(&staged, b"late").unwrap();
        let (tx, rx) = mpsc::channel();
        let job = |id: &str, reply| StaticJob {
            gpu: None, config: AppConfig::default(), wallpaper: id.into(), reply,
        };
        let mut q = StaticQueue::default();
        assert!(q.enqueue(job("first", None)));
        let (first, first_cancel) = q.take().unwrap();
        assert!(!q.enqueue(job("second", Some(tx))));
        assert!(first_cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!q.enqueue(job("third", None)));
        assert!(matches!(rx.try_recv(), Ok(IpcResponse::Error { .. })));
        assert!(q.publish(&staged, &out).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), b"valid");
        assert_eq!(first.wallpaper, "first");
        assert_eq!(q.take().unwrap().0.wallpaper, "third");
        std::fs::write(&staged, b"third").unwrap();
        q.publish(&staged, &out).unwrap();
        assert!(q.publish(&staged, &out).is_err());
        assert_eq!(std::fs::read(&out).unwrap(), b"third");
        assert!(q.take().is_none());
        assert!(!q.running);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn audit_playlist_reenable_starts_a_new_interval() {
        let cfg = AppConfig::default();
        let mut next = cfg.clone();
        next.brightness = 0.5;
        assert!(!playlist_changed(&cfg, &next));
        next.playlist_interval_mins = 15;
        assert!(playlist_changed(&cfg, &next));
    }

    #[test]
    fn audit_deleted_asset_falls_back_without_clearing_other_monitors() {
        let root = std::env::temp_dir().join(format!("ow_missing_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("فقاعة 🌙.png");
        std::fs::write(&path, b"cached").unwrap();
        assert!(!crate::config::confirmed_missing(&path));
        std::fs::remove_file(&path).unwrap();
        assert!(crate::config::confirmed_missing(&path));
        std::fs::remove_dir(&root).unwrap();
        assert!(!crate::config::confirmed_missing(&path));
        let mut cfg = AppConfig { active_wallpaper: "global".into(), ..Default::default() };
        cfg.per_monitor_wallpapers.insert("left".into(), "broken".into());
        cfg.per_monitor_wallpapers.insert("right".into(), "ok".into());
        assert_eq!(failed_selection(&mut cfg, "left", "broken"), "global");
        assert_eq!(failed_selection(&mut cfg, "left", "global"), DEFAULT_WALLPAPER_ID);
        assert_eq!(cfg.wallpaper_for_monitor("right"), "ok");
    }

    #[test]
    fn next_schedule_switch_reports_the_opposite_local_boundary() {
        let mut s = crate::automation::Schedule::default();
        assert_eq!(phase_status(&s, true), "Day / Night · Night active · Next 06:00");
        s.night.start = 7;
        assert_eq!(phase_status(&s, false), "Day / Night · Day active · Next 00:07");
    }

    #[test]
    fn unplugged_targets_do_not_become_global_changes() {
        let valid = |name, span| valid_target(name, span, ["left", "right"].into_iter());
        assert!(valid(None, false));
        assert!(valid(None, true));
        assert!(valid(Some("left"), false));
        assert!(!valid(Some("left"), true));
        assert!(!valid(Some("gone"), false));
        assert!(!valid_target(Some("right"), false, std::iter::empty()));
    }

    #[test]
    fn power_and_oled_settings_round_trip_and_merge() {
        use crate::config::GpuPreference;
        let mut current: AppConfig = toml::from_str("pause_on_battery = false").unwrap();
        assert_eq!(current.gpu_preference, GpuPreference::Auto);
        assert!(!current.oled_pixel_shift);
        assert!(!current.pause_on_battery);
        assert!(!current.keep_other_displays_running);
        for mode in [GpuPreference::LowPower, GpuPreference::HighPerformance, GpuPreference::Auto] {
            let panel = AppConfig { gpu_preference: mode, oled_pixel_shift: true,
                keep_other_displays_running: true, ..Default::default() };
            merge_ui_settings(&mut current, toml::from_str(&toml::to_string(&panel).unwrap()).unwrap());
            assert_eq!(current.gpu_preference, mode);
            assert!(current.oled_pixel_shift && current.pause_on_battery);
            assert!(current.keep_other_displays_running);
        }
    }

    #[test]
    fn stale_studio_update_preserves_tray_toggled_pause_rules() {
        use crate::config::PauseMode;
        use crate::ipc::PauseRulesMask;

        // Simulate daemon state after the user toggled both rules from the System Tray.
        let mut daemon = AppConfig {
            pause_mode: PauseMode::Maximized,
            keep_other_displays_running: true,
            fps_cap: 60,
            oled_pixel_shift: false,
            ..Default::default()
        };

        // 1. Stale Studio snapshot edits an unrelated setting (FPS + OLED) without touching pause rules.
        let stale_studio = AppConfig {
            pause_mode: PauseMode::Fullscreen,
            keep_other_displays_running: false,
            fps_cap: 144,
            oled_pixel_shift: true,
            ..Default::default()
        };
        merge_ui_settings_with_mask(
            &mut daemon,
            stale_studio,
            PauseRulesMask {
                pause_mode: false,
                keep_other_displays: false,
            },
        );
        assert_eq!(daemon.fps_cap, 144);
        assert!(daemon.oled_pixel_shift);
        assert_eq!(daemon.pause_mode, PauseMode::Maximized);
        assert!(daemon.keep_other_displays_running);

        // 2. Studio changes ONLY pause_mode while holding stale keep_other_displays_running = false.
        let partial_studio = AppConfig {
            pause_mode: PauseMode::AlwaysRun,
            keep_other_displays_running: false,
            fps_cap: 144,
            oled_pixel_shift: true,
            ..Default::default()
        };
        merge_ui_settings_with_mask(
            &mut daemon,
            partial_studio,
            PauseRulesMask {
                pause_mode: true,
                keep_other_displays: false,
            },
        );
        assert_eq!(daemon.pause_mode, PauseMode::AlwaysRun);
        assert!(daemon.keep_other_displays_running);

        // 3. Studio explicitly toggles keep_other_displays_running = false while leaving pause_mode preserved.
        let toggle_only = AppConfig {
            pause_mode: PauseMode::Fullscreen,
            keep_other_displays_running: false,
            ..Default::default()
        };
        merge_ui_settings_with_mask(
            &mut daemon,
            toggle_only,
            PauseRulesMask {
                pause_mode: false,
                keep_other_displays: true,
            },
        );
        assert_eq!(daemon.pause_mode, PauseMode::AlwaysRun);
        assert!(!daemon.keep_other_displays_running);

        // 4. Backward-compatible JSON deserialization when `pause_rules` is omitted.
        let legacy_json = serde_json::json!({
            "type": "update_config",
            "config": AppConfig::default(),
        });
        let IpcRequest::UpdateConfig { pause_rules, .. } =
            serde_json::from_value(legacy_json).unwrap()
        else {
            panic!("expected UpdateConfig");
        };
        assert_eq!(pause_rules, PauseRulesMask::default());
    }

    #[test]
    #[ignore = "interactive playback profile, set OURWALLPAPER_TEST_MP4 and optionally OURWALLPAPER_TEST_STUDIO"]
    fn shared_playback_profile() -> Result<()> {
        use crate::engine::video::tests::sample_proc_metrics;
        let path = std::env::var("OURWALLPAPER_TEST_MP4")?;
        let host = discover_desktop_host()?;
        let mut cfg = AppConfig { active_wallpaper: "clip".into(), oled_pixel_shift: true, ..Default::default() };
        cfg.custom_wallpapers.push(serde_json::from_value(serde_json::json!({
            "id":"clip", "name":"clip", "kind":CustomWallpaperKind::Video, "path":path,
        }))?);
        cfg.clock.enabled = true;
        cfg.clock.all_displays = true;
        cfg.stats.enabled = true;
        let mut renderer = Renderer::new(&host, &cfg)?;
        renderer.apply_wallpaper(None, "clip", &cfg)?;
        let mut slots = HashMap::new();
        sync_video_decoders(&renderer, &mut slots, &cfg, false);
        sync_video_decoders(&renderer, &mut slots, &cfg, false);
        assert_eq!(slots.len(), 1);
        let (key, slot) = slots.iter_mut().next().unwrap();
        assert_eq!(slot.surface_indices.len(), renderer.surfaces.len());
        println!("Monitors: {:?}", renderer.monitors.iter().map(|m| (m.width, m.height)).collect::<Vec<_>>());
        let visible = HashSet::new();
        let timer = HighResSleeper::new();
        let mut child = None;
        let mut buffers = Vec::new();
        let mut first = true;
        for phase in 0..6 {
            if phase == 2 && let Ok(exe) = std::env::var("OURWALLPAPER_TEST_STUDIO") {
                child = Some(Command::new(exe).arg("--ui-smoke-test").spawn()?);
            }
            let start = Instant::now();
            let cpu = sample_proc_metrics().3;
            let mut uploaded = 0;
            for i in 1..=180 {
                pump_win32_messages();
                if slot.decoder.visit_newer(&mut slot.last_seq, |frame| {
                    assert!(frame.primary.is_empty() && frame.uv.is_empty());
                    let buffer = frame.upload.as_ref().unwrap().identity();
                    if !buffers.contains(&buffer) { buffers.push(buffer); }
                    renderer.upload_shared_video_frame(key, &slot.surface_indices, frame, &cfg, &visible);
                }) {
                    if first {
                        trim_working_set();
                        first = false;
                    }
                    uploaded += 1;
                }
                if let Some(err) = slot.decoder.last_error() { anyhow::bail!("{err}"); }
                renderer.render_frame(&cfg, &visible)?;
                let target = Duration::from_secs_f64(i as f64 / 60.);
                timer.sleep(target.saturating_sub(start.elapsed()));
            }
            let (ws, private, _, ticks) = sample_proc_metrics();
            let secs = start.elapsed().as_secs_f64();
            let cores = (ticks - cpu) as f64 / 1e7 / secs;
            println!("phase={phase} WS={ws:.1} private={private:.1} cores={cores:.3} uploads={uploaded} seq={} buffers={} decoder={}",
                slot.last_seq, buffers.len(), slot.decoder.decoder_label());
            assert!(uploaded > 0 && buffers.len() <= 2);
            if phase == 2 && let Some(mut ui) = child.take() { assert!(ui.wait()?.success()); }
        }
        assert_eq!(buffers.len(), 2);
        drop(buffers);
        slot.decoder.set_paused(true);
        assert!(slot.decoder.wait_until_unloaded(Duration::from_secs(3)));
        renderer.release_vram_for_pause();
        let (ws, private, _, _) = sample_proc_metrics();
        println!("Paused WS={ws:.1}, private={private:.1}");
        Ok(())
    }

    #[test]
    fn startup_probes_are_bounded_and_skip_pending_jobs() {
        let library: Vec<_> = (0..3).map(|i| CustomWallpaper {
            id: i.to_string(), name: i.to_string(), path: format!("{i}.mp4"),
            kind: CustomWallpaperKind::Video, description: String::new(),
            video_width: None, video_height: None, video_fps: None, file_size_bytes: None,
        }).collect();
        let (tx, rx) = mpsc::channel();
        let pending = Mutex::new(HashSet::new());
        let cooldown = HashMap::from([("0".to_string(), Instant::now() + Duration::from_secs(60))]);
        queue_missing_specs(&library[..1], &pending, &cooldown, &tx, 1);
        assert!(rx.try_recv().is_err() && pending.lock().unwrap().is_empty());
        queue_missing_specs(&library, &pending, &HashMap::new(), &tx, 1);
        assert_eq!(rx.try_iter().count(), 1);
        queue_missing_specs(&library, &pending, &HashMap::new(), &tx, 8);
        assert_eq!(rx.try_iter().count(), 2);
        drop(rx);
        pending.lock().unwrap().clear();
        queue_missing_specs(&library, &pending, &HashMap::new(), &tx, 1);
        assert!(pending.lock().unwrap().is_empty());
    }

    #[test]
    fn live_clock_update_survives_ipc_and_preserves_daemon_selection() {
        let mut panel = AppConfig::default();
        panel.clock.enabled = true;
        panel.clock.style = crate::engine::clock::Style::Digital;
        panel.clock.offset_x = -129;
        panel.clock.color = [255, 117, 88];
        let mut daemon = AppConfig { active_wallpaper: "live".into(), ..Default::default() };
        for opacity in [75, 120] {
            panel.clock.opacity = opacity;
            let request = IpcRequest::UpdateConfig {
                config: Box::new(panel.clone()),
                pause_rules: crate::ipc::PauseRulesMask::default(),
            };
            let bytes = serde_json::to_vec(&request).unwrap();
            let IpcRequest::UpdateConfig { config, .. } = serde_json::from_slice(&bytes).unwrap() else {
                panic!("unexpected IPC variant");
            };
            merge_ui_settings(&mut daemon, *config);
            assert_eq!(daemon.active_wallpaper, "live");
            assert_eq!(daemon.clock.opacity, opacity.min(100));
            let saved: AppConfig = toml::from_str(&toml::to_string(&daemon).unwrap()).unwrap();
            let mut expected = panel.clock;
            expected.sanitize();
            assert_eq!(saved.clock, expected);
        }
    }

    #[test]
    fn legacy_scope_and_per_screen_widgets_survive_ipc_reconnect_and_primary_change() {
        let id = r"\\?\display#panel#2&abc";
        let mut panel: AppConfig = toml::from_str("[clock]\nenabled=true\n[stats]\nenabled=true").unwrap();
        let secondary = panel.widgets_for(id, false);
        assert!(!secondary.0.enabled && !secondary.1.enabled);
        assert!(panel.widgets_for(id, true).1.enabled);
        panel.apply_clock_to_all(panel.clock);
        assert!(!panel.widgets_for(id, false).1.enabled);
        panel.display_clocks.insert("first".into(), secondary.0);
        let mut clock = panel.clock;
        clock.scale = 165;
        clock.color = [17, 80, 128];
        panel.display_clocks.insert(id.into(), clock);
        let mut stats = panel.stats;
        stats.offset_x = 1234;
        stats.shadow = false;
        panel.display_stats.insert("first".into(), stats);
        panel.display_stats.insert(id.into(), secondary.1);
        let bytes = serde_json::to_vec(&IpcRequest::UpdateConfig {
            config: Box::new(panel),
            pause_rules: crate::ipc::PauseRulesMask::default(),
        })
        .unwrap();
        let IpcRequest::UpdateConfig { config, .. } = serde_json::from_slice(&bytes).unwrap() else { unreachable!() };
        let mut daemon = AppConfig::default();
        merge_ui_settings(&mut daemon, *config);
        let mut saved: AppConfig = toml::from_str(&toml::to_string(&daemon).unwrap()).unwrap();
        for primary in [false, true] {
            assert_eq!(saved.widgets_for(id, primary), (clock, secondary.1));
            let (c, s) = saved.widgets_for("first", !primary);
            assert!(!c.enabled && s.enabled && !s.shadow);
            assert_eq!(s.offset_x, 1000);
        }
        saved.apply_stats_to_all(saved.stats);
        assert!(saved.widgets_for(id, false).1.enabled);
        assert!(!saved.widgets_for("first", true).0.enabled);
        saved.display_clocks.remove("first");
        assert!(saved.widgets_for("first", false).0.enabled);
        saved.apply_clock_to_all(clock);
        assert_eq!(saved.widgets_for("new", false), (clock, saved.stats));
    }

    #[test]
    fn pending_removal_blocks_reimport_and_overlapping_bundle_only() {
        let clip = RemovalScope::new(r"\\?\C:\Library\Scene\clip.mp4", false);
        let bundle = RemovalScope::new("c:/library/scene/", true);
        assert!(clip.overlaps(&RemovalScope::new("C:/Library/Scene/clip.mp4", false)));
        assert!(clip.overlaps(&bundle));
        assert!(bundle.overlaps(&clip));
        assert!(!clip.overlaps(&RemovalScope::new("c:/library/scene/other.mp4", false)));
        assert!(!bundle.overlaps(&RemovalScope::new("c:/library/scene2/clip.mp4", false)));
    }

    #[test]
    fn delayed_removal_keeps_metadata_until_the_worker_commits() {
        for success in [false, true] {
            let mut cfg = AppConfig::default();
            let entry = CustomWallpaper {
                id: "clip".into(), name: "Saved title".into(), path: "clip.mp4".into(),
                description: String::new(), kind: CustomWallpaperKind::Video,
                video_width: None, video_height: None, video_fps: None, file_size_bytes: None,
            };
            cfg.toggle_favorite(&entry.id);
            cfg.wallpaper_overrides.insert(entry.id.clone(), Default::default());
            let (tx, result) = mpsc::channel();
            let job = PendingRemoval {
                scope: RemovalScope::new(&entry.path, false),
                entry, position: 0, result, reply: mpsc::channel().0,
            };
            assert!(job.finish(&mut cfg).is_none());
            assert!(cfg.is_favorite("clip"));
            if success {
                tx.send(IpcResponse::Ok).unwrap();
            }
            drop(tx);
            assert!(job.finish(&mut cfg).is_some());
            assert_eq!(cfg.is_favorite("clip"), !success);
            assert_eq!(cfg.wallpaper_overrides.contains_key("clip"), !success);
            assert_eq!(cfg.custom_wallpapers.is_empty(), success);
        }
    }

    #[test]
    fn applied_selection_reports_persistence_errors_to_the_panel() {
        let mut cfg = AppConfig::default();
        let path = std::env::temp_dir().join(format!("ow_apply_{}.toml", std::process::id()));
        cfg.active_wallpaper.push_str("_changed");
        assert!(matches!(persist_applied_wallpaper(&cfg, &path), IpcResponse::Ok));
        assert_eq!(AppConfig::load_from_path(&path).active_wallpaper, cfg.active_wallpaper);
        assert!(matches!(persist_applied_wallpaper(&cfg, &path.join("config.toml")),
            IpcResponse::Error { message } if message.contains("could not save")));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_library_save_does_not_publish_the_edit() {
        let mut cfg = AppConfig::default();
        let base = std::env::temp_dir().join(format!("ow_edit_{}", std::process::id()));
        std::fs::write(&base, b"file where a folder is expected").unwrap();
        let result = save_library_edit(&mut cfg, &base.join("settings.toml"), |next| {
            Ok(next.toggle_favorite("test-id"))
        });
        assert!(result.is_err());
        assert!(!cfg.is_favorite("test-id"));
        std::fs::remove_file(&base).unwrap();
        save_library_edit(&mut cfg, &base, |next| Ok(next.toggle_favorite("test-id"))).unwrap();
        assert!(cfg.is_favorite("test-id"));
        assert!(AppConfig::load_from_path(&base).is_favorite("test-id"));
        std::fs::remove_file(base).unwrap();
    }

    #[test]
    fn audit_truncated_media_on_unicode_paths_fails_cleanly() {
        let root = std::env::temp_dir().join(format!("ow_media_{}", std::process::id()));
        let folder = root.join("خلفيات 🌒").join("day and night").join("画面".repeat(18));
        std::fs::create_dir_all(&folder).unwrap();
        for (ext, kind, bytes) in [
            ("png", CustomWallpaperKind::Image, &b"\\x89PNG\\r\\n\\x1a\\n"[..]),
            ("jpg", CustomWallpaperKind::Image, &b"\\xff\\xd8\\xff\\xe0"[..]),
            ("webp", CustomWallpaperKind::Image, &b"RIFF0000WEBPVP8 "[..]),
            ("mp4", CustomWallpaperKind::Video, &b"\\0\\0\\0\\x18ftypmp42"[..]),
            ("glb", CustomWallpaperKind::Scene3D, &b"glTF\\x02\\0\\0\\0"[..]),
        ] {
            let path = folder.join(format!("ليلة 01.{ext}"));
            std::fs::write(&path, bytes).unwrap();
            assert!(validate_wallpaper_asset(&path, &kind).is_err(), "{ext}");
        }
        let ok = folder.join("نجوم ⭐.png");
        image::RgbaImage::new(8, 8).save(&ok).unwrap();
        assert!(validate_wallpaper_asset(&ok, &CustomWallpaperKind::Image).is_ok());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn validate_wallpaper_asset_rejects_corrupt_and_missing_files() {
        let tmp = std::env::temp_dir().join(format!("ourwallpaper_val_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let zero = tmp.join("zero.mp4");
        let fake = tmp.join("fake.mp4");
        let bad_glb = tmp.join("bad.glb");
        let bad_web = tmp.join("notes.txt");
        let bad_par = tmp.join("ourwallpaper_parallax.json");
        std::fs::write(&zero, b"").unwrap();
        std::fs::write(&fake, b"plain text pretending to be mp4").unwrap();
        std::fs::write(&bad_glb, b"glTF_broken").unwrap();
        std::fs::write(&bad_web, b"not html").unwrap();
        std::fs::write(&bad_par, r#"{"layers":[{"path":"missing.png","depth":0.5,"scale":1.0}]}"#)
            .unwrap();

        assert!(validate_wallpaper_asset(&zero, &CustomWallpaperKind::Video).is_err());
        assert!(validate_wallpaper_asset(&fake, &CustomWallpaperKind::Video).is_err());
        assert!(validate_wallpaper_asset(&bad_glb, &CustomWallpaperKind::Scene3D).is_err());
        assert!(validate_wallpaper_asset(&bad_web, &CustomWallpaperKind::Web3D).is_err());
        assert!(validate_wallpaper_asset(&bad_par, &CustomWallpaperKind::Parallax3D).is_err());
        assert!(
            validate_wallpaper_asset(&tmp.join("does_not_exist.html"), &CustomWallpaperKind::Web3D)
                .is_err()
        );

        let ok_html = tmp.join("index.html");
        std::fs::write(&ok_html, "<!doctype html>").unwrap();
        assert!(validate_wallpaper_asset(&ok_html, &CustomWallpaperKind::Web3D).is_ok());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pick_next_cycle_wallpaper_handles_zero_one_many_and_skips_missing_files() {
        let tmp = std::env::temp_dir().join(format!(
            "ourwallpaper_cycle_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // 0 wallpapers (empty builtins + 0 custom) -> None
        let empty_cfg = AppConfig::default();
        assert_eq!(pick_next_cycle_wallpaper(&empty_cfg, &[]), None);

        // 1 wallpaper (only Starfield Nebula) -> None (no redundant rebuild)
        assert_eq!(
            pick_next_cycle_wallpaper(&empty_cfg, &[DEFAULT_WALLPAPER_ID]),
            None
        );

        // Multiple wallpapers where next entry is missing on disk -> skips missing and picks valid one!
        let valid_mp4 = tmp.join("valid.mp4");
        std::fs::write(&valid_mp4, b"dummy").unwrap();
        let missing_mp4 = tmp.join("missing.mp4");

        let mut cfg = AppConfig {
            active_wallpaper: DEFAULT_WALLPAPER_ID.to_string(),
            ..Default::default()
        };
        cfg.custom_wallpapers = vec![
            CustomWallpaper {
                id: "wp_missing".to_string(),
                name: "Missing".to_string(),
                kind: CustomWallpaperKind::Video,
                path: missing_mp4.to_string_lossy().to_string(),
                description: String::new(),
                video_width: None,
                video_height: None,
                video_fps: None,
                file_size_bytes: None,
            },
            CustomWallpaper {
                id: "wp_valid".to_string(),
                name: "Valid".to_string(),
                kind: CustomWallpaperKind::Video,
                path: valid_mp4.to_string_lossy().to_string(),
                description: String::new(),
                video_width: None,
                video_height: None,
                video_fps: None,
                file_size_bytes: None,
            },
        ];

        assert_eq!(
            pick_next_cycle_wallpaper(&cfg, &[DEFAULT_WALLPAPER_ID]).as_deref(),
            Some("wp_valid")
        );
        cfg.active_wallpaper = "wp_valid".to_string();
        assert_eq!(
            pick_next_cycle_wallpaper(&cfg, &[DEFAULT_WALLPAPER_ID]).as_deref(),
            Some(DEFAULT_WALLPAPER_ID)
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn spanned_surface_requires_all_current_displays_to_be_occluded() {
        let monitors: Vec<_> = (0..2)
            .map(|index| crate::platform::win32_desktop::MonitorDesc {
                interface_id: String::new(),
                index,
                device_name: format!("display{index}"),
                is_primary: index == 0,
                width: 1920,
                height: 1080,
                x: 1920 * index as i32,
                y: 0,
            })
            .collect();
        let mut covered = HashSet::from(["display0".to_owned(), "disconnected".to_owned()]);
        assert!(!span_fully_covered(&monitors, &covered));
        covered.insert("display1".into());
        assert!(span_fully_covered(&monitors, &covered));
        assert!(!span_fully_covered(&[], &covered));
    }

    #[test]
    fn audit_uncapped_idle_and_lost_surfaces_do_not_busy_spin() {
        assert_eq!(frame_limit(0, false, false), 120);
        assert_eq!(frame_limit(0, false, true), 0);
        assert_eq!(frame_limit(0, true, true), 60);
        assert_eq!(frame_limit(30, false, false), 30);
    }

    #[test]
    fn quit_waits_for_studio_but_never_forever() {
        // A title no window has, so a real Studio on this desktop is never touched.
        let title = "OurWallpaper quit test, no such window";
        let now = Instant::now();
        assert!(StudioQuit::new(now).poll(title, &mut None, now));

        let process = Command::new("ping").args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null()).creation_flags(CREATE_NO_WINDOW).spawn().unwrap();
        let pid = process.id();
        let mut child = Some(StudioChild { process, state: StudioState::Starting(now) });
        let mut quit = StudioQuit::new(now);
        assert!(!quit.poll(title, &mut child, now + Duration::from_secs(3)));
        assert!(is_process_alive(pid));
        assert!(quit.poll(title, &mut child, now + Duration::from_secs(4)));
        assert!(child.is_none());
        let start = Instant::now();
        while is_process_alive(pid) {
            assert!(start.elapsed().as_secs() < 5, "stuck Studio survived quit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn studio_startup_has_a_deadline_and_recovers_transient_hangs() {
        let t = Instant::now();
        let mut state = StudioState::Starting(t);
        state.observe(t + STUDIO_TIMEOUT / 2, false);
        assert_eq!(state, StudioState::Starting(t));
        state.observe(t + STUDIO_TIMEOUT, false);
        assert_eq!(state, StudioState::TimedOut);
        let mut state = StudioState::Starting(t);
        state.observe(t, true);
        assert_eq!(state, StudioState::Ready);
        state.observe(t + STUDIO_TIMEOUT, false);
        assert_eq!(state, StudioState::Unresponsive(t + STUDIO_TIMEOUT));
        state.observe(t + STUDIO_TIMEOUT * 2, true);
        assert_eq!(state, StudioState::Ready);
        state.observe(t + STUDIO_TIMEOUT * 3, false);
        state.observe(t + STUDIO_TIMEOUT * 4, false);
        assert_eq!(state, StudioState::TimedOut);
    }

    #[test]
    fn static_queue_cancels_pending_and_active_wallpaper_for_deletion() {
        let mut q = StaticQueue::default();
        let (tx, rx) = mpsc::channel();
        q.enqueue(StaticJob {
            gpu: None,
            config: AppConfig::default(),
            wallpaper: "wp_a".to_string(),
            reply: Some(tx),
        });
        let (active_job, cancel) = q.take().expect("active job");
        assert_eq!(active_job.wallpaper, "wp_a");
        assert!(!cancel.load(std::sync::atomic::Ordering::Relaxed));

        // Cancelling an unrelated wallpaper must not touch wp_a.
        q.cancel_for("wp_other");
        assert!(!cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!q.cancelled);

        // Cancelling wp_a flips its atomic cancel flag immediately.
        q.cancel_for("wp_a");
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(q.cancelled);
        q.clear_active();
        assert!(q.active_wallpaper.is_none());
        drop(active_job);
        let _ = rx.try_recv();

        // Queued pending job for wp_b is cancelled cleanly when wp_b is deleted.
        let (tx_b, rx_b) = mpsc::channel();
        q.enqueue(StaticJob {
            gpu: None,
            config: AppConfig::default(),
            wallpaper: "wp_b".to_string(),
            reply: Some(tx_b),
        });
        q.cancel_for("wp_b");
        assert!(q.pending.is_none());
        assert!(matches!(rx_b.try_recv(), Ok(IpcResponse::Error { .. })));
    }

    #[test]
    #[ignore = "interactive Windows desktop, set OURWALLPAPER_TEST_MP4 to a short local H.264 clip"]
    fn desktop_paused_rebuild_renders_video_and_distinct_stills() -> Result<()> {
        let clip = std::env::var("OURWALLPAPER_TEST_MP4")?;
        let root = std::env::temp_dir().join(format!("ow_paused_rebuild_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        let img1 = root.join("still_a.png");
        let img2 = root.join("still_b.png");
        image::RgbaImage::from_pixel(64, 64, image::Rgba([20, 120, 220, 255])).save(&img1)?;
        image::RgbaImage::from_pixel(64, 64, image::Rgba([220, 80, 40, 255])).save(&img2)?;

        let host = discover_desktop_host()?;
        let mut cfg = AppConfig {
            monitor_layout: crate::config::MonitorLayout::PerMonitor,
            active_wallpaper: "vid".to_string(),
            ..Default::default()
        };
        for (id, kind, path) in [
            ("vid", CustomWallpaperKind::Video, std::path::PathBuf::from(&clip)),
            ("still_a", CustomWallpaperKind::Image, img1),
            ("still_b", CustomWallpaperKind::Image, img2),
        ] {
            cfg.custom_wallpapers.push(serde_json::from_value(serde_json::json!({
                "id": id, "kind": kind, "name": id, "path": path,
            }))?);
        }

        // 1. Rebuild renderer during visual pause with a Video wallpaper: must present 1 frame
        //    on every display and then immediately re-pause + unload the decoder.
        let mut renderer = Renderer::new(&host, &cfg)?;
        let mut video_slots = HashMap::new();
        let visible = HashSet::new();
        sync_video_decoders(&renderer, &mut video_slots, &cfg, true);
        prepare_rebuilt_renderer_for_pause(&mut renderer, &video_slots, &cfg, false, &visible);
        assert!(
            video_slots.values().any(|s| !s.decoder.is_paused()),
            "unpresented video slot should wake briefly for freeze-frame bootstrap"
        );
        let mut deadline = None;
        let start = Instant::now();
        while !video_slots.values().all(|s| s.decoder.is_paused()) {
            finish_frozen_videos(&mut renderer, &mut video_slots, &cfg, &visible, &mut deadline);
            pump_win32_messages();
            anyhow::ensure!(start.elapsed().as_secs() < 8, "frozen video bootstrap timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        let errs: Vec<_> = video_slots.values().map(|s| (s.decoder.is_paused(), s.last_seq, s.decoder.last_error())).collect();
        let pres: Vec<_> = (0..renderer.surfaces.len()).map(|i| (renderer.surfaces[i].monitor_name.clone(), renderer.surfaces[i].wallpaper_id.clone(), renderer.has_presented_surface(i))).collect();
        assert!(
            (0..renderer.surfaces.len()).all(|i| renderer.has_presented_surface(i)),
            "every video display must have presented its freeze-frame: surfaces={pres:?} slots={errs:?}"
        );
        assert!(video_slots.values().all(|s| s.decoder.is_paused()));

        // 2. Rebuild renderer during visual pause with distinct stills per monitor: must finish
        //    ALL visible stills before clearing freeze_pending.
        cfg.active_wallpaper = "still_a".to_string();
        if renderer.monitors.len() >= 2 {
            cfg.per_monitor_wallpapers
                .insert(renderer.monitors[1].device_name.clone(), "still_b".to_string());
        }
        renderer = renderer.reattach(&host, &cfg)?;
        video_slots.clear();
        sync_video_decoders(&renderer, &mut video_slots, &cfg, true);
        prepare_rebuilt_renderer_for_pause(&mut renderer, &video_slots, &cfg, false, &visible);
        let start = Instant::now();
        while !(0..renderer.surfaces.len()).all(|i| renderer.has_presented_surface(i)) {
            renderer.finish_frozen_stills(&cfg, &visible);
            pump_win32_messages();
            anyhow::ensure!(start.elapsed().as_secs() < 8, "multi-still frozen rebuild timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        // One more pass ensures final freeze cleanup completes once all stills are presented.
        renderer.finish_frozen_stills(&cfg, &visible);
        assert!((0..renderer.surfaces.len()).all(|i| renderer.has_presented_surface(i)));

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    #[ignore = "interactive Windows desktop, set OURWALLPAPER_TEST_MP4 to a short local H.264 clip"]
    fn desktop_vram_release_to_visible_pause_presents_video_frame() -> Result<()> {
        let clip = std::env::var("OURWALLPAPER_TEST_MP4")?;
        let host = discover_desktop_host()?;
        let mut cfg = AppConfig {
            monitor_layout: crate::config::MonitorLayout::PerMonitor,
            active_wallpaper: "vid".to_string(),
            ..Default::default()
        };
        cfg.custom_wallpapers.push(serde_json::from_value(serde_json::json!({
            "id": "vid",
            "kind": CustomWallpaperKind::Video,
            "name": "vid",
            "path": clip,
        }))?);

        let mut renderer = Renderer::new(&host, &cfg)?;
        let mut video_slots = HashMap::new();
        sync_video_decoders(&renderer, &mut video_slots, &cfg, false);

        // Warm up until every display presents a live video frame.
        let visible = HashSet::new();
        let start = Instant::now();
        while !(0..renderer.surfaces.len()).all(|i| renderer.has_presented_surface(i)) {
            for (key, slot) in video_slots.iter_mut() {
                slot.decoder.visit_newer(&mut slot.last_seq, |frame| {
                    renderer.upload_shared_video_frame(key, &slot.surface_indices, frame, &cfg, &visible);
                });
            }
            let _ = renderer.render_frame(&cfg, &visible);
            pump_win32_messages();
            anyhow::ensure!(start.elapsed().as_secs() < 8, "initial video warmup timed out");
            std::thread::sleep(Duration::from_millis(10));
        }

        // 1. Enter occluded VRAM-released pause (e.g., fullscreen game covers all displays).
        for slot in video_slots.values() {
            slot.decoder.set_paused(true);
            let _ = slot.decoder.wait_until_unloaded(Duration::from_millis(200));
        }
        renderer.release_vram_for_pause();
        assert!(renderer.is_vram_released());
        assert!((0..renderer.surfaces.len()).all(|i| !renderer.has_presented_surface(i)));

        // 2. Transition directly from VRAM release to visible pause (e.g., exit game onto Battery).
        transition_paused_to_visible_freeze(&mut renderer, &video_slots, &cfg, &visible);
        assert!(!renderer.is_vram_released());
        assert!(
            video_slots.values().any(|s| !s.decoder.is_paused()),
            "video decoder must wake briefly for freeze-frame recovery after VRAM release"
        );

        let mut deadline = None;
        let t_recover = Instant::now();
        while !video_slots.values().all(|s| s.decoder.is_paused()) {
            finish_frozen_videos(&mut renderer, &mut video_slots, &cfg, &visible, &mut deadline);
            pump_win32_messages();
            anyhow::ensure!(
                t_recover.elapsed().as_secs() < 8,
                "VRAM release -> visible pause video recovery timed out"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(
            (0..renderer.surfaces.len()).all(|i| renderer.has_presented_surface(i)),
            "every video display must present a freeze frame instead of staying blank"
        );
        assert!(video_slots.values().all(|s| s.decoder.is_paused()));

        // Verify decoders stay unloaded (0 new frames) once frozen.
        let seqs_before: Vec<u64> = video_slots.values().map(|s| s.last_seq).collect();
        std::thread::sleep(Duration::from_millis(250));
        for (slot, before) in video_slots.values_mut().zip(seqs_before) {
            let mut probe = before;
            assert!(
                !slot.decoder.visit_newer(&mut probe, |_| {}),
                "paused video decoder must produce 0 frames after freeze recovery"
            );
        }
        Ok(())
    }

    #[test]
    fn web3d_crash_guard_rebuilds_then_falls_back_within_window() {
        let mut guard = Web3DCrashGuard::default();
        let t0 = Instant::now();
        assert_eq!(guard.record_crash("web_scene_1", t0), Web3DRecoveryAction::Rebuild);
        assert_eq!(
            guard.record_crash("web_scene_1", t0 + Duration::from_secs(5)),
            Web3DRecoveryAction::Rebuild
        );
        // Third crash within 60s triggers clean fallback to Starfield Nebula.
        assert_eq!(
            guard.record_crash("web_scene_1", t0 + Duration::from_secs(12)),
            Web3DRecoveryAction::FallbackToDefault
        );
        // Unrelated wallpaper has its own crash history.
        assert_eq!(
            guard.record_crash("web_scene_2", t0 + Duration::from_secs(15)),
            Web3DRecoveryAction::Rebuild
        );
        // Once the 60s window passes, recovery can rebuild cleanly again.
        assert_eq!(
            guard.record_crash("web_scene_1", t0 + Duration::from_secs(90)),
            Web3DRecoveryAction::Rebuild
        );
    }

    #[test]
    fn gpu_device_lost_rebuild_respects_flag_and_cooldown() {
        let t0 = Instant::now();
        assert!(!should_attempt_gpu_rebuild(false, None, t0));
        assert!(should_attempt_gpu_rebuild(true, None, t0));
        assert!(!should_attempt_gpu_rebuild(
            true,
            Some(t0),
            t0 + Duration::from_millis(500)
        ));
        assert!(should_attempt_gpu_rebuild(
            true,
            Some(t0),
            t0 + Duration::from_secs(2)
        ));
    }
}
