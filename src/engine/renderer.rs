use crate::config::{
    AppConfig, CustomWallpaperKind, MonitorLayout,
};
use crate::engine::scene3d::{
    GpuParallaxSceneState, GpuScene3DState, ParallaxPipelines, Scene3DPipelines, Scene3DSource,
};
use crate::engine::shaders::{VIDEO_BLIT_WGSL, ValidatedWgslProgram, find_builtin, validate_wgsl};
use crate::engine::uniforms::{ShaderUniforms, VideoUniforms};
use crate::engine::video::{VideoFrameBuffer, VideoPixelFormat};
use crate::engine::webview3d::WebViewWallpaperHost;
use crate::platform::win32_desktop::{
    DesktopAttachMode, DesktopHost, MonitorDesc, WallpaperWindow, create_wallpaper_window,
    cursor_position, enumerate_monitors, monitor_topology_signature, virtual_desktop_rect,
};
use anyhow::{Context, Result, bail};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use wgpu::util::DeviceExt;

#[derive(Debug, Clone)]
pub enum WallpaperSource {
    Wgsl(String),
    Video { path: String, still: bool },
    Scene3D(Scene3DSource),
    Parallax3D { manifest_path: PathBuf },
    Web3D { html_path: String },
}

pub struct ResolvedWallpaper {
    pub id: String,
    pub source: WallpaperSource,
}

struct ShaderSurfaceState {
    compiled: ValidatedWgslProgram,
    pipeline: Option<wgpu::RenderPipeline>,
    uniform_buffer: wgpu::Buffer,
    bind_group: wgpu::BindGroup,
}

struct SharedVideoTexEntry {
    width: u32,
    height: u32,
    format: VideoPixelFormat,
    primary_texture: Arc<wgpu::Texture>,
    uv_texture: Arc<wgpu::Texture>,
    generation: u64,
}

struct VideoSurfaceState {
    color: [[f32; 4]; 2],
    video_path: String,
    still: bool,
    video_width: u32,
    video_height: u32,
    pixel_format: VideoPixelFormat,
    primary_texture: Option<Arc<wgpu::Texture>>,
    uv_texture: Option<Arc<wgpu::Texture>>,
    tex_generation: u64,
    bind_group: Option<wgpu::BindGroup>,
    uniform_buffer: wgpu::Buffer,
    last_loop_fade: f32,
    last_loop_wrap_gen: u64,
    last_tuning_bits: [u32; 14],
    smooth_cursor: [f32; 2],
    dirty: bool,
    has_frame: bool,
}

/// Pure per-surface Smart Focus Blur / Dim animation state machine.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct FocusBlurState {
    pub factor: f32,
}

impl FocusBlurState {
    /// Advance smooth ease-in (0.28s) when an app window occupies the display, or ease-out (0.32s)
    /// when the desktop is clear / feature disabled. Returns `(factor, is_animating)`.
    pub fn step(&mut self, occupied: bool, enabled: bool, dt: f32) -> (f32, bool) {
        let target = if enabled && occupied { 1.0 } else { 0.0 };
        let diff = target - self.factor;
        if diff.abs() <= 0.001 {
            self.factor = target;
            return (self.factor, false);
        }
        let rate = if target > self.factor { 1.0 / 0.28 } else { 1.0 / 0.32 };
        let step = (dt.max(0.0) * rate).min(diff.abs());
        self.factor = (self.factor + diff.signum() * step).clamp(0.0, 1.0);
        let animating = (target - self.factor).abs() > 0.001;
        if !animating {
            self.factor = target;
        }
        (self.factor, animating)
    }
}

/// Pure OLED Idle Auto-Dim / Pure Black fade state machine.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct OledIdleState {
    pub fade: f32,
}

impl OledIdleState {
    /// Advance idle fade: smoothly fades `0.0 -> 1.0` over 2.5s once `idle_secs >= timeout_mins * 60`,
    /// and wakes rapidly (`1.0 -> 0.0` in 0.18s) on mouse/keyboard activity.
    pub fn step(
        &mut self,
        idle_secs: u64,
        cfg: crate::config::OledIdleConfig,
        dt: f32,
    ) -> (f32, bool) {
        let threshold = u64::from(cfg.sanitized().timeout_mins) * 60;
        let target = if cfg.enabled && idle_secs >= threshold {
            1.0
        } else {
            0.0
        };
        let diff = target - self.fade;
        if diff.abs() <= 0.001 {
            self.fade = target;
            return (self.fade, false);
        }
        let rate = if target > self.fade { 1.0 / 2.5 } else { 1.0 / 0.18 };
        let step = (dt.max(0.0) * rate).min(diff.abs());
        self.fade = (self.fade + diff.signum() * step).clamp(0.0, 1.0);
        let animating = (target - self.fade).abs() > 0.001;
        if !animating {
            self.fade = target;
        }
        (self.fade, animating)
    }
}

/// Compute shader `oled_dim` amount (`0.0` = full brightness, `0.85` = soft dim 15%, `1.0` = `#000000` pure black).
pub(crate) fn oled_dim_amount(fade: f32, action: crate::config::OledIdleAction) -> f32 {
    let t = fade.clamp(0.0, 1.0);
    let smooth = t * t * (3.0 - 2.0 * t);
    match action {
        crate::config::OledIdleAction::Dim => smooth * 0.85,
        crate::config::OledIdleAction::PureBlack => smooth,
    }
}

// A fresh channel is the generation token. Dropping the receiver on pause,
// switch or renderer replacement also drops a completed full-size frame.
struct StillJob {
    path: String,
    cancel: Arc<AtomicBool>,
    result: std::sync::mpsc::Receiver<Result<VideoFrameBuffer>>,
}

impl Drop for StillJob {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

impl StillJob {
    fn decode(path: &str, limit: u32, cancel: &AtomicBool) -> Result<VideoFrameBuffer> {
        anyhow::ensure!(!cancel.load(Ordering::Acquire), "Cancelled");
        let image = crate::engine::thumbnail::load_still(std::path::Path::new(path))?;
        let (width, height) = image.dimensions();
        anyhow::ensure!(width.max(height) <= limit, "Image exceeds this GPU's texture size limit");
        let mut primary = image.into_raw();
        for block in primary.chunks_mut(64 * 1024) {
            anyhow::ensure!(!cancel.load(Ordering::Acquire), "Cancelled");
            for pixel in block.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
        Ok(VideoFrameBuffer {
            width, height, primary, primary_stride: width * 4,
            format: VideoPixelFormat::Bgra,
            ..Default::default()
        })
    }

    fn poll(job: &mut Option<Self>, path: &str, limit: u32) -> Option<Result<VideoFrameBuffer>> {
        if let Some(current) = job {
            if current.path != path { return None; }
            let value = match current.result.try_recv() {
                Ok(value) => value,
                Err(std::sync::mpsc::TryRecvError::Empty) => return None,
                Err(_) => Err(anyhow::anyhow!("Image worker stopped")),
            };
            *job = None;
            return Some(value);
        }
        // Bound even overlapping renderer generations to one decoder. Never wait
        // for a blocked filesystem or codec on the IPC/render thread.
        static BUSY: AtomicBool = AtomicBool::new(false);
        if BUSY.swap(true, Ordering::AcqRel) { return None; }
        struct Permit;
        impl Drop for Permit {
            fn drop(&mut self) { BUSY.store(false, Ordering::Release); }
        }
        let permit = Permit;
        let (tx, result) = std::sync::mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let source = path.to_owned();
        let worker = std::thread::Builder::new().name("still-restore".into()).spawn(move || {
            let _permit = permit;
            let frame = Self::decode(&source, limit, &flag);
            if !flag.load(Ordering::Acquire) {
                let _ = tx.send(frame);
            }
        });
        if let Err(err) = worker { return Some(Err(err.into())); }
        *job = Some(Self { path: path.into(), cancel, result });
        None
    }
}

fn upload_still(
    device: &wgpu::Device, queue: &wgpu::Queue, frame: VideoFrameBuffer, generation: u64,
) -> SharedVideoTexEntry {
    let (width, height) = (frame.width, frame.height);
    let (color, uv) = create_video_textures(device, &frame);
    write_video_frame_to_textures(queue, &color, &uv, &frame);
    // A poster can be restored while both swapchains are unavailable. Submit its
    // one-time upload independently so repeated restores cannot retain staging data.
    queue.submit([]);
    SharedVideoTexEntry {
        width, height, format: frame.format, generation,
        primary_texture: Arc::new(color), uv_texture: Arc::new(uv),
    }
}

impl VideoSurfaceState {
    fn bind_shared(&mut self, device: &wgpu::Device, layout: &wgpu::BindGroupLayout,
                   sampler: &wgpu::Sampler, entry: &SharedVideoTexEntry) {
        let y_view = entry.primary_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let uv_view = entry.uv_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Video Frame BindGroup"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        self.primary_texture = Some(Arc::clone(&entry.primary_texture));
        self.uv_texture = Some(Arc::clone(&entry.uv_texture));
        self.tex_generation = entry.generation;
        self.bind_group = Some(bind_group);
        self.video_width = entry.width;
        self.video_height = entry.height;
        self.pixel_format = entry.format;
    }


    // Presentation owns the last visible image. Decoder input textures can be
    // dropped independently. Do not present again until a fresh frame arrives.
    fn release_frame(&mut self) -> bool {
        let released = self.primary_texture.is_some() || self.uv_texture.is_some()
            || self.bind_group.is_some();
        self.bind_group = None;
        self.primary_texture = None;
        self.uv_texture = None;
        self.tex_generation = 0;
        self.has_frame = false;
        self.dirty = false;
        released
    }
}

enum SurfaceContent {
    Shader(ShaderSurfaceState),
    Video(VideoSurfaceState),
    Scene3D(Box<GpuScene3DState>),
    Parallax3D(Box<GpuParallaxSceneState>),
    Web3D(Box<WebViewWallpaperHost>),
}

impl SurfaceContent {
    // A partially occluded display can lose its meshes without entering a global pause.
    fn restore_visible_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        scene: Option<&Scene3DPipelines>,
        parallax: Option<&ParallaxPipelines>,
        size: (u32, u32),
    ) -> Result<()> {
        match self {
            Self::Scene3D(model) if model.is_released() => model.reload_if_released(
                device, queue, scene.context("Missing scene pipeline")?, size.0, size.1,
            ),
            Self::Parallax3D(layers) if !layers.has_layers() => layers.reload_if_released(
                device, queue, parallax.context("Missing parallax pipeline")?,
            ),
            _ => Ok(()),
        }
    }
}

// Count unsuccessful acquisitions per swap chain. A healthy monitor must
// never clear another monitor's streak of failed reconfigurations.
#[derive(Default)]
struct SurfaceFailures(u8);

impl SurfaceFailures {
    fn acquired(&mut self) {
        self.0 = 0;
    }

    fn needs_rebuild(&mut self) -> bool {
        self.0 = self.0.saturating_add(1);
        self.0 >= 3
    }
}

fn surface_extent(width: u32, height: u32, limit: u32) -> (u32, u32) {
    (width.clamp(1, limit), height.clamp(1, limit))
}

// Surface topology is immutable until the next layout rebuild. Each physical
// viewport owns only its two optional tile caches, even on one shared span.
#[derive(Default)]
struct DisplayWidgets {
    monitor: usize,
    occluded: bool,
    clock: super::clock::Layer,
    hud: super::clock::Hud,
    settings: (super::clock::ClockConfig, super::stats::Stats),
}

pub struct RenderSurface {
    failures: SurfaceFailures,
    pub window: Arc<WallpaperWindow>,
    pub monitor_name: String,
    pub wallpaper_id: String,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    content: SurfaceContent,
    restore_failures: u8,
    last_scene_failure: Option<Instant>,
    widgets: Vec<DisplayWidgets>,
    presented: bool,
    /// True once this HWND's swapchain holds a presented frame for its current wallpaper.
    /// Survives `pause_visible_freeze()`/`release_clock()` (unlike `presented`, which gates
    /// GPU texture replay in `snapshot()`), and resets only on rebuild, wallpaper change, or VRAM release.
    has_swapchain_frame: bool,
    widget_tick: Option<(u64, super::stats::Reading)>,
    presented_hud: String,
    fps: super::stats::FpsMeter,
    new_video_frame: bool,
    widget_shift: [i32; 2],
    fade: super::fade::Fade,
    focus_blur: FocusBlurState,
    shader_time: f64,
}

impl RenderSurface {
    fn acquire(&self) -> wgpu::CurrentSurfaceTexture {
        #[cfg(test)]
        if TEST_TIMEOUT.get() {
            return wgpu::CurrentSurfaceTexture::Timeout;
        }
        self.surface.get_current_texture()
    }

    pub(crate) fn restore_failed(&self) -> bool {
        self.restore_failures >= 2
    }

    fn record_restore_error(&mut self) {
        self.restore_failures = self.restore_failures.saturating_add(1);
        self.last_scene_failure = Some(Instant::now());
    }

    fn update_clock(&mut self, device: &wgpu::Device, queue: &wgpu::Queue,
                    monitors: &[MonitorDesc], reading: super::stats::Reading, now: Instant) {
        let mut changed = false;
        let fps = self.fps.read(now);
        for widget in &mut self.widgets {
            let canvas = super::clock::Canvas {
                size: [self.config.width, self.config.height],
                origin: [self.window.screen_x, self.window.screen_y],
                name: &self.monitor_name,
                monitors: std::slice::from_ref(&monitors[widget.monitor]),
            };
            let (clock, stats) = widget.settings;
            let reading = super::stats::Reading { fps: fps.filter(|_| stats.fps), ..reading };
            changed |= widget.clock.update(device, queue, self.config.format, canvas, clock);
            changed |= widget.hud.update(device, queue, self.config.format, canvas,
                (clock, stats, reading), &widget.clock);
        }
        // Redraw held video frames when a tile is changed or removed.
        if changed
            && let SurfaceContent::Video(video) = &mut self.content
        {
            video.dirty = true;
        }
    }

    fn release_clock(&mut self) -> bool {
        self.presented = false;
        self.presented_hud.clear();
        self.fps = Default::default();
        let mut released = self.fade.clear();
        for widget in &mut self.widgets {
            released |= widget.clock.clear() | widget.hud.clear();
        }
        if released && let SurfaceContent::Video(video) = &mut self.content {
            video.dirty = true;
        }
        released
    }
}

#[cfg(test)]
thread_local! {
    // Exercise the real upload/presentation path while simulating an unavailable swapchain.
    static TEST_TIMEOUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub struct Renderer {
    preference: crate::config::GpuPreference,
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface_format: wgpu::TextureFormat,
    shader_bgl: wgpu::BindGroupLayout,
    shader_pipeline_layout: wgpu::PipelineLayout,
    video_bgl: wgpu::BindGroupLayout,
    video_pipeline: wgpu::RenderPipeline,
    fade_pipeline: Option<wgpu::RenderPipeline>,
    sampler: super::stats::Sampler,
    pub(crate) night: Option<bool>,
    pub(crate) widgets_hidden: bool,
    video_sampler: wgpu::Sampler,
    /// Shared per-video-path GPU texture cache so multi-monitor setups showing the same video
    /// allocate ONE set of textures and perform ONE `queue.write_texture` upload per frame.
    still_job: Option<StillJob>,
    freeze_pending: bool,
    video_writes_pending: bool,
    draining_missed_frame: bool,
    shared_video_textures: HashMap<String, SharedVideoTexEntry>,
    video_tex_gen_counter: u64,
    /// Lazily initialized only when a `.glb`/`.gltf` or 2.5D parallax wallpaper is actually loaded.
    scene3d_pipelines: Option<Scene3DPipelines>,
    parallax_pipelines: Option<ParallaxPipelines>,
    host: DesktopHost,
    pub surfaces: Vec<RenderSurface>,
    pub monitors: Vec<MonitorDesc>,
    monitor_sig: Vec<(String, i32, i32, u32, u32, bool)>,
    pub attach_mode: DesktopAttachMode,
    shader_time: f64,
    last_frame_time: Instant,
    frame_counter: u64,
    pub video_frames_rendered: u64,
    pub shader_frames_rendered: u64,
    vram_released: bool,
    pub(crate) framing_preview: Option<(String, crate::config::Framing, Instant)>,
    occupied_monitors: HashSet<String>,
    system_idle_secs: u64,
    oled_idle: OledIdleState,
    oled_pure_black_active: bool,
    oled_black_presented: bool,
    device_lost: Arc<AtomicBool>,
}

// wgpu 30 reports OOM through the device error callback rather than
// CurrentSurfaceTexture. Schedule recovery on the owner thread.
fn report_device_error(lost: &AtomicBool, error: wgpu::Error) {
    if !lost.swap(true, Ordering::AcqRel) {
        log::error!("Uncaptured desktop GPU error, requesting rebuild: {error}");
    }
}

impl Renderer {
    pub fn playback_gpu(&self) -> super::video::PlaybackGpu {
        let info = self.adapter.get_info();
        super::video::PlaybackGpu { device: self.device.clone(), adapter: (info.vendor, info.device) }
    }

    /// Initialize `wgpu` and create desktop-attached render surfaces for all monitors
    /// (either spanning one canvas or per-monitor canvases according to `config.monitor_layout`).
    ///
    /// Engineering choice: Try native Windows DX12-only first so we avoid loading the heavy
    /// Vulkan ICD (~120+ MB extra working set on NVIDIA/AMD), falling back to Vulkan only if
    /// no DX12 adapter is available.
    pub fn new(host: &DesktopHost, config: &AppConfig) -> Result<Self> {
        Self::build(host, config, None)
    }

    // Replacing HWNDs should not recreate the DX12 device. Probe every
    // replacement surface, falling back to adapter selection on incompatibility.
    pub fn reattach(&self, host: &DesktopHost, config: &AppConfig) -> Result<Self> {
        Self::build(host, config, Some(self))
    }

    pub(crate) fn static_gpu(&self) -> (wgpu::Device, wgpu::Queue) {
        (self.device.clone(), self.queue.clone())
    }

    fn build(host: &DesktopHost, config: &AppConfig, previous: Option<&Self>) -> Result<Self> {
        let monitors = enumerate_monitors();
        let mut windows: Vec<(Arc<WallpaperWindow>, String)> = Vec::new();

        match config.monitor_layout {
            MonitorLayout::SpanAll => {
                let vd = virtual_desktop_rect();
                let win = create_wallpaper_window(
                    host,
                    "SpanAll".to_string(),
                    vd.x,
                    vd.y,
                    vd.width,
                    vd.height,
                )?;
                windows.push((Arc::new(win), "SpanAll".to_string()));
            }
            MonitorLayout::PerMonitor => {
                for mon in &monitors {
                    let win = create_wallpaper_window(
                        host,
                        mon.device_name.clone(),
                        mon.x,
                        mon.y,
                        mon.width,
                        mon.height,
                    )?;
                    windows.push((Arc::new(win), mon.device_name.clone()));
                }
            }
        }

        if windows.is_empty() {
            bail!("No desktop monitors available to attach OurWallpaper surfaces");
        }

        let reuse = previous.filter(|r| !r.needs_device_rebuild() && r.preference == config.gpu_preference).and_then(|r| {
            let mut surfaces = Vec::with_capacity(windows.len());
            for (window, name) in &windows {
                let surface = r.instance.create_surface(Arc::clone(window)).ok()?;
                if !r.adapter.is_surface_supported(&surface) {
                    return None;
                }
                surfaces.push((Arc::clone(window), name.clone(), surface));
            }
            Some((r, surfaces))
        });
        let (instance, raw_surfaces, adapter, device, queue, device_lost) = if let Some((r, surfaces)) = reuse {
            (r.instance.clone(), surfaces, r.adapter.clone(), r.device.clone(),
             r.queue.clone(), Arc::clone(&r.device_lost))
        } else {
            let (instance, raw_surfaces, adapter) = init_instance_and_adapter(config.gpu_preference, &windows)?;

            let info = adapter.get_info();
            log::info!(
                "Selected GPU adapter: '{}' ({:?}, backend={:?})",
                info.name,
                info.device_type,
                info.backend
            );

            let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                label: Some("OurWallpaper Device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                ..Default::default()
            }))
            .context("Failed to create wgpu logical device")?;

            let device_lost = Arc::new(AtomicBool::new(false));
            let error_flag = Arc::clone(&device_lost);
            device.on_uncaptured_error(Arc::new(move |error| report_device_error(&error_flag, error)));
            let lost_flag = Arc::clone(&device_lost);
            device.set_device_lost_callback(move |reason, msg| {
                if reason != wgpu::DeviceLostReason::Destroyed {
                    log::warn!("GPU device lost ({reason:?}): {msg}");
                    lost_flag.store(true, Ordering::Release);
                }
            });
            (instance, raw_surfaces, adapter, device, queue, device_lost)
        };

        let caps = raw_surfaces[0].2.get_capabilities(&adapter);
        // Prefer non-sRGB BGRA8/RGBA8 so Media Foundation video frames and built-in shaders
        // display with true native gamma without double-gamma washout.
        let surface_format = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .or_else(|| caps.formats.first().copied())
            .context("GPU surface reported no supported texture formats")?;

        let surface_count = raw_surfaces.len();
        let alpha_mode = caps
            .alpha_modes
            .iter()
            .copied()
            .find(|m| *m == wgpu::CompositeAlphaMode::Opaque)
            .or_else(|| caps.alpha_modes.first().copied())
            .unwrap_or(wgpu::CompositeAlphaMode::Auto);

        let shader_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Shader Uniform BGL"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT | wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });

        let shader_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Shader Pipeline Layout"),
                bind_group_layouts: &[Some(&shader_bgl)],
                immediate_size: 0,
            });

        let video_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Video Blit BGL"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let video_pipeline_layout =
            device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Video Blit Pipeline Layout"),
                bind_group_layouts: &[Some(&video_bgl)],
                immediate_size: 0,
            });

        let video_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("Video Blit Shader"),
            source: wgpu::ShaderSource::Wgsl(VIDEO_BLIT_WGSL.into()),
        });

        let video_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Video Blit Pipeline"),
            layout: Some(&video_pipeline_layout),
            vertex: wgpu::VertexState {
                module: &video_module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &video_module,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: surface_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        let video_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("Video Linear Sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let monitor_sig = monitor_topology_signature(&monitors);
        let mut renderer = Self {
            preference: config.gpu_preference,
            instance,
            adapter,
            device,
            queue,
            surface_format,
            shader_bgl,
            shader_pipeline_layout,
            video_bgl,
            video_pipeline,
            fade_pipeline: None,
            sampler: Default::default(),
            night: None,
            widgets_hidden: false,
            video_sampler,
            still_job: None,
            freeze_pending: false,
            video_writes_pending: false,
            draining_missed_frame: false,
            shared_video_textures: HashMap::new(),
            video_tex_gen_counter: 0,
            scene3d_pipelines: None,
            parallax_pipelines: None,
            host: *host,
            surfaces: Vec::new(),
            monitors,
            monitor_sig,
            attach_mode: host.mode,
            shader_time: 0.0,
            last_frame_time: Instant::now(),
            frame_counter: 0,
            video_frames_rendered: 0,
            shader_frames_rendered: 0,
            vram_released: false,
            framing_preview: None,
            occupied_monitors: HashSet::new(),
            system_idle_secs: 0,
            oled_idle: OledIdleState::default(),
            oled_pure_black_active: false,
            oled_black_presented: false,
            device_lost,
        };

        let max_tex_dim = renderer.device.limits().max_texture_dimension_2d.max(256);
        for (win, name, surface) in raw_surfaces {
            let (width, height) = surface_extent(win.width, win.height, max_tex_dim);
            let surf_config = wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format: surface_format,
                color_space: wgpu::SurfaceColorSpace::Auto,
                width,
                height,
                present_mode: pick_present_mode(&surface.get_capabilities(&renderer.adapter).present_modes, config.fps_cap, surface_count),
                desired_maximum_frame_latency: 1,
                alpha_mode,
                view_formats: vec![],
            };
            surface.configure(&renderer.device, &surf_config);

            let wp_id = config.wallpaper_for_monitor(&name).to_string();
            let resolved = resolve_wallpaper(&wp_id, config)
                .or_else(|_| resolve_wallpaper(crate::config::DEFAULT_WALLPAPER_ID, config))?;
            let (final_id, content) = match renderer.build_surface_content(&resolved, &win, &name) {
                Ok(c) => (resolved.id, c),
                Err(err) => {
                    log::warn!(
                        "Failed to build surface content '{}' for '{}' ({err}); falling back to {}",
                        resolved.id,
                        name,
                        crate::config::DEFAULT_WALLPAPER_ID
                    );
                    let fallback = resolve_wallpaper(crate::config::DEFAULT_WALLPAPER_ID, config)?;
                    let c = renderer.build_surface_content(&fallback, &win, &name)?;
                    (fallback.id, c)
                }
            };
            let is_web = matches!(content, SurfaceContent::Web3D(_));
            win.set_visible(!is_web);

            renderer.surfaces.push(RenderSurface {
                failures: Default::default(),
                window: win,
                widgets: renderer.monitors.iter().enumerate()
                    .filter(|(_, m)| name == "SpanAll" || name == m.device_name)
                    .map(|(monitor, _)| DisplayWidgets { monitor, ..Default::default() })
                    .collect(),
                monitor_name: name,
                wallpaper_id: final_id,
                surface,
                config: surf_config,
                content,
                restore_failures: 0,
                last_scene_failure: None,
                presented: false,
                has_swapchain_frame: false,
                widget_tick: None,
                presented_hud: String::new(),
                fps: Default::default(),
                new_video_frame: false,
                widget_shift: [0; 2],
                fade: Default::default(),
                focus_blur: FocusBlurState::default(),
                shader_time: 0.0,
            });
        }

        Ok(renderer)
    }

    pub(crate) fn mask_span_widgets(&mut self, covered: &HashSet<String>) {
        for surface in &mut self.surfaces {
            for widget in &mut surface.widgets {
                widget.occluded = covered.contains(&self.monitors[widget.monitor].device_name);
            }
        }
    }

    pub(crate) fn update_workspace_state(&mut self, occupied: &HashSet<String>, idle_secs: u64) {
        self.occupied_monitors.clone_from(occupied);
        self.system_idle_secs = idle_secs;
        if idle_secs < 5 {
            self.oled_pure_black_active = false;
            self.oled_black_presented = false;
        }
    }

    /// True once OLED Pure Black has finished fading to `#000000` AND presented a `#000000` frame
    /// across all visible surfaces, so decoders and the daemon loop can sleep at 0% GPU/VideoDecode.
    pub fn is_oled_pure_black_settled(&self) -> bool {
        self.oled_pure_black_active && self.oled_black_presented
    }

    pub fn sync_present_mode(&mut self, fps_cap: u32) {
        let count = self.surfaces.len();
        for surface in &mut self.surfaces {
            let caps = surface.surface.get_capabilities(&self.adapter);
            if caps.present_modes.is_empty() { continue; }
            let mode = pick_present_mode(&caps.present_modes, fps_cap, count);
            if mode != surface.config.present_mode {
                surface.config.present_mode = mode;
                surface.surface.configure(&self.device, &surface.config);
                if let SurfaceContent::Video(v) = &mut surface.content {
                    v.dirty = true;
                }
            }
        }
    }

    pub fn is_vram_released(&self) -> bool {
        self.vram_released
    }

    /// Returns `true` when the GPU device or DXGI swapchain entered a persistent lost state
    /// (e.g., driver reset / TDR / `Win+Ctrl+Shift+B`) and the daemon should rebuild `Renderer`.
    pub fn needs_device_rebuild(&self) -> bool {
        self.device_lost.load(Ordering::Acquire)
    }

    pub fn vram_mode_label_for(&self, paused: bool) -> &'static str {
        if self.vram_released {
            "Freed (Paused)"
        } else if paused {
            "Frozen (Visible)"
        } else {
            "Active"
        }
    }

    pub fn has_presented_surface(&self, idx: usize) -> bool {
        self.surfaces.get(idx).is_some_and(|s| s.has_swapchain_frame)
    }

    pub fn has_unpresented_videos(&self, hidden: &HashSet<String>) -> bool {
        self.surfaces.iter().any(|s| {
            !s.has_swapchain_frame
                && !hidden.contains(&s.monitor_name)
                && (s.monitor_name != "SpanAll" || hidden.is_empty())
                && matches!(&s.content, SurfaceContent::Video(v) if !v.still)
        })
    }

    fn has_unpresented_stills(&self, hidden: &HashSet<String>) -> bool {
        self.surfaces.iter().any(|s| {
            !s.has_swapchain_frame
                && s.restore_failures == 0
                && !hidden.contains(&s.monitor_name)
                && (s.monitor_name != "SpanAll" || hidden.is_empty())
                && matches!(&s.content, SurfaceContent::Video(v) if v.still)
        })
    }

    /// Freeze playback visibly on screen (used for Manual Pause and Battery / Power Saver pause
    /// where the desktop remains visible to the user). Halts GPU rendering and WebGL animation
    /// (`0% GPU`) while keeping every desktop HWND and last rendered frame cleanly visible so
    /// the static native Windows wallpaper NEVER flashes through.
    pub fn pause_visible_freeze(&mut self) {
        self.freeze_pending = self.still_job.is_some()
            || self.surfaces.iter().any(|s| {
                !s.has_swapchain_frame
                    && s.restore_failures == 0
                    && matches!(&s.content, SurfaceContent::Video(v) if v.still)
            });
        self.sampler.stop();
        let mut released = false;
        for surf in &mut self.surfaces {
            released |= surf.release_clock();
            match &mut surf.content {
                SurfaceContent::Video(v) => released |= v.release_frame(),
                SurfaceContent::Web3D(wv) => wv.set_paused(true, false),
                _ => {}
            }
        }
        released |= !self.shared_video_textures.is_empty();
        self.shared_video_textures.clear();
        // No further submissions will retire pending resources while frozen.
        if released {
            let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        }
    }

    // A newly attached window has no previous swapchain frame to freeze.
    // Finish only its pending stills, without animating the other displays.
    pub fn finish_frozen_stills(&mut self, config: &AppConfig, hidden: &HashSet<String>) {
        if !self.freeze_pending { return; }
        let mut skip = hidden.clone();
        for s in &self.surfaces {
            if s.has_swapchain_frame || s.restore_failures > 0 || !matches!(&s.content, SurfaceContent::Video(v) if v.still) {
                skip.insert(s.monitor_name.clone());
            }
        }
        let _ = self.render_frame(config, &skip);
        if self.still_job.is_none() && !self.has_unpresented_stills(hidden) {
            self.pause_visible_freeze();
            // Any remaining unpresented stills are either hidden (occluded) or failed;
            // do not spin further while paused.
            self.freeze_pending = false;
        }
    }

    /// Resume smoothly from a visible frozen pause without rebuilding VRAM pipelines or flashing.
    pub fn resume_from_visible_freeze(&mut self) {
        self.freeze_pending = false;
        for surf in &mut self.surfaces {
            if let SurfaceContent::Web3D(wv) = &mut surf.content {
                wv.set_paused(false, false);
            }
        }
        self.last_frame_time = Instant::now();
    }

    /// Ensure every attached wallpaper HWND is alive, visible, strictly behind desktop icons,
    /// and matches the current Windows display topology (monitors / resolutions).
    /// Returns `false` if Explorer restarted or displays changed (triggering full re-attachment).
    pub fn ensure_surfaces_visible(&self, host: &DesktopHost) -> bool {
        let current_sig = monitor_topology_signature(&enumerate_monitors());
        if current_sig != self.monitor_sig {
            log::info!("Display topology changed (hot-plug or resolution change); rebuilding surfaces...");
            return false;
        }
        self.surfaces.iter().all(|s| match &s.content {
            SurfaceContent::Web3D(wv) => wv.ensure_visible_behind_icons(host),
            _ => s.window.ensure_visible_behind_icons(host),
        })
    }

    /// Return `(monitor_name, wallpaper_id)` for every Web3D surface whose WebView2 process crashed.
    pub fn failed_web3d_surfaces(&self) -> Vec<(String, String)> {
        self.surfaces
            .iter()
            .filter_map(|s| match &s.content {
                SurfaceContent::Web3D(wv) if wv.has_process_failed() => {
                    Some((s.monitor_name.clone(), s.wallpaper_id.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// Return the active video path for a surface, if it is currently playing a video wallpaper.
    pub fn surface_video_path(&self, surface_idx: usize) -> Option<&str> {
        self.surfaces.get(surface_idx).and_then(|s| match &s.content {
            SurfaceContent::Video(v) if !v.still => Some(v.video_path.as_str()),
            _ => None,
        })
    }

    /// Switch the wallpaper on a specific monitor (or all monitors when `monitor == None`).
    pub fn hud_text(&self) -> Option<String> {
        self.surfaces.iter().find(|s| s.presented && !s.presented_hud.is_empty())
            .map(|s| s.presented_hud.clone())
    }

    pub fn transitioning(&self) -> bool {
        self.surfaces.iter().any(|s| s.fade.running())
    }

    // Replay the exact last draw with existing GPU buffers before replacing the content.
    // No history copies during steady playback, and no double exposure of desktop widgets.
    fn snapshot(&mut self, idx: usize, duration: u64, blur_dissolve: bool) {
        let s = &mut self.surfaces[idx];
        if duration == 0 {
            s.fade.clear();
            return;
        }
        // Another switch before the decoder delivered a first frame keeps the original snapshot.
        if !s.presented { return; }
        let pipe = self.fade_pipeline.get_or_insert_with(|| super::fade::pipeline(&self.device, s.config.format));
        let old = super::fade::Snapshot::new(&self.device, pipe, s.config.format,
            s.config.width, s.config.height, duration, blur_dissolve);
        let view = old.view();
        let mut enc = self.device.create_command_encoder(&Default::default());
        match &s.content {
            SurfaceContent::Scene3D(scene) => {
                let Some(p) = &self.scene3d_pipelines else { return };
                scene.draw_existing(p, &mut enc, &view);
            }
            SurfaceContent::Parallax3D(scene) => {
                let Some(p) = &self.parallax_pipelines else { return };
                scene.draw_existing(p, &mut enc, &view);
            }
            content => {
                let (pipeline, bind) = match content {
                    SurfaceContent::Shader(sh) => (sh.pipeline.as_ref(), Some(&sh.bind_group)),
                    SurfaceContent::Video(v) if v.has_frame => (Some(&self.video_pipeline), v.bind_group.as_ref()),
                    _ => return,
                };
                let (Some(pipeline), Some(bind)) = (pipeline, bind) else { return };
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Capture outgoing wallpaper"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view, resolve_target: None, depth_slice: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                    })], ..Default::default()
                });
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, bind, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        if let Some(fading) = s.fade.current() {
            fading.draw(pipe, &mut enc, &view);
        }
        self.queue.submit(Some(enc.finish()));
        s.fade.replace(old);
    }

    pub fn apply_wallpaper(
        &mut self,
        monitor: Option<&str>,
        wallpaper_id: &str,
        config: &AppConfig,
    ) -> Result<()> {
        let resolved = resolve_wallpaper(wallpaper_id, config)?;
        let indices: Vec<usize> = self
            .surfaces
            .iter()
            .enumerate()
            .filter(|(_, s)| monitor.is_none_or(|m| s.monitor_name == m))
            .map(|(i, _)| i)
            .collect();

        if indices.is_empty() {
            bail!("Target monitor not found");
        }

        // If engine VRAM was previously released during pause and we are updating only a subset
        // of monitors, resume all released surfaces first so untouched monitors never stay blank.
        if self.vram_released {
            let _ = self.resume_from_pause();
        }

        for idx in indices {
            let win = Arc::clone(&self.surfaces[idx].window);
            let mon_name = self.surfaces[idx].monitor_name.clone();
            let was_web = matches!(self.surfaces[idx].content, SurfaceContent::Web3D(_));

            // If replacing an active WebView2 host with another WebView2 host, tear down the old
            // WebView2 controller first and pump COM STA messages so two child WebViews never fight.
            let mut replaced_web_with_fallback = false;
            if was_web
                && matches!(resolved.source, WallpaperSource::Web3D { .. })
                && let Ok(fallback) = resolve_wallpaper(crate::config::DEFAULT_WALLPAPER_ID, config)
                && let Ok(placeholder) = self.build_surface_content(&fallback, &win, &mon_name)
            {
                self.surfaces[idx].content = placeholder;
                self.surfaces[idx].wallpaper_id = fallback.id;
                replaced_web_with_fallback = true;
                crate::platform::win32_desktop::pump_win32_messages();
            }

            let content = match self.build_surface_content(&resolved, &win, &mon_name) {
                Ok(c) => c,
                Err(err) => {
                    if replaced_web_with_fallback {
                        win.set_visible(true);
                        let _ = win.ensure_visible_behind_icons(&self.host);
                    }
                    return Err(err);
                }
            };
            let is_web = matches!(content, SurfaceContent::Web3D(_));
            // Drop any previous WebView2 host BEFORE showing the wgpu window (zero flicker / zombie WebView2).
            if is_web {
                self.surfaces[idx].release_clock();
            }
            if !was_web && !is_web && self.surfaces[idx].wallpaper_id != resolved.id {
                let blur_dissolve =
                    config.transition_style == crate::automation::TransitionStyle::BlurDissolve;
                self.snapshot(idx, config.transition.millis(), blur_dissolve);
            }
            self.surfaces[idx].presented = false;
            self.surfaces[idx].has_swapchain_frame = false;
            self.surfaces[idx].content = content;
            self.surfaces[idx].restore_failures = 0;
            self.surfaces[idx].last_scene_failure = None;
            self.surfaces[idx].wallpaper_id = resolved.id.clone();
            if was_web && !is_web {
                crate::platform::win32_desktop::pump_win32_messages();
            }
            if is_web {
                win.set_visible(false);
            } else {
                win.set_visible(true);
                let _ = win.ensure_visible_behind_icons(&self.host);
            }
        }
        self.prune_unused_shared_video_textures();
        self.vram_released = false;
        self.oled_black_presented = false;
        Ok(())
    }

    fn cancel_unused_still(&mut self, hidden: &HashSet<String>) {
        if let Some(job) = &self.still_job && !self.surfaces.iter().any(|s| {
            !hidden.contains(&s.monitor_name) && (s.monitor_name != "SpanAll" || hidden.is_empty())
                && matches!(&s.content, SurfaceContent::Video(v) if v.still && !v.has_frame && v.video_path == job.path)
        }) {
            self.still_job = None;
        }
    }

    fn prune_unused_shared_video_textures(&mut self) {
        self.cancel_unused_still(&HashSet::new());
        let active_paths: HashSet<String> = self
            .surfaces
            .iter()
            .filter_map(|s| match &s.content {
                SurfaceContent::Video(v) => Some(crate::config::normalize_path_key(&v.video_path)),
                _ => None,
            })
            .collect();
        self.shared_video_textures
            .retain(|k, _| active_paths.contains(k));
    }

    /// Release GPU textures on specifically occluded monitors during multi-monitor gaming pause
    /// (e.g., game on Display 1 while Display 2 remains visibly frozen on its last frame).
    pub fn release_occluded_monitor_vram(&mut self, paused_monitors: &HashSet<String>) {
        self.cancel_unused_still(paused_monitors);
        if paused_monitors.is_empty() || self.vram_released {
            return;
        }
        let mut released_any = false;
        for surf in &mut self.surfaces {
            let is_occluded = if surf.monitor_name == "SpanAll" {
                !paused_monitors.is_empty()
            } else {
                paused_monitors.contains(&surf.monitor_name)
            };
            if !is_occluded {
                continue;
            }
            released_any |= surf.release_clock();
            match &mut surf.content {
                SurfaceContent::Video(vs) => {
                    released_any |= vs.release_frame();
                }
                SurfaceContent::Scene3D(s3d) => {
                    s3d.release_vram();
                    released_any = true;
                }
                SurfaceContent::Parallax3D(par) => {
                    par.release_vram();
                    released_any = true;
                }
                SurfaceContent::Web3D(wv) => {
                    wv.set_paused(true, true);
                    released_any = true;
                }
                _ => {}
            }
        }
        if released_any {
            // Drop any shared textures no longer referenced by a visible (non-occluded) surface.
            let live_paths: HashSet<String> = self
                .surfaces
                .iter()
                .filter_map(|s| match &s.content {
                    SurfaceContent::Video(v) if v.primary_texture.is_some() => {
                        Some(crate::config::normalize_path_key(&v.video_path))
                    }
                    _ => None,
                })
                .collect();
            self.shared_video_textures
                .retain(|k, _| live_paths.contains(k));
            let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        }
    }

    /// Upload a freshly decoded 256-byte row-aligned frame ONCE into shared GPU textures and bind
    /// it across all non-paused surfaces displaying that video path (halving DX12 upload-heap RAM
    /// and PCIe bandwidth on dual-monitor setups).
    pub fn upload_shared_video_frame(
        &mut self,
        path_key: &str,
        surface_indices: &[usize],
        frame: &VideoFrameBuffer,
        config: &AppConfig,
        paused_monitors: &HashSet<String>,
    ) {
        let max_dim = self.device.limits().max_texture_dimension_2d.max(256);
        if self.vram_released
            || frame.width == 0
            || frame.height == 0
            || frame.width > max_dim
            || frame.height > max_dim
        {
            return;
        }

        let visible_video = |surface: &RenderSurface| {
            let hidden = if surface.monitor_name == "SpanAll" {
                !paused_monitors.is_empty()
            } else {
                paused_monitors.contains(&surface.monitor_name)
            };
            !hidden && matches!(surface.content, SurfaceContent::Video(_))
        };
        if !surface_indices.iter().any(|&idx| self.surfaces.get(idx).is_some_and(visible_video)) {
            return;
        }

        // After a missed present, coalesce decoded frames until the last upload
        // retires. A stalled GPU must not turn the upload queue into a video FIFO.
        if self.draining_missed_frame {
            if !matches!(self.device.poll(wgpu::PollType::Poll), Ok(status) if status.is_queue_empty()) {
                return;
            }
            self.draining_missed_frame = false;
        }
        self.video_writes_pending = true;
        let need_alloc = self.shared_video_textures.get(path_key).is_none_or(|e| {
            e.width != frame.width || e.height != frame.height || e.format != frame.format
        });
        if need_alloc {
            let (p_tex, uv_tex) = create_video_textures(&self.device, frame);
            self.video_tex_gen_counter = self.video_tex_gen_counter.wrapping_add(1).max(1);
            self.shared_video_textures.insert(
                path_key.to_string(),
                SharedVideoTexEntry {
                    width: frame.width,
                    height: frame.height,
                    format: frame.format,
                    primary_texture: Arc::new(p_tex),
                    uv_texture: Arc::new(uv_tex),
                    generation: self.video_tex_gen_counter,
                },
            );
        }

        // Real GPU seamless loop crossfade: capture the outgoing tail frame BEFORE uploading
        // the incoming loop-start frame into the shared texture (zero jump cut, zero re-encoding).
        for &surf_idx in surface_indices {
            let needs_loop_snap = self.surfaces.get(surf_idx).and_then(|surf| {
                if !visible_video(surf) {
                    return None;
                }
                let SurfaceContent::Video(vs) = &surf.content else {
                    return None;
                };
                if !vs.has_frame || frame.loop_wrap_gen <= vs.last_loop_wrap_gen {
                    return None;
                }
                let tuning = config.effective_tuning_for(&surf.wallpaper_id);
                let ms = crate::engine::video::clamp_loop_crossfade_ms(
                    tuning.effective_loop_crossfade_ms(),
                    frame.loop_span_ms,
                );
                (ms > 0).then_some(ms)
            });
            if let Some(ms) = needs_loop_snap {
                self.snapshot(surf_idx, ms, false);
            }
        }

        let Some(entry) = self.shared_video_textures.get(path_key) else {
            return;
        };
        let primary_tex = Arc::clone(&entry.primary_texture);
        let uv_tex = Arc::clone(&entry.uv_texture);
        let tex_gen = entry.generation;

        // Single GPU upload per decoded frame regardless of how many monitors display it!
        if let Some(slot) = &frame.upload {
            slot.submit(&self.device, &self.queue, &primary_tex, &uv_tex, frame);
        } else {
            write_video_frame_to_textures(&self.queue, &primary_tex, &uv_tex, frame);
        }

        let loop_fade = if frame.loop_fade.is_finite() {
            frame.loop_fade.clamp(0.05, 1.0)
        } else {
            1.0
        };

        for &surf_idx in surface_indices {
            let Some(surf) = self.surfaces.get_mut(surf_idx) else {
                continue;
            };
            if !visible_video(surf) {
                continue;
            }
            let SurfaceContent::Video(vs) = &mut surf.content else {
                continue;
            };
            if vs.bind_group.is_none() || vs.tex_generation != tex_gen {
                vs.bind_shared(&self.device, &self.video_bgl, &self.video_sampler, entry);
            }
            vs.last_loop_fade = loop_fade;
            vs.last_loop_wrap_gen = frame.loop_wrap_gen;
            vs.color = frame.color.0;
            vs.has_frame = true;
            vs.dirty = true;
            surf.new_video_frame = true;
        }
    }

    /// Release heavy video textures and compiled shader pipelines when entering paused state,
    /// draining the GPU queue so VRAM is genuinely freed while fullscreen apps/games run.
    pub fn release_vram_for_pause(&mut self) {
        self.freeze_pending = false;
        self.still_job = None;
        self.oled_black_presented = false;
        self.sampler.stop();
        if self.vram_released {
            return;
        }
        for surf in &mut self.surfaces {
            surf.release_clock();
            surf.has_swapchain_frame = false;
            match &mut surf.content {
                SurfaceContent::Shader(ss) => {
                    ss.pipeline = None;
                }
                SurfaceContent::Video(vs) => {
                    vs.release_frame();
                }
                SurfaceContent::Scene3D(s3d) => {
                    s3d.release_vram();
                }
                SurfaceContent::Parallax3D(par) => {
                    par.release_vram();
                }
                SurfaceContent::Web3D(wv) => {
                    wv.set_paused(true, true);
                }
            }
        }
        self.shared_video_textures.clear();
        if std::mem::take(&mut self.video_writes_pending) {
            self.queue.submit([]);
        }
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
        crate::platform::win32_desktop::trim_working_set();
        self.vram_released = true;
        log::info!("VRAM resources released for low-overhead pause state");
    }

    /// Recreate shader/3D pipelines (and wake WebView2 / video decoders) upon resume.
    pub fn resume_from_pause(&mut self) -> Result<()> {
        if !self.vram_released {
            self.resume_from_visible_freeze();
            return Ok(());
        }
        let t0 = Instant::now();
        let mut first_err: Option<anyhow::Error> = None;
        for idx in 0..self.surfaces.len() {
            let w = self.surfaces[idx].config.width;
            let h = self.surfaces[idx].config.height;
            let compiled_clone = match &self.surfaces[idx].content {
                SurfaceContent::Shader(ss) if ss.pipeline.is_none() => Some(ss.compiled.clone()),
                _ => None,
            };
            if let Some(compiled) = compiled_clone {
                match self.compile_shader_pipeline(&compiled) {
                    Ok(pipe) => {
                        if let SurfaceContent::Shader(ss) = &mut self.surfaces[idx].content {
                            ss.pipeline = Some(pipe);
                        }
                    }
                    Err(err) => {
                        log::warn!("Failed to rebuild shader pipeline on resume: {err}");
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                continue;
            }
            let needs_scene3d = matches!(self.surfaces[idx].content, SurfaceContent::Scene3D(_));
            let needs_parallax =
                matches!(self.surfaces[idx].content, SurfaceContent::Parallax3D(_));
            if needs_scene3d && self.scene3d_pipelines.is_none() {
                self.scene3d_pipelines =
                    Some(Scene3DPipelines::new(&self.device, &self.queue, self.surface_format));
            }
            if needs_parallax && self.parallax_pipelines.is_none() {
                self.parallax_pipelines =
                    Some(ParallaxPipelines::new(&self.device, self.surface_format));
            }
            match &mut self.surfaces[idx].content {
                SurfaceContent::Scene3D(s3d) => {
                    if let Some(ref pipes) = self.scene3d_pipelines
                        && let Err(err) =
                            s3d.reload_if_released(&self.device, &self.queue, pipes, w, h)
                    {
                        log::warn!("Failed to reload 3D scene on resume: {err}");
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                SurfaceContent::Parallax3D(par) => {
                    if let Some(ref pipes) = self.parallax_pipelines
                        && let Err(err) = par.reload_if_released(&self.device, &self.queue, pipes)
                    {
                        log::warn!("Failed to reload 2.5D parallax scene on resume: {err}");
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
                SurfaceContent::Web3D(wv) => {
                    wv.set_paused(false, false);
                }
                _ => {}
            }
        }
        self.vram_released = false;
        self.last_frame_time = Instant::now();
        log::info!(
            "Resumed GPU pipelines from VRAM pause in {:.1} ms",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    /// Render one frame across all active (non-covered) attached desktop surfaces.
    pub fn render_frame(
        &mut self,
        config: &AppConfig,
        paused_monitors: &std::collections::HashSet<String>,
    ) -> Result<()> {
        if self.vram_released {
            return Ok(());
        }
        if self.device_lost.load(Ordering::Acquire) {
            bail!("GPU device lost; renderer rebuild required");
        }

        let now = Instant::now();
        let dt = now
            .duration_since(self.last_frame_time)
            .as_secs_f32()
            .clamp(0.0001, 0.25);
        self.last_frame_time = now;

        // Advance OLED Idle Auto-Dim / Pure Black FIRST so we can short-circuit all GPU draws,
        // PDH sampling, and Web3D animation once Pure Black settles after presenting 1 `#000000` frame.
        let prev_oled_pure_black = self.oled_pure_black_active;
        let (oled_fade, oled_animating) =
            self.oled_idle.step(self.system_idle_secs, config.oled_idle, dt);
        let oled_dim = oled_dim_amount(oled_fade, config.oled_idle.action);
        let oled_mul = (1.0 - oled_dim).clamp(0.0, 1.0);
        let oled_pure_black_active = oled_dim >= 0.999;
        self.oled_pure_black_active = oled_pure_black_active;
        if !oled_pure_black_active {
            self.oled_black_presented = false;
        }
        let oled_black_transition = oled_pure_black_active != prev_oled_pure_black;

        if oled_pure_black_active {
            self.sampler.stop();
            if self.oled_black_presented {
                for surf in &mut self.surfaces {
                    if let SurfaceContent::Web3D(wv) = &mut surf.content {
                        let is_mon_paused = if surf.monitor_name == "SpanAll" {
                            !paused_monitors.is_empty()
                        } else {
                            paused_monitors.contains(&surf.monitor_name)
                        };
                        wv.update_live_state(None, 1.0, 0.0, true, is_mon_paused);
                    }
                    surf.fps = Default::default();
                }
                if std::mem::take(&mut self.video_writes_pending) {
                    self.queue.submit([]);
                    self.draining_missed_frame = true;
                }
                return Ok(());
            }
        }

        self.shader_time += dt as f64;
        self.frame_counter = self.frame_counter.wrapping_add(1);

        let global_cursor = if config.mouse_reactive && !oled_pure_black_active {
            cursor_position()
        } else {
            None
        };

        // Discard an abandoned drag if the panel disconnects before committing.
        if self.framing_preview.as_ref().is_some_and(|(_, _, sent)| sent.elapsed().as_secs() >= 30) {
            self.framing_preview = None;
        }
        let mut requested = super::stats::Stats {
            cpu: false, gpu: false, ram: false, battery: false, ..Default::default()
        };
        // Decide whether a held image needs a widget repaint without staging any pixels.
        let second = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        let shift = if config.oled_pixel_shift {
            super::clock::pixel_shift(second)
        } else { [0; 2] };
        for surface in &mut self.surfaces {
            if surface.widget_shift != shift {
                surface.widget_shift = shift;
                if let SurfaceContent::Video(v) = &mut surface.content {
                    v.dirty = true;
                }
            }
            if (oled_black_transition || (oled_pure_black_active && !self.oled_black_presented))
                && let SurfaceContent::Video(v) = &mut surface.content
            {
                v.dirty = true;
            }
            let hidden = oled_pure_black_active || self.widgets_hidden || paused_monitors.contains(&surface.monitor_name)
                || (surface.monitor_name == "SpanAll" && !paused_monitors.is_empty())
                || matches!(surface.content, SurfaceContent::Web3D(_));
            for widget in &mut surface.widgets {
                let m = &self.monitors[widget.monitor];
                let (mut clock, mut stats) = config.widgets_for(m.widget_id(), m.is_primary);
                // Targeting is already resolved. The canvas is a single physical viewport.
                clock.all_displays = true;
                if hidden || widget.occluded {
                    clock.enabled = false;
                    stats.enabled = false;
                }
                if let Some(night) = self.night.filter(|_| config.schedule.applies(&surface.monitor_name)) {
                    let period = config.schedule.period(night);
                    if period.override_color { clock.color = period.color; }
                }
                if surface.last_scene_failure.is_none()
                    && !matches!(&surface.content, SurfaceContent::Video(v) if !v.has_frame)
                {
                    requested.include_metrics(stats);
                }
                if widget.settings != (clock, stats)
                    && let SurfaceContent::Video(video) = &mut surface.content
                {
                    // Remains dirty across unsuccessful acquisitions, including tile removal.
                    video.dirty = true;
                }
                widget.settings = (clock, stats);
            }
        }
        let reading = if oled_pure_black_active {
            super::stats::Reading::default()
        } else {
            self.sampler.update(requested, requested.enabled, now)
        };
        let mut drew_shader = false;
        let mut drew_video = false;
        self.cancel_unused_still(paused_monitors);

        let mut all_visible_black_presented = oled_pure_black_active;
        for surf in &mut self.surfaces {
            let is_mon_paused = if surf.monitor_name == "SpanAll" {
                !paused_monitors.is_empty()
            } else {
                paused_monitors.contains(&surf.monitor_name)
            };
            let is_mon_occupied = if surf.monitor_name == "SpanAll" {
                !self.occupied_monitors.is_empty()
            } else {
                self.occupied_monitors.contains(&surf.monitor_name)
            };
            let (focus_factor, focus_animating) = surf.focus_blur.step(
                is_mon_occupied && !is_mon_paused,
                config.focus_blur.enabled,
                dt,
            );
            let mut tuning = config.effective_tuning_for(&surf.wallpaper_id);
            if self.night == Some(true) && config.schedule.applies(&surf.monitor_name) {
                tuning.brightness *= 1.0 - config.schedule.dim_percent as f32 / 100.0;
            }
            let focus_blur_extra = focus_factor * (config.focus_blur.blur_strength as f32);
            let focus_dim_mul = 1.0 - focus_factor * (config.focus_blur.dim_percent as f32 / 100.0);
            let finished = if is_mon_paused {
                surf.fade.clear()
            } else {
                surf.fade.expire(now)
            };
            if (finished || focus_animating || oled_animating)
                && let SurfaceContent::Video(v) = &mut surf.content
            {
                v.dirty = true;
            }
            if let Some((id, framing, _)) = &self.framing_preview
                && id == &surf.wallpaper_id
            {
                tuning.framing = *framing;
            }
            let (base_brightness, contrast, saturation, base_blur) =
                crate::engine::uniforms::clamp_visual_params(
                    tuning.brightness,
                    tuning.contrast,
                    tuning.saturation,
                    tuning.blur,
                );
            let brightness = (base_brightness * focus_dim_mul).clamp(0.0, 1.0);
            let blur_radius = (base_blur + focus_blur_extra).clamp(0.0, 10.0);
            let visual_params = [contrast, saturation, blur_radius, 1.0];
            let speed = tuning.playback_speed;
            if !is_mon_paused && !oled_pure_black_active {
                surf.shader_time += (dt as f64) * (speed as f64);
            }
            let elapsed = surf.shader_time as f32;

            if let SurfaceContent::Web3D(wv) = &mut surf.content {
                wv.update_live_state(
                    global_cursor,
                    brightness,
                    oled_mul,
                    is_mon_paused || oled_pure_black_active,
                    is_mon_paused,
                );
                continue;
            }

            if is_mon_paused {
                surf.fps = Default::default();
                continue;
            }
            if surf.last_scene_failure.is_some_and(|last| last.elapsed().as_secs() < 5) {
                continue;
            }
            // One upload per source, shared across monitors. On resume a visible
            // sibling may still own the texture. Rebind without reading the file.
            if let SurfaceContent::Video(vs) = &mut surf.content
                && vs.still && !vs.has_frame
            {
                let key = crate::config::normalize_path_key(&vs.video_path);
                let entry = match self.shared_video_textures.entry(key) {
                    std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut(),
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        match StillJob::poll(&mut self.still_job, &vs.video_path, self.device.limits().max_texture_dimension_2d) {
                            None => continue,
                            Some(Ok(frame)) => {
                                self.video_tex_gen_counter = self.video_tex_gen_counter.wrapping_add(1).max(1);
                                slot.insert(upload_still(&self.device, &self.queue, frame, self.video_tex_gen_counter))
                            }
                            Some(Err(err)) => {
                                surf.record_restore_error();
                                log::warn!("Cannot restore image on {}: {err}", surf.monitor_name);
                                continue;
                            }
                        }
                    }
                };
                vs.bind_shared(&self.device, &self.video_bgl, &self.video_sampler, entry);
                vs.has_frame = true;
                vs.dirty = true;
            }
            if let Err(err) = surf.content.restore_visible_scene(
                &self.device,
                &self.queue,
                self.scene3d_pipelines.as_ref(),
                self.parallax_pipelines.as_ref(),
                (surf.config.width, surf.config.height),
            ) {
                surf.record_restore_error();
                log::warn!("Could not restore scene on {}: {err}", surf.monitor_name);
                continue;
            }
            surf.restore_failures = 0;
            surf.last_scene_failure = None;
            // Skip redundant video GPU blits/presents when neither a new decoded frame nor a
            // visual tuning/size change occurred since the last presented frame (cuts 30 FPS video
            // GPU usage by ~50% at 60 FPS cap).
            let still_fx_active = matches!(&surf.content, SurfaceContent::Video(vs) if vs.still)
                && tuning.still_motion_fx != crate::config::StillMotionFx::Off
                && !oled_pure_black_active;
            let cur_tuning_bits = [
                brightness.to_bits(),
                contrast.to_bits(),
                saturation.to_bits(),
                blur_radius.to_bits(),
                tuning.fit_mode.as_u32(),
                tuning.framing.x.to_bits(),
                tuning.framing.y.to_bits(),
                tuning.framing.zoom.to_bits(),
                surf.config.width,
                surf.config.height,
                u32::from(tuning.debanding) | (u32::from(tuning.anime_clean_sharp) << 1),
                tuning.sharpening.to_bits(),
                tuning.still_motion_fx.shader_code().to_bits(),
                oled_dim.to_bits(),
            ];
            let mut tick = None;
            if !oled_pure_black_active {
                for widget in &surf.widgets {
                    let (clock, stats) = widget.settings;
                    if stats.visible() || (clock.enabled && clock.seconds) {
                        tick = Some((second, reading));
                        break;
                    }
                    if clock.enabled {
                        tick = Some((second / 60, super::stats::Reading::default()));
                    }
                }
            }
            let content_ready = match &surf.content {
                SurfaceContent::Video(vs) => {
                    vs.has_frame
                        && vs.bind_group.is_some()
                        && (vs.dirty
                            || still_fx_active
                            || surf.widget_tick != tick
                            || surf.fade.current().is_some()
                            || vs.last_tuning_bits != cur_tuning_bits)
                }
                SurfaceContent::Shader(ss) => ss.pipeline.is_some(),
                SurfaceContent::Scene3D(s3d) => s3d.has_meshes(),
                SurfaceContent::Parallax3D(par) => par.has_layers(),
                SurfaceContent::Web3D(_) => false,
            };
            if !content_ready {
                continue;
            }
            let max_tex_dim = self.device.limits().max_texture_dimension_2d.max(256);
            let frame = match surf.acquire() {
                wgpu::CurrentSurfaceTexture::Success(tex)
                | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => {
                    surf.failures.acquired();
                    tex
                }
                wgpu::CurrentSurfaceTexture::Lost
                | wgpu::CurrentSurfaceTexture::Outdated
                | wgpu::CurrentSurfaceTexture::Validation => {
                    let (cw, ch) = surf.window.current_client_size();
                    surf.config.width = cw.clamp(1, max_tex_dim);
                    surf.config.height = ch.clamp(1, max_tex_dim);
                    surf.fade.clear();
                    surf.surface.configure(&self.device, &surf.config);
                    // Immediately re-acquire and draw on the same frame so DXGI reconfiguration
                    // never drops a visible frame or exposes background pixels.
                    match surf.surface.get_current_texture() {
                        wgpu::CurrentSurfaceTexture::Success(tex)
                        | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => {
                            surf.failures.acquired();
                            tex
                        }
                        wgpu::CurrentSurfaceTexture::Lost
                        | wgpu::CurrentSurfaceTexture::Outdated
                        | wgpu::CurrentSurfaceTexture::Validation => {
                            all_visible_black_presented = false;
                            if surf.failures.needs_rebuild() {
                                log::warn!(
                                    "Surface '{}' failed three consecutive reconfigurations, rebuilding GPU device",
                                    surf.monitor_name
                                );
                                self.device_lost.store(true, Ordering::Release);
                                bail!("GPU surface lost persistently on '{}'", surf.monitor_name);
                            }
                            continue;
                        }
                        _ => {
                            all_visible_black_presented = false;
                            continue;
                        }
                    }
                }
                wgpu::CurrentSurfaceTexture::Timeout => {
                    all_visible_black_presented = false;
                    log::debug!(
                        "DXGI surface timeout on '{}' — keeping last presented frame visible",
                        surf.monitor_name
                    );
                    continue;
                }
                wgpu::CurrentSurfaceTexture::Occluded => {
                    continue;
                }
            };

            // Queue writes retain staging memory until submit. Acquire first, even on resize.
            surf.widget_tick = tick;
            surf.update_clock(&self.device, &self.queue, &self.monitors, reading, now);
            let view = frame
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());

            let mut encoder = self
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("OurWallpaper Frame Encoder"),
                });

            match &mut surf.content {
                SurfaceContent::Shader(ss) => {
                    let w = surf.config.width.max(1) as f32;
                    let h = surf.config.height.max(1) as f32;
                    let (mx, my, nx, ny) = if let Some((cx, cy)) = global_cursor {
                        let lx = (cx - surf.window.screen_x) as f32;
                        let ly_top = (cy - surf.window.screen_y) as f32;
                        let ly_bot = h - ly_top;
                        (
                            lx.clamp(0.0, w),
                            ly_bot.clamp(0.0, h),
                            (lx / w).clamp(0.0, 1.0),
                            (ly_bot / h).clamp(0.0, 1.0),
                        )
                    } else {
                        (w * 0.5, h * 0.5, 0.5, 0.5)
                    };

                    let uniforms = ShaderUniforms {
                        i_resolution: [w, h, w / h, brightness],
                        i_time_params: [elapsed, dt * speed, self.frame_counter as f32, oled_dim],
                        i_mouse: [mx, my, nx, ny],
                        i_audio_levels: visual_params,
                        i_audio: [[0.0; 4]; 16],
                    };
                    self.queue
                        .write_buffer(&ss.uniform_buffer, 0, bytemuck::bytes_of(&uniforms));

                    if let Some(ref pipeline) = ss.pipeline {
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("OurWallpaper Shader Pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &view,
                                resolve_target: None,
                                depth_slice: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color {
                                        r: 0.015,
                                        g: 0.018,
                                        b: 0.030,
                                        a: 1.0,
                                    }),
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            occlusion_query_set: None,
                            timestamp_writes: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(pipeline);
                        pass.set_bind_group(0, &ss.bind_group, &[]);
                        pass.draw(0..3, 0..1);
                        drew_shader = true;
                    }
                }
                SurfaceContent::Video(vs) => {
                    let w = surf.config.width.max(1) as f32;
                    let h = surf.config.height.max(1) as f32;
                    let (tx, ty) = if let Some((cx, cy)) = global_cursor {
                        let lx = (cx - surf.window.screen_x) as f32;
                        let ly = (cy - surf.window.screen_y) as f32;
                        ((lx / w).clamp(0.0, 1.0), (ly / h).clamp(0.0, 1.0))
                    } else {
                        (0.5, 0.5)
                    };
                    if still_fx_active {
                        let alpha = (dt * 6.0).clamp(0.02, 0.35);
                        vs.smooth_cursor[0] += (tx - vs.smooth_cursor[0]) * alpha;
                        vs.smooth_cursor[1] += (ty - vs.smooth_cursor[1]) * alpha;
                    }
                    let fx_mode = if vs.still {
                        tuning.still_motion_fx.shader_code()
                    } else {
                        0.0
                    };
                    let vu = VideoUniforms {
                        color: vs.color,
                        screen_size: [w, h],
                        video_size: [
                            vs.video_width.max(1) as f32,
                            vs.video_height.max(1) as f32,
                        ],
                        scaling_mode: tuning.fit_mode.as_u32(),
                        framing: tuning.framing.uniform(),
                        pixel_format: vs.pixel_format.uniform_code(),
                        brightness,
                        contrast,
                        saturation,
                        blur_radius,
                        loop_fade: vs.last_loop_fade,
                        _pad: 0.0,
                        mastering: [
                            if tuning.debanding { 1.0 } else { 0.0 },
                            tuning.sharpening,
                            if tuning.anime_clean_sharp { 1.0 } else { 0.0 },
                            oled_dim,
                        ],
                        fx_params: [fx_mode, elapsed, vs.smooth_cursor[0], vs.smooth_cursor[1]],
                    };
                    self.queue
                        .write_buffer(&vs.uniform_buffer, 0, bytemuck::bytes_of(&vu));

                    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: Some("OurWallpaper Video Pass"),
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &view,
                            resolve_target: None,
                            depth_slice: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color {
                                    r: 0.015,
                                    g: 0.018,
                                    b: 0.025,
                                    a: 1.0,
                                }),
                                store: wgpu::StoreOp::Store,
                            },
                        })],
                        depth_stencil_attachment: None,
                        occlusion_query_set: None,
                        timestamp_writes: None,
                        multiview_mask: None,
                    });

                    if vs.has_frame
                        && let Some(ref bg) = vs.bind_group
                    {
                        pass.set_pipeline(&self.video_pipeline);
                        pass.set_bind_group(0, bg, &[]);
                        pass.draw(0..3, 0..1);
                        drew_video = true;
                        vs.dirty = false;
                        vs.last_tuning_bits = cur_tuning_bits;
                    }
                }
                SurfaceContent::Scene3D(s3d) => {
                    let w = surf.config.width.max(1);
                    let h = surf.config.height.max(1);
                    let (nx, ny) = if let Some((cx, cy)) = global_cursor {
                        let lx = (cx - surf.window.screen_x) as f32;
                        let ly = (cy - surf.window.screen_y) as f32;
                        ((lx / w as f32).clamp(0.0, 1.0), (ly / h as f32).clamp(0.0, 1.0))
                    } else {
                        (0.5, 0.5)
                    };
                    if let Some(ref pipes) = self.scene3d_pipelines {
                        s3d.render(
                            &self.device,
                            &self.queue,
                            pipes,
                            &mut encoder,
                            &view,
                            w,
                            h,
                            elapsed,
                            if oled_pure_black_active { 0.0 } else { dt },
                            nx,
                            ny,
                            brightness,
                            oled_mul,
                            visual_params,
                        );
                        drew_shader = true;
                    }
                }
                SurfaceContent::Parallax3D(par) => {
                    let w = surf.config.width.max(1);
                    let h = surf.config.height.max(1);
                    let (nx, ny) = if let Some((cx, cy)) = global_cursor {
                        let lx = (cx - surf.window.screen_x) as f32;
                        let ly = (cy - surf.window.screen_y) as f32;
                        ((lx / w as f32).clamp(0.0, 1.0), (ly / h as f32).clamp(0.0, 1.0))
                    } else {
                        (0.5, 0.5)
                    };
                    if let Some(ref pipes) = self.parallax_pipelines {
                        par.render(
                            &self.queue,
                            pipes,
                            &mut encoder,
                            &view,
                            w,
                            h,
                            elapsed,
                            if oled_pure_black_active { 0.0 } else { dt },
                            nx,
                            ny,
                            brightness,
                            oled_mul,
                            visual_params,
                        );
                        drew_shader = true;
                    }
                }
                SurfaceContent::Web3D(_) => {}
            }

            if !oled_pure_black_active
                && let Some(pipeline) = &self.fade_pipeline
            {
                surf.fade.composite(&self.queue, pipeline, &mut encoder, &view, Instant::now());
            }
            if !oled_pure_black_active {
                for widget in &surf.widgets {
                    widget.clock.draw(&mut encoder, &view, surf.widget_shift);
                    widget.hud.draw(&mut encoder, &view, surf.widget_shift);
                }
            }
            surf.presented = true;
            surf.has_swapchain_frame = true;
            self.queue.submit(Some(encoder.finish()));
            self.queue.present(frame);
            self.video_writes_pending = false;
            if std::mem::take(&mut surf.new_video_frame)
                || still_fx_active
                || surf.fade.running()
                || !matches!(surf.content, SurfaceContent::Video(_))
            {
                surf.fps.count();
            }
            let text = surf.widgets.iter().find_map(|w| w.hud.text()).unwrap_or_default();
            if surf.presented_hud != text {
                surf.presented_hud.clear();
                surf.presented_hud.push_str(text);
            }
        }

        if oled_pure_black_active && all_visible_black_presented {
            self.oled_black_presented = true;
        }
        // Video planes arrive before render_frame. Flush once if no surface submitted them.
        if std::mem::take(&mut self.video_writes_pending) {
            self.queue.submit([]);
            self.draining_missed_frame = true;
        }
        if drew_shader {
            self.shader_frames_rendered = self.shader_frames_rendered.wrapping_add(1);
        }
        if drew_video {
            self.video_frames_rendered = self.video_frames_rendered.wrapping_add(1);
        }

        Ok(())
    }

    fn build_surface_content(
        &mut self,
        resolved: &ResolvedWallpaper,
        window: &WallpaperWindow,
        monitor_name: &str,
    ) -> Result<SurfaceContent> {
        // The initial 3D depth buffer must obey the same limit as the swap chain,
        // even when Span All covers more pixels than one GPU texture can hold.
        let limit = self.device.limits().max_texture_dimension_2d;
        let (width, height) = surface_extent(window.width, window.height, limit);
        match &resolved.source {
            WallpaperSource::Wgsl(src) => {
                let compiled = validate_wgsl(src)?;
                self.create_shader_surface_state(compiled)
            }
            WallpaperSource::Video { path, still } => {
                let vu = VideoUniforms {
                    color: crate::engine::video::VideoColor::default().0,
                    screen_size: [width as f32, height as f32],
                    video_size: [1920.0, 1080.0],
                    scaling_mode: 0,
                    framing: crate::config::Framing::default().uniform(),
                    pixel_format: VideoPixelFormat::Nv12.uniform_code(),
                    brightness: 1.0,
                    contrast: 1.0,
                    saturation: 1.0,
                    blur_radius: 0.0,
                    loop_fade: 1.0,
                    _pad: 0.0,
                    mastering: [0.0; 4],
                    fx_params: [0.0, 0.0, 0.5, 0.5],
                };
                let uniform_buffer =
                    self.device
                        .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                            label: Some("Video Uniform Buffer"),
                            contents: bytemuck::bytes_of(&vu),
                            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        });
                Ok(SurfaceContent::Video(VideoSurfaceState {
                    color: crate::engine::video::VideoColor::default().0,
                    video_path: path.clone(),
                    still: *still,
                    video_width: 0,
                    video_height: 0,
                    pixel_format: VideoPixelFormat::Nv12,
                    primary_texture: None,
                    uv_texture: None,
                    tex_generation: 0,
                    bind_group: None,
                    uniform_buffer,
                    last_loop_fade: 1.0,
                    last_loop_wrap_gen: 0,
                    last_tuning_bits: [0; 14],
                    smooth_cursor: [0.5, 0.5],
                    dirty: false,
                    has_frame: false,
                }))
            }
            WallpaperSource::Scene3D(src) => {
                let pipes = self.scene3d_pipelines.get_or_insert_with(|| {
                    Scene3DPipelines::new(&self.device, &self.queue, self.surface_format)
                });
                let state = GpuScene3DState::from_source(
                    &self.device,
                    &self.queue,
                    pipes,
                    src.clone(),
                    width,
                    height,
                )?;
                Ok(SurfaceContent::Scene3D(Box::new(state)))
            }
            WallpaperSource::Parallax3D { manifest_path } => {
                let pipes = self
                    .parallax_pipelines
                    .get_or_insert_with(|| ParallaxPipelines::new(&self.device, self.surface_format));
                let state =
                    GpuParallaxSceneState::load(&self.device, &self.queue, pipes, manifest_path)?;
                Ok(SurfaceContent::Parallax3D(Box::new(state)))
            }
            WallpaperSource::Web3D { html_path } => {
                let wv = WebViewWallpaperHost::new(
                    &self.host,
                    monitor_name,
                    window.screen_x,
                    window.screen_y,
                    width,
                    height,
                    html_path,
                )?;
                Ok(SurfaceContent::Web3D(Box::new(wv)))
            }
        }
    }

    fn create_shader_surface_state(
        &self,
        compiled: ValidatedWgslProgram,
    ) -> Result<SurfaceContent> {
        let pipeline = self.compile_shader_pipeline(&compiled)?;
        let init_uniforms = ShaderUniforms::default();
        let uniform_buffer = self
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Shader Uniform Buffer"),
                contents: bytemuck::bytes_of(&init_uniforms),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Shader Uniform BindGroup"),
            layout: &self.shader_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buffer.as_entire_binding(),
            }],
        });

        Ok(SurfaceContent::Shader(ShaderSurfaceState {
            compiled,
            pipeline: Some(pipeline),
            uniform_buffer,
            bind_group,
        }))
    }

    fn compile_shader_pipeline(
        &self,
        compiled: &ValidatedWgslProgram,
    ) -> Result<wgpu::RenderPipeline> {
        let shader_module = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("OurWallpaper Shader"),
                source: wgpu::ShaderSource::Wgsl(compiled.wgsl_source.as_str().into()),
            });

        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("OurWallpaper Shader Pipeline"),
                layout: Some(&self.shader_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader_module,
                    entry_point: Some(compiled.vertex_entry.as_str()),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader_module,
                    entry_point: Some(compiled.fragment_entry.as_str()),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: self.surface_format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            });

        Ok(pipeline)
    }
}

type RawSurfaceEntry = (Arc<WallpaperWindow>, String, wgpu::Surface<'static>);
type SurfaceInitResult = (wgpu::Instance, Vec<RawSurfaceEntry>, wgpu::Adapter);

fn init_instance_and_adapter(
    preference: crate::config::GpuPreference,
    windows: &[(Arc<WallpaperWindow>, String)],
) -> Result<SurfaceInitResult> {
    let mut last_err = None;
    for backend in [wgpu::Backends::DX12, wgpu::Backends::VULKAN] {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = backend;
        desc.flags = wgpu::InstanceFlags::empty();
        // Use FXC shader compiler for DX12 to avoid loading heavy external dxcompiler.dll (~30MB).
        desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
        let instance = wgpu::Instance::new(desc);

        let mut surfaces = Vec::with_capacity(windows.len());
        let mut ok = true;
        for (win, name) in windows {
            match instance.create_surface(Arc::clone(win)) {
                Ok(s) => surfaces.push((Arc::clone(win), name.clone(), s)),
                Err(err) => {
                    last_err = Some(anyhow::anyhow!(
                        "Surface creation failed on {backend:?} for '{name}': {err}"
                    ));
                    ok = false;
                    break;
                }
            }
        }
        if !ok || surfaces.is_empty() {
            continue;
        }

        let adapter_res = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: match preference {
                crate::config::GpuPreference::Auto => wgpu::PowerPreference::None,
                crate::config::GpuPreference::LowPower => wgpu::PowerPreference::LowPower,
                crate::config::GpuPreference::HighPerformance => wgpu::PowerPreference::HighPerformance,
            },
            compatible_surface: Some(&surfaces[0].2),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .or_else(|_| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::None,
                compatible_surface: Some(&surfaces[0].2),
                force_fallback_adapter: false,
                ..Default::default()
            }))
        });

        match adapter_res {
            Ok(adapter) => return Ok((instance, surfaces, adapter)),
            Err(err) => {
                last_err = Some(anyhow::anyhow!(
                    "No compatible adapter found on {backend:?}: {err}"
                ));
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("No compatible DX12 or Vulkan GPU adapter found")))
}

fn pick_present_mode(
    modes: &[wgpu::PresentMode],
    fps_cap: u32,
    surface_count: usize,
) -> wgpu::PresentMode {
    // Use 2-backbuffer VSync `Fifo` whenever uncapped (`fps_cap == 0`, preventing 100% GPU spin)
    // or single-monitor, and 2-backbuffer `Immediate` on multi-monitor when capped (avoids
    // Mailbox's 3rd full-resolution backbuffer ~66 MB VRAM/RAM overhead while preventing dual-VBlank halving).
    if (fps_cap == 0 || surface_count <= 1) && modes.contains(&wgpu::PresentMode::Fifo) {
        return wgpu::PresentMode::Fifo;
    }
    if modes.contains(&wgpu::PresentMode::Immediate) {
        return wgpu::PresentMode::Immediate;
    }
    if modes.contains(&wgpu::PresentMode::Fifo) {
        return wgpu::PresentMode::Fifo;
    }
    if modes.contains(&wgpu::PresentMode::Mailbox) {
        wgpu::PresentMode::Mailbox
    } else {
        modes.first().copied().unwrap_or(wgpu::PresentMode::Fifo)
    }
}

/// Create reusable GPU textures matching either native `NV12` (`R8Unorm` Y + `Rg8Unorm` UV)
/// or `BGRA` (`Bgra8Unorm` + 1x1 dummy `Rg8Unorm`).
pub fn create_video_textures(
    device: &wgpu::Device,
    frame: &VideoFrameBuffer,
) -> (wgpu::Texture, wgpu::Texture) {
    match frame.format {
        VideoPixelFormat::Nv12 => {
            let y_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("OurWallpaper NV12 Y Texture"),
                size: wgpu::Extent3d {
                    width: frame.width.max(1),
                    height: frame.height.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let uv_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("OurWallpaper NV12 UV Texture"),
                size: wgpu::Extent3d {
                    width: frame.uv_width.max(1),
                    height: frame.uv_height.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rg8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            (y_tex, uv_tex)
        }
        VideoPixelFormat::Bgra => {
            let bgra_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("OurWallpaper BGRA Video Texture"),
                size: wgpu::Extent3d {
                    width: frame.width.max(1),
                    height: frame.height.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let dummy_uv = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("OurWallpaper Dummy UV Texture"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rg8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            (bgra_tex, dummy_uv)
        }
    }
}

/// Upload 256-byte row-aligned frame planes directly into GPU textures (zero extra staging copies).
pub fn write_video_frame_to_textures(
    queue: &wgpu::Queue,
    primary_tex: &wgpu::Texture,
    uv_tex: &wgpu::Texture,
    frame: &VideoFrameBuffer,
) {
    let primary_bytes = (frame.primary_stride as usize) * (frame.height as usize);
    if frame.primary.len() < primary_bytes || frame.primary_stride == 0 {
        return;
    }

    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: primary_tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &frame.primary[..primary_bytes],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(frame.primary_stride),
            rows_per_image: Some(frame.height),
        },
        wgpu::Extent3d {
            width: frame.width,
            height: frame.height,
            depth_or_array_layers: 1,
        },
    );

    if frame.format == VideoPixelFormat::Nv12 {
        let uv_bytes = (frame.uv_stride as usize) * (frame.uv_height as usize);
        if frame.uv.len() >= uv_bytes && frame.uv_stride > 0 && frame.uv_width > 0 && frame.uv_height > 0
        {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: uv_tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &frame.uv[..uv_bytes],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(frame.uv_stride),
                    rows_per_image: Some(frame.uv_height),
                },
                wgpu::Extent3d {
                    width: frame.uv_width,
                    height: frame.uv_height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

/// Headless GPU texture uploader used by `--test-youtube-qualities` to benchmark real
/// Media Foundation NV12/BGRA decode + live `wgpu::Queue::write_texture` GPU uploads across 120 frames.
pub struct HeadlessVideoUploader {
    _instance: wgpu::Instance,
    device: wgpu::Device,
    queue: wgpu::Queue,
    width: u32,
    height: u32,
    format: VideoPixelFormat,
    primary_tex: Option<wgpu::Texture>,
    uv_tex: Option<wgpu::Texture>,
}

impl HeadlessVideoUploader {
    pub fn new() -> Result<Self> {
        let mut last_err = None;
        for backend in [wgpu::Backends::DX12, wgpu::Backends::VULKAN] {
            let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
            desc.backends = backend;
            desc.flags = wgpu::InstanceFlags::empty();
            desc.backend_options.dx12.shader_compiler = wgpu::Dx12Compiler::Fxc;
            let instance = wgpu::Instance::new(desc);

            let adapter_res = pollster::block_on(instance.request_adapter(
                &wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                    ..Default::default()
                },
            ));
            match adapter_res {
                Ok(adapter) => {
                    let (device, queue) =
                        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                            label: Some("OurWallpaper Headless Video Uploader"),
                            required_features: wgpu::Features::empty(),
                            required_limits: wgpu::Limits::downlevel_defaults()
                                .using_resolution(adapter.limits()),
                            memory_hints: wgpu::MemoryHints::MemoryUsage,
                            ..Default::default()
                        }))?;
                    return Ok(Self {
                        _instance: instance,
                        device,
                        queue,
                        width: 0,
                        height: 0,
                        format: VideoPixelFormat::Nv12,
                        primary_tex: None,
                        uv_tex: None,
                    });
                }
                Err(err) => last_err = Some(anyhow::anyhow!("{backend:?}: {err}")),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("No compatible GPU adapter found")))
    }

    pub fn upload(&mut self, frame: &VideoFrameBuffer) {
        if frame.width == 0 || frame.height == 0 {
            return;
        }
        let need_alloc = self.primary_tex.is_none()
            || self.uv_tex.is_none()
            || self.width != frame.width
            || self.height != frame.height
            || self.format != frame.format;
        if need_alloc {
            let (p, uv) = create_video_textures(&self.device, frame);
            self.primary_tex = Some(p);
            self.uv_tex = Some(uv);
            self.width = frame.width;
            self.height = frame.height;
            self.format = frame.format;
        }
        if let (Some(p), Some(uv)) = (&self.primary_tex, &self.uv_tex) {
            write_video_frame_to_textures(&self.queue, p, uv, frame);
            self.queue.submit(std::iter::empty());
        }
    }

    pub fn clear_textures(&mut self) {
        self.primary_tex = None;
        self.uv_tex = None;
        self.width = 0;
        self.height = 0;
        let _ = self.device.poll(wgpu::PollType::wait_indefinitely());
    }
}

/// Resolve a wallpaper ID to the built-in fallback shader or a custom video/3D/Web/Parallax entry.
pub fn resolve_wallpaper(id: &str, config: &AppConfig) -> Result<ResolvedWallpaper> {
    if let Some(builtin) = find_builtin(id) {
        return Ok(ResolvedWallpaper {
            id: builtin.id.to_string(),
            source: WallpaperSource::Wgsl(builtin.wgsl_source.to_string()),
        });
    }

    if let Some(custom) = config.custom_wallpapers.iter().find(|w| w.id == id) {
        match custom.kind {
            CustomWallpaperKind::Video | CustomWallpaperKind::YouTubeVideo | CustomWallpaperKind::Image => {
                return Ok(ResolvedWallpaper {
                    id: custom.id.clone(),
                    source: WallpaperSource::Video {
                        path: custom.path.clone(),
                        still: custom.kind == CustomWallpaperKind::Image,
                    },
                });
            }
            CustomWallpaperKind::Scene3D => {
                return Ok(ResolvedWallpaper {
                    id: custom.id.clone(),
                    source: WallpaperSource::Scene3D(Scene3DSource::GltfPath(PathBuf::from(
                        &custom.path,
                    ))),
                });
            }
            CustomWallpaperKind::Parallax3D => {
                return Ok(ResolvedWallpaper {
                    id: custom.id.clone(),
                    source: WallpaperSource::Parallax3D {
                        manifest_path: PathBuf::from(&custom.path),
                    },
                });
            }
            CustomWallpaperKind::Web3D => {
                return Ok(ResolvedWallpaper {
                    id: custom.id.clone(),
                    source: WallpaperSource::Web3D {
                        html_path: custom.path.clone(),
                    },
                });
            }
        }
    }

    bail!("Unknown wallpaper ID '{id}'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dual_monitor_cap_transitions_respect_each_surface() {
        use wgpu::PresentMode::{Fifo, Immediate};
        for (fps, expected) in [(60, Immediate), (0, Fifo), (30, Immediate), (144, Immediate), (0, Fifo)] {
            assert_eq!(pick_present_mode(&[Fifo, Immediate], fps, 2), expected);
            assert_eq!(pick_present_mode(&[Fifo], fps, 2), Fifo);
            assert_eq!(pick_present_mode(&[Fifo, Immediate], fps, 1), Fifo);
        }
    }

    #[test]
    fn cancelled_still_generation_cannot_deliver_to_a_replacement() {
        let (tx, result) = std::sync::mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut job = Some(StillJob { path: "old".into(), cancel: cancel.clone(), result });
        assert!(StillJob::poll(&mut job, "new", 4096).is_none());
        drop(job);
        assert!(cancel.load(Ordering::Acquire));
        assert!(tx.send(Ok(VideoFrameBuffer::default())).is_err());
    }

    fn await_images(r: &mut Renderer, cfg: &AppConfig, visible: &HashSet<String>, failures: u8) -> Result<()> {
        let start = Instant::now();
        loop {
            crate::platform::win32_desktop::pump_win32_messages();
            r.render_frame(cfg, visible)?;
            if r.surfaces.iter().all(|s| {
                if failures != 0 { s.restore_failures >= failures }
                else { matches!(&s.content, SurfaceContent::Video(v) if v.has_frame) }
            }) { return Ok(()); }
            anyhow::ensure!(start.elapsed().as_secs() < 5, "Image restore stalled");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    // Read the actual display tiles on an isolated backdrop, without capturing the user's desktop.
    fn check_split_widgets(renderer: &mut Renderer, config: &mut AppConfig) -> Result<()> {
        let visible = HashSet::new();
        let layout = config.monitor_layout;
        for m in &renderer.monitors {
            let mut clock = config.clock;
            clock.enabled = m.index == 1;
            clock.style = crate::engine::clock::Style::Digital;
            clock.color = [107, 209, 255];
            let mut stats = config.stats;
            stats.enabled = m.is_primary;
            stats.sync_color = false;
            stats.color = [255, 203, 123];
            config.display_clocks.insert(m.widget_id().to_owned(), clock);
            config.display_stats.insert(m.widget_id().to_owned(), stats);
        }
        let start = Instant::now();
        loop {
            crate::platform::win32_desktop::pump_win32_messages();
            renderer.render_frame(config, &visible)?;
            if renderer.surfaces.iter().flat_map(|s| &s.widgets).any(|w| w.hud.text().is_some()) {
                break;
            }
            assert!(start.elapsed().as_secs() < 8, "no HUD sample");
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        for (index, surface) in renderer.surfaces.iter().enumerate() {
            for w in &surface.widgets {
                let m = &renderer.monitors[w.monitor];
                assert_eq!(w.clock.tile_count().unwrap_or(0), usize::from(m.index == 1));
                assert_eq!(w.hud.text().is_some(), m.is_primary);
            }
            let Some(folder) = std::env::var_os("OURWALLPAPER_WIDGET_SHOTS") else { continue };
            let (width, height) = (surface.config.width, surface.config.height);
            let device = &renderer.device;
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
                mip_level_count: 1, sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: surface.config.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = tex.create_view(&Default::default());
            let mut encoder = device.create_command_encoder(&Default::default());
            drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view, resolve_target: None, depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            }));
            for w in &surface.widgets {
                w.clock.draw(&mut encoder, &view, [0; 2]);
                w.hud.draw(&mut encoder, &view, [0; 2]);
            }
            let row = width * 4;
            let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: None, size: u64::from(padded) * u64::from(height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut pixels = crate::engine::thumbnail::readback_texture_rgba(
                device, &renderer.queue, encoder, &tex, &buf, row, padded,
            )?;
            if matches!(tex.format(), wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb) {
                for px in pixels.as_chunks_mut::<4>().0 { px.swap(0, 2); }
            }
            let path = std::path::PathBuf::from(folder).join(format!("{layout:?}-{index}.png"));
            image::save_buffer(path, &pixels, width, height, image::ColorType::Rgba8)?;
        }
        if layout == MonitorLayout::SpanAll {
            renderer.mask_span_widgets(&HashSet::from([renderer.monitors[1].device_name.clone()]));
            renderer.render_frame(config, &visible)?;
            assert!(renderer.surfaces[0].widgets.iter().all(|w| w.clock.tile_count().is_none()));
            assert!(renderer.surfaces[0].widgets.iter().any(|w| w.hud.text().is_some()));
            renderer.mask_span_widgets(&visible);
        }
        config.display_clocks.clear();
        config.display_stats.clear();
        renderer.render_frame(config, &visible)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and creates temporary wallpaper surfaces"]
    fn desktop_clock_pause_resume_on_real_displays() -> Result<()> {
        use crate::platform::win32_desktop::{discover_desktop_host, pump_win32_messages};
        let host = discover_desktop_host()?;
        for monitor_layout in [MonitorLayout::PerMonitor, MonitorLayout::SpanAll] {
            let mut config = AppConfig { monitor_layout, ..Default::default() };
            config.clock.enabled = true;
            config.clock.seconds = true;
            config.stats.enabled = true;
            config.transition = crate::automation::Transition::Fast;
            config.custom_wallpapers.push(serde_json::from_value(serde_json::json!({
                "name":"Studio", "id":"studio", "kind":"image",
                "path":std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon_1024.png")
            }))?);
            let mut renderer = Renderer::new(&host, &config)?;
            let visible = HashSet::new();
            let count = |r: &Renderer| r.surfaces.iter()
                .flat_map(|s| &s.widgets).filter_map(|w| w.clock.tile_count()).sum::<usize>();
            let empty = |r: &Renderer| r.surfaces.iter().flat_map(|s| &s.widgets).all(|w| w.clock.tile_count().is_none());
            let displays = renderer.monitors.len();
            println!("{monitor_layout:?} on {displays} displays");
            renderer.render_frame(&config, &visible)?;
            assert_eq!(count(&renderer), 1);
            config.clock.all_displays = true;
            renderer.render_frame(&config, &visible)?;
            assert_eq!(count(&renderer), displays);
            if monitor_layout == MonitorLayout::PerMonitor && displays > 1 {
                let hidden = HashSet::from([renderer.monitors[0].device_name.clone()]);
                renderer.release_occluded_monitor_vram(&hidden);
                renderer.render_frame(&config, &hidden)?;
                assert_eq!(count(&renderer), displays - 1);
                renderer.render_frame(&config, &visible)?;
                assert_eq!(count(&renderer), displays);
            }
            if displays > 1 {
                check_split_widgets(&mut renderer, &mut config)?;
                assert_eq!(count(&renderer), displays);
            }
            // Exercise the real schedule path rather than a manual switch.
            config.schedule.enabled = true;
            config.schedule.night.wallpaper = "studio".into();
            let mut scheduled = crate::daemon::ScheduledDisplays::default();
            if monitor_layout == MonitorLayout::PerMonitor && displays > 1 {
                let covered = HashSet::from([renderer.surfaces[0].monitor_name.clone()]);
                renderer.release_occluded_monitor_vram(&covered);
                assert_eq!(scheduled.apply(&mut renderer, &mut config, &covered, true, true), Ok(true));
                assert_ne!(renderer.surfaces[0].wallpaper_id, "studio");
                assert!(renderer.surfaces[0].fade.current().is_none());
                assert_eq!(renderer.surfaces[1].wallpaper_id, "studio");
                assert!(renderer.surfaces[1].fade.current().is_some());
                renderer.render_frame(&config, &covered)?;
                assert_eq!(scheduled.apply(&mut renderer, &mut config, &visible, true, false), Ok(true));
                renderer.render_frame(&config, &visible)?;
                assert!(renderer.surfaces.iter().all(|s| s.wallpaper_id == "studio"));
                assert_eq!(scheduled.apply(&mut renderer, &mut config, &visible, false, true), Ok(true));
                renderer.render_frame(&config, &visible)?;
            }
            assert_eq!(scheduled.apply(&mut renderer, &mut config, &visible, true, true), Ok(true));
            assert!(renderer.surfaces.iter().all(|s| s.fade.current().is_some()));
            await_images(&mut renderer, &config, &visible, 0)?;
            assert!(renderer.transitioning());
            let begin = Instant::now();
            while renderer.transitioning() && begin.elapsed().as_secs() < 2 {
                pump_win32_messages();
                std::thread::sleep(std::time::Duration::from_millis(15));
                renderer.render_frame(&config, &visible)?;
            }
            assert!(renderer.surfaces.iter().all(|s| s.fade.current().is_none()));
            assert_eq!(scheduled.apply(&mut renderer, &mut config, &visible, false, true), Ok(true));
            renderer.render_frame(&config, &visible)?;
            assert!(renderer.transitioning());
            renderer.pause_visible_freeze();
            assert!(renderer.surfaces.iter().all(|s| s.fade.current().is_none()));
            assert!(empty(&renderer));
            renderer.resume_from_visible_freeze();
            for _ in 0..3 {
                pump_win32_messages();
                renderer.render_frame(&config, &visible)?;
                assert_eq!(count(&renderer), displays);
                renderer.release_vram_for_pause();
                let frame = renderer.frame_counter;
                assert!(empty(&renderer));
                std::thread::sleep(std::time::Duration::from_millis(1050));
                renderer.render_frame(&config, &visible)?;
                assert_eq!(renderer.frame_counter, frame);
                assert!(empty(&renderer));
                renderer.resume_from_pause()?;
                renderer.render_frame(&config, &visible)?;
                assert_eq!(count(&renderer), displays);
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and creates temporary wallpaper surfaces"]
    fn desktop_fps_counts_new_images_only() -> Result<()> {
        use crate::platform::win32_desktop::{discover_desktop_host, pump_win32_messages};
        use std::time::Duration;
        let host = discover_desktop_host()?;
        let mut config = AppConfig { transition: crate::automation::Transition::Off, ..Default::default() };
        config.stats = super::super::stats::Stats {
            enabled: true, cpu: false, gpu: false, ram: false, fps: true, ..Default::default()
        };
        for (id, kind, path) in [
            ("still", "image", concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icon_1024.png")),
            ("clip", "video", "synthetic.mp4"),
        ] {
            config.custom_wallpapers.push(serde_json::from_value(serde_json::json!({
                "name": id, "id": id, "kind": kind, "path": path
            }))?);
        }
        let frame = VideoFrameBuffer {
            width: 256, height: 256, format: VideoPixelFormat::Bgra,
            primary: vec![96; 256 * 256 * 4], primary_stride: 1024, ..Default::default()
        };
        let visible = HashSet::new();
        let mut renderer = Renderer::new(&host, &config)?;
        let all: Vec<_> = (0..renderer.surfaces.len()).collect();
        for id in ["starfield_nebula", "clip", "still"] {
            renderer.apply_wallpaper(None, id, &config)?;
            for surface in &mut renderer.surfaces { surface.fps = Default::default(); }
            // The engine loops at about 60 Hz, the clip delivers every third image.
            let start = Instant::now();
            let (mut loops, mut images) = (0u32, 0u32);
            while start.elapsed() < Duration::from_millis(3500) {
                pump_win32_messages();
                if id == "clip" && loops.is_multiple_of(3) {
                    renderer.upload_shared_video_frame("synthetic.mp4", &all, &frame, &config, &visible);
                }
                images += u32::from(id == "starfield_nebula" || id == "clip" && loops.is_multiple_of(3));
                renderer.render_frame(&config, &visible)?;
                loops += 1;
                std::thread::sleep(Duration::from_millis(15));
            }
            let expected = images as f32 / start.elapsed().as_secs_f32();
            let text = renderer.hud_text().unwrap_or_default();
            println!("{id}: HUD '{text}', delivered {expected:.1}, loop {:.1}",
                loops as f32 / start.elapsed().as_secs_f32());
            let shown: f32 = text.trim_start_matches("FPS").trim().parse()?;
            assert!((shown - expected).abs() <= 3., "{id}: HUD {shown}, delivered {expected}");
        }
        Ok(())
    }

    #[test]
    #[ignore = "interactive Windows desktop, set OURWALLPAPER_TEST_MP4 to a short local H.264 clip"]
    fn desktop_rapid_media_and_host_recovery() -> Result<()> {
        use crate::engine::video::VideoDecoder;
        use crate::platform::win32_desktop::{
            discover_desktop_host, process_resource_snapshot, pump_win32_messages,
        };
        let clip = std::env::var("OURWALLPAPER_TEST_MP4")?;
        let root = std::env::temp_dir().join(format!("ow_rapid_{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let model = root.join("مشهد.glb");
        std::fs::write(&model, super::super::scene3d::tests::build_minimal_valid_glb([0.; 3], 1.))?;
        let image = root.join("سماء 🌙.png");
        image::RgbaImage::new(64, 64).save(&image)?;
        let host = discover_desktop_host()?;
        let visible = HashSet::new();
        let mut samples = Vec::new();
        let mut r = Renderer::new(&host, &AppConfig::default())?;
        let initial_device = r.device_lost.clone();
        for round in 0..8 {
            let mut cfg = AppConfig {
                monitor_layout: if round % 2 == 0 { MonitorLayout::PerMonitor } else { MonitorLayout::SpanAll },
                ..Default::default()
            };
            cfg.clock.enabled = true;
            cfg.clock.all_displays = true;
            cfg.stats.enabled = true;
            cfg.transition = crate::automation::Transition::Cinematic;
            for (id, kind, path) in [
                ("clip", CustomWallpaperKind::Video, PathBuf::from(&clip)),
                ("still", CustomWallpaperKind::Image, image.clone()),
                ("scene", CustomWallpaperKind::Scene3D, model.clone()),
                ("missing", CustomWallpaperKind::Image, root.join("deleted.jpg")),
            ] {
                cfg.custom_wallpapers.push(serde_json::from_value(serde_json::json!({
                    "id":id, "kind":kind, "name":id, "path":path,
                }))?);
            }
            r = r.reattach(&host, &cfg)?;
            assert!(Arc::ptr_eq(&initial_device, &r.device_lost));
            r.render_frame(&cfg, &visible)?;
            let mut stale = host;
            stale.parent_hwnd = Default::default();
            assert!(!r.ensure_surfaces_visible(&stale));
            assert!(r.ensure_surfaces_visible(&host));
            for id in ["clip", "still", "scene", crate::config::DEFAULT_WALLPAPER_ID, "clip"] {
                pump_win32_messages();
                r.apply_wallpaper(None, id, &cfg)?;
                if id == "clip" {
                    let decoder = VideoDecoder::start(clip.clone());
                    let mut frame = VideoFrameBuffer::default();
                    let mut seq = 0;
                    let indices: Vec<_> = (0..r.surfaces.len()).collect();
                    for _ in 0..2 {
                        let start = Instant::now();
                        decoder.set_paused(false);
                        while !decoder.take_if_newer(&mut seq, &mut frame) {
                            if let Some(err) = decoder.last_error() { bail!("{err}"); }
                            anyhow::ensure!(start.elapsed().as_secs() < 8, "stalled reader");
                            pump_win32_messages();
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        r.upload_shared_video_frame(&crate::config::normalize_path_key(&clip),
                            &indices, &frame, &cfg, &visible);
                        r.render_frame(&cfg, &visible)?;
                        let key = crate::config::normalize_path_key(&clip);
                        let original = r.shared_video_textures[&key].primary_texture.clone();
                        for cap in [60, 0, 30, 144, 0] {
                            r.sync_present_mode(cap);
                            for s in &r.surfaces {
                                let caps = s.surface.get_capabilities(&r.adapter);
                                assert_eq!(s.config.present_mode, pick_present_mode(&caps.present_modes, cap, r.surfaces.len()));
                            }
                            assert!(Arc::ptr_eq(&initial_device, &r.device_lost));
                            assert!(Arc::ptr_eq(&original, &r.shared_video_textures[&key].primary_texture));
                            r.render_frame(&cfg, &visible)?;
                        }
                        decoder.set_paused(true);
                        assert!(decoder.wait_until_unloaded(std::time::Duration::from_secs(3)));
                    }
                    let start = Instant::now();
                    drop(decoder);
                    assert!(start.elapsed().as_secs() < 3);
                }
                r.render_frame(&cfg, &visible)?;
                if id == "still" { await_images(&mut r, &cfg, &visible, 0)?; }
                assert!(!r.needs_device_rebuild());
                assert!(r.surfaces.iter().all(|s| s.presented && s.wallpaper_id == id));
            }
            if round == 0 {
                r.apply_wallpaper(None, "still", &cfg)?;
                r.render_frame(&cfg, &visible)?;
                let flag = r.still_job.as_ref().unwrap().cancel.clone();
                r.release_vram_for_pause();
                assert!(flag.load(Ordering::Acquire) && r.still_job.is_none());
                r.resume_from_pause()?;
                let start = Instant::now();
                while r.still_job.is_none() {
                    r.render_frame(&cfg, &visible)?;
                    anyhow::ensure!(start.elapsed().as_secs() < 5, "restore not queued");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                r.pause_visible_freeze();
                assert!(r.freeze_pending);
                let frames = r.video_frames_rendered;
                while r.freeze_pending {
                    r.finish_frozen_stills(&cfg, &visible);
                    anyhow::ensure!(start.elapsed().as_secs() < 5, "visible freeze stalled");
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                assert!(r.video_frames_rendered > frames && r.shared_video_textures.is_empty());
                r.resume_from_visible_freeze();
            }
            r.apply_wallpaper(None, "missing", &cfg)?;
            await_images(&mut r, &cfg, &visible, 1)?;
            for s in &mut r.surfaces {
                assert!(!s.restore_failed());
                s.last_scene_failure = Instant::now().checked_sub(std::time::Duration::from_secs(6));
            }
            await_images(&mut r, &cfg, &visible, 2)?;
            assert!(r.surfaces.iter().all(RenderSurface::restore_failed));
            r.apply_wallpaper(None, crate::config::DEFAULT_WALLPAPER_ID, &cfg)?;
            r.render_frame(&cfg, &visible)?;
            assert!(r.surfaces.iter().all(|s| s.presented && !s.restore_failed()));
            r.release_vram_for_pause();
            assert!(r.shared_video_textures.is_empty());
            assert!(r.surfaces.iter().all(|s| s.fade.current().is_none()));
            pump_win32_messages();
            std::thread::sleep(std::time::Duration::from_millis(250));
            let snap = process_resource_snapshot(std::process::id()).context("process counters")?;
            println!("round {round}: handles {} GDI {} USER {} private {:.1} MiB",
                snap.handle_count, snap.gdi_objects, snap.user_objects, snap.private_mb);
            samples.push(snap);
        }
        // Compare like layouts after Media Foundation and the graphics driver warm up.
        for i in [2, 3] {
            assert!(samples[i+2].user_objects <= samples[i].user_objects + 2);
            assert!(samples[i+2].gdi_objects <= samples[i].gdi_objects + 2);
            assert!(samples[i+4].handle_count <= samples[i].handle_count + 3);
        }
        r.device_lost.store(true, Ordering::Release);
        r = r.reattach(&host, &AppConfig::default())?;
        assert!(!Arc::ptr_eq(&initial_device, &r.device_lost));
        r.render_frame(&AppConfig::default(), &visible)?;
        assert!(!r.needs_device_rebuild());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    #[ignore = "dual-display Windows desktop, set OURWALLPAPER_TEST_MP4 to a 4K H.264 clip"]
    fn desktop_failed_present_widget_uploads_stay_bounded() -> Result<()> {
        use crate::engine::video::VideoDecoder;
        use crate::platform::win32_desktop::{
            discover_desktop_host, process_resource_snapshot, pump_win32_messages,
        };
        let clip = std::env::var("OURWALLPAPER_TEST_MP4")?;
        let host = discover_desktop_host()?;
        let visible = HashSet::new();
        let mut cfg = AppConfig {
            transition: crate::automation::Transition::Off,
            ..Default::default()
        };
        cfg.clock.enabled = true;
        cfg.clock.all_displays = true;
        cfg.clock.seconds = true;
        cfg.stats.enabled = true;
        cfg.stats.ram = true;
        cfg.custom_wallpapers.push(serde_json::from_value(serde_json::json!({
            "name": "clip", "id": "clip", "kind": "video", "path": &clip
        }))?);
        let mut renderer = Renderer::new(&host, &cfg)?;
        renderer.apply_wallpaper(None, "clip", &cfg)?;
        let indices: Vec<_> = (0..renderer.surfaces.len()).collect();
        let decoder = VideoDecoder::start(clip.clone());
        let mut frame = VideoFrameBuffer::default();
        let mut seq = 0;
        let start = Instant::now();
        while !decoder.take_if_newer(&mut seq, &mut frame) {
            if let Some(err) = decoder.last_error() { bail!("{err}"); }
            anyhow::ensure!(start.elapsed().as_secs() < 8, "stalled reader");
            pump_win32_messages();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        renderer.upload_shared_video_frame(
            &crate::config::normalize_path_key(&clip), &indices, &frame, &cfg, &visible,
        );
        assert_eq!((frame.width, frame.height), (3840, 2160));
        renderer.render_frame(&cfg, &visible)?;
        decoder.set_paused(true);
        assert!(decoder.wait_until_unloaded(std::time::Duration::from_secs(3)));

        let primary = renderer.monitors.iter().find(|m| m.is_primary).context("primary")?;
        let covered = HashSet::from([primary.device_name.clone()]);
        let screen = renderer.surfaces.iter().position(|s| !covered.contains(&s.monitor_name))
            .context("requires a second display")?;
        let key = crate::config::normalize_path_key(&clip);
        let delay = std::time::Duration::from_millis(8);
        for _ in 0..12 {
            renderer.release_vram_for_pause();
            renderer.resume_from_pause()?;
            renderer.upload_shared_video_frame(&key, &indices, &frame, &cfg, &visible);
            renderer.render_frame(&cfg, &visible)?;
            renderer.release_occluded_monitor_vram(&covered);
            pump_win32_messages();
        }
        for _ in 0..400 {
            cfg.clock.color[0] ^= 1;
            cfg.stats.color[0] ^= 1;
            renderer.render_frame(&cfg, &covered)?;
            pump_win32_messages();
            std::thread::sleep(delay);
        }
        // Change the clock on a held frame without a new decode. The edit must survive
        // every timeout, then appear on the first successful presentation.
        let presented = renderer.video_frames_rendered;
        let baseline = process_resource_snapshot(std::process::id()).context("baseline counters")?;
        println!("before: {:.1} private, {:.1} WS, {} handles",
            baseline.private_mb, baseline.working_set_mb, baseline.handle_count);
        TEST_TIMEOUT.set(true);
        for i in 1..=600 {
            cfg.clock.color[0] ^= 1;
            cfg.stats.color[0] ^= 1;
            if i % 10 == 0 {
                renderer.upload_shared_video_frame(&key, &indices, &frame, &cfg, &covered);
            }
            renderer.render_frame(&cfg, &covered)?;
            assert!(!renderer.video_writes_pending);
            assert_eq!(renderer.video_frames_rendered, presented);
            assert!(decoder.is_reader_unloaded());
            pump_win32_messages();
            std::thread::sleep(delay);
            if i % 50 == 0 {
                let current = process_resource_snapshot(std::process::id()).context("counters")?;
                println!("failed-present {i}: private={:.1} WS={:.1} handles={}",
                    current.private_mb, current.working_set_mb, current.handle_count);
                anyhow::ensure!(
                    current.private_mb < baseline.private_mb + 64.0
                        && current.working_set_mb < baseline.working_set_mb + 64.0
                        && current.handle_count <= baseline.handle_count + 32,
                    "failed-present resources grew without bound"
                );
            }
        }
        TEST_TIMEOUT.set(false);
        renderer.render_frame(&cfg, &covered)?;
        assert_eq!(renderer.video_frames_rendered, presented + 1);
        assert!(renderer.surfaces[screen].widgets[0].clock.tile_count().is_some());
        cfg.clock.enabled = false;
        cfg.stats.enabled = false;
        renderer.render_frame(&cfg, &covered)?;
        assert_eq!(renderer.video_frames_rendered, presented + 2);
        assert!(renderer.surfaces[screen].widgets[0].clock.tile_count().is_none());
        assert!(renderer.surfaces[screen].presented_hud.is_empty());
        Ok(())
    }

    #[test]
    fn audit_uncaptured_oom_requests_owner_thread_recovery() {
        let lost = AtomicBool::new(false);
        report_device_error(&lost, wgpu::Error::OutOfMemory {
            source: Box::new(std::io::Error::other("simulated allocation failure")),
        });
        assert!(lost.load(Ordering::Acquire));
    }

    #[test]
    fn healthy_primary_does_not_mask_secondary_surface_failure() {
        let mut primary = SurfaceFailures::default();
        let mut secondary = SurfaceFailures::default();
        for expected in [false, false, true] {
            primary.acquired();
            assert_eq!(secondary.needs_rebuild(), expected);
        }
        secondary.acquired();
        assert!(!secondary.needs_rebuild());
    }

    #[test]
    fn gpu_focal_bounds_portrait_ultrawide_span_and_zoom() {
        crate::engine::thumbnail::with_test_device(|device, queue| {
            // Run the production transform on GPU, including corner cases where
            // the intended focal point cannot be placed in the center.
            let source = format!("{VIDEO_BLIT_WGSL}{}", r#"
                @group(0) @binding(4) var<storage, read_write> result: array<vec4<f32>, 8>;
                fn bounds(screen: vec2f, mode: u32, f: vec3f) -> vec4f {
                    let src = vec2f(3840., 2160.);
                    return vec4f(framed_uv(vec2f(0.), screen, src, mode, f),
                                 framed_uv(vec2f(1.), screen, src, mode, f));
                }
                @compute @workgroup_size(1) fn verify() {
                    let wide = vec2f(7680., 2160.);
                    let normal = vec2f(1920., 1080.);
                    let portrait = vec2f(1080., 1920.);
                    result[0] = bounds(normal, 0u, vec3f(0.5, 0.5, 1.));
                    result[1] = bounds(portrait, 0u, vec3f(0., 1., 1.));
                    result[2] = bounds(portrait, 0u, vec3f(1., 0., 1.));
                    result[3] = bounds(wide, 0u, vec3f(1., 1., 1.));
                    result[4] = bounds(normal, 0u, vec3f(0.6, 0.4, 2.));
                    result[5] = bounds(normal, 0u, vec3f(-2., 2., 9.));
                    result[6] = bounds(wide, 1u, vec3f(0., 1., 0.));
                    result[7] = bounds(wide, 2u, vec3f(1., 0., 2.5));
                }
            "#);
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: None, source: wgpu::ShaderSource::Wgsl(source.into()),
            });
            let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: None, layout: None, module: &shader, entry_point: Some("verify"),
                compilation_options: Default::default(), cache: None,
            });
            let buffer = |usage| device.create_buffer(&wgpu::BufferDescriptor {
                label: None, size: 128, mapped_at_creation: false, usage,
            });
            use wgpu::BufferUsages as Usage;
            let results = buffer(Usage::STORAGE | Usage::COPY_SRC);
            let read = buffer(Usage::MAP_READ | Usage::COPY_DST);
            let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None, layout: &pipeline.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry { binding: 4, resource: results.as_entire_binding() }],
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_compute_pass(&Default::default());
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &bind, &[]);
                pass.dispatch_workgroups(1, 1, 1);
            }
            encoder.copy_buffer_to_buffer(&results, 0, &read, 0, 128);
            queue.submit(Some(encoder.finish()));
            read.slice(..).map_async(wgpu::MapMode::Read, |r| r.unwrap());
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            let data = read.slice(..).get_mapped_range().unwrap();
            let narrow = 81. / 256.;
            let expected = [
                [0., 0., 1., 1.], [0., 0., narrow, 1.], [1.-narrow, 0., 1., 1.],
                [0., 0.5, 1., 1.], [0.35, 0.15, 0.85, 0.65], [0., 0.6, 0.4, 1.],
                [-0.5, 0., 1.5, 1.], [0.6, 0., 1., 0.4],
            ];
            let values: &[f32] = bytemuck::cast_slice(&data);
            for (actual, wanted) in values.iter().zip(expected.into_iter().flatten()) {
                assert!((actual - wanted).abs() < 0.00001, "{actual} vs {wanted}");
            }
        });
    }

    #[test]
    fn frozen_video_drops_both_planes_and_waits_for_a_new_frame() {
        crate::engine::thumbnail::with_test_device(|device, _| {
            let frame = VideoFrameBuffer {
                width: 64, height: 64, uv_width: 32, uv_height: 32,
                format: VideoPixelFormat::Nv12, ..Default::default()
            };
            let (y, uv) = create_video_textures(device, &frame);
            let (y, uv) = (Arc::new(y), Arc::new(uv));
            let mut state = VideoSurfaceState {
                color: crate::engine::video::VideoColor::default().0,
                video_path: String::new(), still: false, video_width: 64, video_height: 64,
                pixel_format: VideoPixelFormat::Nv12,
                primary_texture: Some(y.clone()), uv_texture: Some(uv.clone()),
                tex_generation: 7, bind_group: None,
                uniform_buffer: device.create_buffer(&wgpu::BufferDescriptor {
                    label: None, size: 64, usage: wgpu::BufferUsages::UNIFORM,
                    mapped_at_creation: false,
                }),
                last_loop_fade: 1., last_loop_wrap_gen: 0, last_tuning_bits: [0; 14], smooth_cursor: [0.5, 0.5], dirty: true, has_frame: true,
            };
            assert!(state.release_frame());
            assert_eq!((Arc::strong_count(&y), Arc::strong_count(&uv)), (1, 1));
            assert!(!state.has_frame && !state.dirty);
            assert_eq!(state.tex_generation, 0);
            assert!(!state.release_frame());
        });
    }

    #[test]
    fn span_scene_and_swap_chain_fit_the_same_texture_limit() {
        assert_eq!(surface_extent(23040, 4320, 16384), (16384, 4320));
        assert_eq!(surface_extent(1080, 23040, 8192), (1080, 8192));
        assert_eq!(surface_extent(0, 0, 8192), (1, 1));
    }

    #[test]
    fn partial_monitor_resume_rebuilds_meshes_and_layers_without_global_pause() {
        let dir = std::env::temp_dir().join(format!("ow_gpu_scene_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let glb = dir.join("model.glb");
        let manifest = dir.join("layers.json");
        let image = dir.join("layer.png");
        let triangle = crate::engine::scene3d::tests::build_minimal_valid_glb([0.0; 3], 1.0);
        std::fs::write(&glb, triangle).unwrap();
        std::fs::write(&image, include_bytes!("../../assets/icon_32.png")).unwrap();
        std::fs::write(&manifest, r#"{"layers":[{"path":"layer.png","depth":0.5,"scale":1.1}]}"#).unwrap();
        crate::engine::thumbnail::with_test_device(|device, queue| {
            let format = wgpu::TextureFormat::Rgba8Unorm;
            let scene = Scene3DPipelines::new(device, queue, format);
            let layers = ParallaxPipelines::new(device, format);
            let model = GpuScene3DState::from_source(
                device, queue, &scene, Scene3DSource::GltfPath(glb.clone()), 320, 180,
            ).unwrap();
            let par = GpuParallaxSceneState::load(device, queue, &layers, &manifest).unwrap();
            let mut model = SurfaceContent::Scene3D(Box::new(model));
            let mut par = SurfaceContent::Parallax3D(Box::new(par));
            for size in [(320, 180), (180, 320), (640, 180)] {
                if let SurfaceContent::Scene3D(m) = &mut model { m.release_vram() }
                if let SurfaceContent::Parallax3D(p) = &mut par { p.release_vram() }
                for content in [&mut model, &mut par] {
                    content.restore_visible_scene(device, queue, Some(&scene), Some(&layers), size).unwrap();
                }
                assert!(matches!(&model, SurfaceContent::Scene3D(m) if m.has_meshes()));
                assert!(matches!(&par, SurfaceContent::Parallax3D(p) if p.has_layers()));
            }
        });
        for file in [glb, image, manifest] {
            std::fs::remove_file(file).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn focus_blur_and_oled_idle_state_machines_animate_and_wake_cleanly() {
        let mut fb = FocusBlurState::default();
        let (f0, anim0) = fb.step(false, true, 0.016);
        assert_eq!(f0, 0.0);
        assert!(!anim0);
        // Occupied desktop eases in smoothly over ~0.28s
        let (f1, anim1) = fb.step(true, true, 0.14);
        assert!(f1 > 0.45 && f1 < 0.55 && anim1);
        let (f2, anim2) = fb.step(true, true, 0.30);
        assert_eq!(f2, 1.0);
        assert!(!anim2);
        // Desktop cleared eases smoothly back to 0.0
        let (f3, anim3) = fb.step(false, true, 0.16);
        assert!(f3 > 0.40 && f3 < 0.60 && anim3);
        let (f4, anim4) = fb.step(false, true, 0.40);
        assert_eq!(f4, 0.0);
        assert!(!anim4);

        // OLED Idle Auto-Dim & Pure Black
        let cfg_black = crate::config::OledIdleConfig {
            enabled: true,
            timeout_mins: 5,
            action: crate::config::OledIdleAction::PureBlack,
        };
        let mut oled = OledIdleState::default();
        // Below 5-min timeout -> stays bright (0.0)
        assert_eq!(oled.step(299, cfg_black, 1.0), (0.0, false));
        // Past timeout -> fades smoothly to 1.0 over 2.5s
        let (mid, a_mid) = oled.step(300, cfg_black, 1.25);
        assert!((mid - 0.5).abs() < 0.02 && a_mid);
        let (full, a_full) = oled.step(305, cfg_black, 2.0);
        assert_eq!((full, a_full), (1.0, false));
        assert_eq!(oled_dim_amount(full, crate::config::OledIdleAction::PureBlack), 1.0);
        assert!((oled_dim_amount(full, crate::config::OledIdleAction::Dim) - 0.85).abs() < 1e-5);
        // Instant wake on activity (< timeout) snaps back to 0.0 within 0.2s
        let (woke, a_woke) = oled.step(0, cfg_black, 0.25);
        assert_eq!((woke, a_woke), (0.0, false));
    }

    #[test]
    fn headless_wgpu_renders_mastering_live_fx_and_oled_pure_black() {
        crate::engine::thumbnail::with_test_device(|device, queue| {
            let format = wgpu::TextureFormat::Rgba8Unorm;
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("video_blit_test"),
                source: wgpu::ShaderSource::Wgsl(VIDEO_BLIT_WGSL.into()),
            });
            let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: None,
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });
            let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            let pipe = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: None,
                layout: Some(&pl),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview_mask: None,
                cache: None,
            });

            let src_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d { width: 16, height: 16, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let mut src_px = vec![0u8; 16 * 16 * 4];
            for (i, px) in src_px.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px[0] = ((i % 16) * 12 + 40) as u8;
                px[1] = 110;
                px[2] = 180;
                px[3] = 255;
            }
            queue.write_texture(
                src_tex.as_image_copy(),
                &src_px,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(64), rows_per_image: Some(16) },
                wgpu::Extent3d { width: 16, height: 16, depth_or_array_layers: 1 },
            );
            let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            });
            let ubuf = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: std::mem::size_of::<VideoUniforms>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let sv = src_tex.create_view(&Default::default());
            let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &bgl,
                entries: &[
                    wgpu::BindGroupEntry { binding: 0, resource: ubuf.as_entire_binding() },
                    wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&sv) },
                    wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&sv) },
                    wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&sampler) },
                ],
            });
            let dst = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d { width: 16, height: 16, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let dv = dst.create_view(&Default::default());
            let readback = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 256 * 16,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });

            // 1. Test Debanding + CAS + Anime Clean-Sharp + all 4 Static Live FX modes render cleanly
            for fx in crate::config::StillMotionFx::ALL {
                let vu = VideoUniforms {
                    screen_size: [16.0, 16.0],
                    video_size: [16.0, 16.0],
                    mastering: [1.0, 0.75, 1.0, 0.0],
                    fx_params: [fx.shader_code(), 1.5, 0.4, 0.6],
                    ..Default::default()
                };
                queue.write_buffer(&ubuf, 0, bytemuck::bytes_of(&vu));
                let mut enc = device.create_command_encoder(&Default::default());
                {
                    let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                            view: &dv, resolve_target: None, depth_slice: None,
                            ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                        })],
                        ..Default::default()
                    });
                    pass.set_pipeline(&pipe);
                    pass.set_bind_group(0, &bg, &[]);
                    pass.draw(0..3, 0..1);
                }
                let px = crate::engine::thumbnail::readback_texture_rgba(device, queue, enc, &dst, &readback, 64, 256).unwrap();
                assert!(px[0] > 0 || px[1] > 0 || px[2] > 0, "Expected non-black output for {fx:?}");
            }

            // 2. Test OLED Pure Black (#000000) zeroes every RGB channel exactly
            let vu_black = VideoUniforms {
                screen_size: [16.0, 16.0],
                video_size: [16.0, 16.0],
                mastering: [0.0, 0.0, 0.0, 1.0],
                ..Default::default()
            };
            queue.write_buffer(&ubuf, 0, bytemuck::bytes_of(&vu_black));
            let mut enc = device.create_command_encoder(&Default::default());
            {
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &dv, resolve_target: None, depth_slice: None,
                        ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::WHITE), store: wgpu::StoreOp::Store },
                    })],
                    ..Default::default()
                });
                pass.set_pipeline(&pipe);
                pass.set_bind_group(0, &bg, &[]);
                pass.draw(0..3, 0..1);
            }
            let px = crate::engine::thumbnail::readback_texture_rgba(device, queue, enc, &dst, &readback, 64, 256).unwrap();
            assert_eq!(&px[0..4], &[0, 0, 0, 255], "OLED Pure Black must output exact #000000");
        });
    }

    #[test]
    fn oled_idle_state_reaches_pure_black_pause_threshold_and_wakes_instantly() {
        let mut oled = OledIdleState::default();
        let cfg_black = crate::config::OledIdleConfig {
            enabled: true,
            timeout_mins: 5,
            action: crate::config::OledIdleAction::PureBlack,
        };
        let cfg_dim = crate::config::OledIdleConfig {
            enabled: true,
            timeout_mins: 5,
            action: crate::config::OledIdleAction::Dim,
        };

        // Before 5 minutes (300s) idle, dim remains 0.0.
        let (f0, _) = oled.step(120, cfg_black, 0.25);
        assert_eq!(oled_dim_amount(f0, cfg_black.action), 0.0);

        // Once idle >= 300s, stepping to completion reaches >= 0.999 Pure Black (and 0.85 Dim -> 15% luminance).
        let mut fade = 0.0;
        for _ in 0..40 {
            let (f, _) = oled.step(301, cfg_black, 0.25);
            fade = f;
        }
        assert!(
            oled_dim_amount(fade, cfg_black.action) >= 0.999,
            "PureBlack must reach >= 0.999 threshold for 0% GPU pause"
        );
        assert!(
            (oled_dim_amount(fade, cfg_dim.action) - 0.85).abs() < 1e-5,
            "OLED Dim must reach 85% dimming (15% luminance)"
        );

        // User input resets idle to 0s and wakes immediately.
        let (woke, _) = oled.step(0, cfg_black, 0.25);
        assert_eq!(woke, 0.0);
    }
}
