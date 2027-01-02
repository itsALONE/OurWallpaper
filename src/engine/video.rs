use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use super::hover_preview::{HOVER_PREVIEW_H, HOVER_PREVIEW_W, Planes, scale_planes_to_preview_rgba};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice3;
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample, IMFSourceReader,
    MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_PD_DURATION,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_D3D_MANAGER, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateSourceReaderFromURL,
    MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFVideoFormat_NV12,
    MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::{VT_I8, VT_UI8};
use windows::core::{GUID, HSTRING, Interface};

const WGPU_ROW_ALIGN: usize = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
/// `SYNCHRONIZE | TIMER_MODIFY_STATE` (sufficient for `CreateWaitableTimerExW` + `SetWaitableTimer`).
const TIMER_ACCESS_MASK: u32 = 0x0010_0002;

#[inline]
fn align_up_256(n: usize) -> usize {
    n.div_ceil(WGPU_ROW_ALIGN) * WGPU_ROW_ALIGN
}

/// Reusable Windows high-resolution waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`)
/// that delivers sub-millisecond sleep accuracy on Windows 10/11 without altering global OS timer ticks.
pub struct HighResSleeper {
    timer: Option<HANDLE>,
}

impl HighResSleeper {
    pub fn new() -> Self {
        let timer = unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ACCESS_MASK,
            )
            .ok()
        };
        Self { timer }
    }

    pub fn sleep(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        if duration < Duration::from_micros(300) {
            let end = Instant::now() + duration;
            while Instant::now() < end {
                std::hint::spin_loop();
            }
            return;
        }
        if let Some(handle) = self.timer {
            // Negative relative time in 100-nanosecond intervals.
            let ticks_100ns = (duration.as_nanos() / 100).max(1) as i64;
            let due_time: i64 = -ticks_100ns;
            unsafe {
                if SetWaitableTimer(handle, &due_time, 0, None, None, false).is_ok() {
                    let _ = WaitForSingleObject(handle, INFINITE);
                    return;
                }
            }
        }
        std::thread::sleep(duration);
    }
}

impl Default for HighResSleeper {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for HighResSleeper {
    fn drop(&mut self) {
        if let Some(handle) = self.timer.take() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoPixelFormat {
    #[default]
    Bgra,
    Nv12,
}

impl VideoPixelFormat {
    pub fn uniform_code(self) -> u32 {
        match self {
            Self::Bgra => 0,
            Self::Nv12 => 1,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Bgra => "RGB32/BGRA",
            Self::Nv12 => "NV12",
        }
    }
}

/// MFVideoTransferMatrix and MFNominalRange describe the negotiated NV12 bytes.
/// Store luma offset (code values), gain and four signed chroma gains once.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoColor(pub [[f32; 4]; 2]);

impl Default for VideoColor {
    fn default() -> Self { Self::from_mf(0, 0) }
}

impl VideoColor {
    fn negotiated(media: &IMFMediaType) -> Self {
        unsafe {
            Self::from_mf(media.GetUINT32(&MF_MT_YUV_MATRIX).unwrap_or_default(),
                          media.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap_or_default())
        }
    }

    fn from_mf(matrix: u32, range: u32) -> Self {
        let (kr, kb) = match matrix {
            2 => (0.299, 0.114),     // BT.601
            3 => (0.212, 0.087),     // SMPTE 240M
            4 | 5 => (0.2627, 0.0593), // BT.2020
            _ => (0.2126, 0.0722),   // BT.709 or unknown
        };
        let (black, y_span, c_span) = match range {
            1 => (0., 255., 255.),
            3 => (48., 160., 160.),
            4 => (64., 63., 63.),
            _ => (16., 219., 224.),
        };
        let kg = 1. - kr - kb;
        let rv = 2. * (1. - kr) * 255. / c_span;
        let bu = 2. * (1. - kb) * 255. / c_span;
        Self([[black, 255. / y_span, 0., 0.], [rv, -bu * kb / kg, -rv * kr / kg, bu]])
    }

    #[inline]
    pub fn rgb(self, y: i32, u: i32, v: i32) -> [u8; 3] {
        let [[black, gain, ..], [rv, gu, gv, bu]] = self.0;
        let y = (y as f32 - black) * gain;
        let (u, v) = ((u - 128) as f32, (v - 128) as f32);
        // Rust float-to-u8 casts saturate at both ends.
        [y + rv * v, y + gu * u + gv * v, y + bu * u].map(|n| (n + 0.5) as u8)
    }
}

/// Pre-allocated, 256-byte row-aligned frame plane container swapped directly between the
/// Media Foundation worker thread and the GPU upload thread with zero per-frame heap allocations.
pub struct VideoFrameBuffer {
    pub(crate) upload: Option<PlaneUpload>,
    /// Set to ask for a small RGBA copy for Studio along with the planes.
    pub(crate) preview: Option<Vec<u8>>,
    pub color: VideoColor,
    pub width: u32,
    pub height: u32,
    pub format: VideoPixelFormat,
    /// For `Nv12`: `Y` plane (`R8Unorm`, `primary_stride * height`).
    /// For `Bgra`: packed `BGRA` image (`Bgra8Unorm`, `primary_stride * height`).
    pub primary: Vec<u8>,
    pub primary_stride: u32,
    /// For `Nv12`: interleaved `UV` plane (`Rg8Unorm`, `uv_stride * uv_height`). Unused for `Bgra`.
    pub uv: Vec<u8>,
    pub uv_width: u32,
    pub uv_height: u32,
    pub uv_stride: u32,
    /// Presentation timestamp in 100ns ticks (Media Foundation clock).
    pub pts_100ns: i64,
    /// Legacy luminance multiplier (`1.0` during real GPU loop crossfade).
    pub loop_fade: f32,
    /// Monotonically incremented each time the video wraps from loop end back to loop start,
    /// triggering a seamless GPU tail-to-start crossfade in `Renderer` with zero jump cut.
    pub loop_wrap_gen: u64,
    /// Effective trimmed loop duration in milliseconds (used to bound loop crossfade duration safely).
    pub loop_span_ms: u32,
    pub seq: u64,
}

impl Default for VideoFrameBuffer {
    fn default() -> Self {
        Self {
            upload: None,
            preview: None,
            color: VideoColor::default(),
            width: 0,
            height: 0,
            format: VideoPixelFormat::Bgra,
            primary: Vec::new(),
            primary_stride: 0,
            uv: Vec::new(),
            uv_width: 0,
            uv_height: 0,
            uv_stride: 0,
            pts_100ns: 0,
            loop_fade: 1.0,
            loop_wrap_gen: 0,
            loop_span_ms: 0,
            seq: 0,
        }
    }
}

// Both slots cycle mapped -> submitted -> mapping -> mapped. Only the worker
// writes mapped memory. Callbacks never own a device, decoder or frame.
pub(crate) struct PlaneUpload {
    buffer: wgpu::Buffer,
    state: Arc<std::sync::atomic::AtomicU8>,
}

impl PlaneUpload {
    const MAPPED: u8 = 0;
    const PENDING: u8 = 1;
    const FAILED: u8 = 2;

    #[cfg(test)]
    pub(crate) fn identity(&self) -> wgpu::Buffer { self.buffer.clone() }

    pub fn submit(&self, device: &wgpu::Device, queue: &wgpu::Queue,
                  y: &wgpu::Texture, uv: &wgpu::Texture, frame: &VideoFrameBuffer) {
        self.buffer.unmap();
        let mut encoder = device.create_command_encoder(&Default::default());
        let uv_offset = u64::from(frame.primary_stride) * u64::from(frame.height);
        for (texture, offset, stride) in [(y, 0, frame.primary_stride), (uv, uv_offset, frame.uv_stride)] {
            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset, bytes_per_row: Some(stride), rows_per_image: None,
                    },
                },
                texture.as_image_copy(), texture.size(),
            );
        }
        queue.submit([encoder.finish()]);
        self.state.store(Self::PENDING, Ordering::Release);
        let state = self.state.clone();
        self.buffer.map_async(wgpu::MapMode::Write, .., move |result| {
            state.store(if result.is_ok() { Self::MAPPED } else { Self::FAILED }, Ordering::Release);
        });
    }
}

impl VideoFrameBuffer {
    fn prepare_upload(&mut self, gpu: Option<&PlaybackGpu>, opened: &OpenedReader) -> bool {
        let Some(gpu) = gpu.filter(|_| opened.pixel_format == VideoPixelFormat::Nv12) else {
            self.upload = None;
            return true;
        };
        let stride = align_up_256(opened.width as usize) as u64;
        let size = stride * (u64::from(opened.height) + u64::from(opened.height.div_ceil(2)));
        if size == 0 || size > gpu.device.limits().max_buffer_size {
            self.upload = None;
            return true;
        }
        if let Some(slot) = &self.upload {
            if slot.state.load(Ordering::Acquire) == PlaneUpload::PENDING {
                let _ = gpu.device.poll(wgpu::PollType::Poll);
            }
            match slot.state.load(Ordering::Acquire) {
                PlaneUpload::PENDING => return false,
                PlaneUpload::FAILED => {
                    // A failed map must never wedge the decoder or expose unmapped memory.
                    self.upload = None;
                    return true;
                }
                _ => {}
            }
            if slot.buffer.size() == size { return true; }
        }
        self.primary = Vec::new();
        self.uv = Vec::new();
        self.upload = Some(PlaneUpload {
            buffer: gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("NV12 upload"),
                size,
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            }),
            state: Arc::new(std::sync::atomic::AtomicU8::new(PlaneUpload::MAPPED)),
        });
        true
    }

    /// Release all heap-allocated frame plane buffers immediately (used when pausing for games
    /// or battery so 4K NV12/BGRA CPU buffers return ~12–33 MB each to the OS immediately).
    pub fn clear_and_shrink(&mut self) {
        self.upload = None;
        self.preview = None;
        self.width = 0;
        self.height = 0;
        self.primary = Vec::new();
        self.primary_stride = 0;
        self.uv = Vec::new();
        self.uv_width = 0;
        self.uv_height = 0;
        self.uv_stride = 0;
    }
}

/// Convert normalized trim bounds (`start_pct`, `end_pct`) and total duration (`100ns` ticks)
/// into concrete `(start_100ns, end_100ns)` seek/cut timestamps.
pub fn compute_trim_window_100ns(duration_100ns: i64, start_pct: f32, end_pct: f32) -> (i64, i64) {
    if duration_100ns <= 0 {
        return (0, 0);
    }
    let (s, e) = crate::config::sanitize_trim_bounds(start_pct, end_pct);
    let dur = duration_100ns as f64;
    let start_ticks = ((dur * s as f64).round() as i64).clamp(0, duration_100ns.saturating_sub(1));
    let end_ticks = ((dur * e as f64).round() as i64).clamp(start_ticks + 1, duration_100ns);
    (start_ticks, end_ticks)
}

/// Bound a requested GPU loop crossfade duration (`0` / `500` / `1000` / `2000` ms) to at most
/// 45% of the trimmed loop length so short clips always finish blending cleanly before the next wrap.
pub fn clamp_loop_crossfade_ms(requested_ms: u64, loop_span_ms: u32) -> u64 {
    if requested_ms == 0 {
        return 0;
    }
    if loop_span_ms == 0 {
        return requested_ms.min(2000);
    }
    let max_safe = ((loop_span_ms as u64) * 45) / 100;
    if max_safe < 150 {
        return 0;
    }
    requested_ms.min(max_safe).min(2000)
}

/// Smooth luminance crossfade multiplier across the first/final `0.35s` of a trimmed loop segment
/// so non-seamless clips wrap cleanly without jarring jumps when `smooth_loop` is enabled.
#[cfg(test)]
pub fn compute_smooth_loop_fade(
    pts_100ns: i64,
    start_100ns: i64,
    end_100ns: i64,
    smooth_loop: bool,
) -> f32 {
    if !smooth_loop || end_100ns <= start_100ns {
        return 1.0;
    }
    let span = end_100ns - start_100ns;
    // 0.35s fade window capped to 25% of the trimmed clip length so short clips stay bright in the middle.
    let fade_window = 3_500_000i64.min(span / 4);
    if fade_window <= 0 {
        return 1.0;
    }
    let from_start = pts_100ns.saturating_sub(start_100ns).max(0);
    let to_end = end_100ns.saturating_sub(pts_100ns).max(0);
    let edge_dist = from_start.min(to_end);
    if edge_dist >= fade_window {
        return 1.0;
    }
    let t = (edge_dist as f32 / fade_window as f32).clamp(0.0, 1.0);
    // Smoothstep S-curve dipping smoothly to 0.14 right at the seam instead of a harsh full-black flash.
    let s = t * t * (3.0 - 2.0 * t);
    0.14 + 0.86 * s
}

/// Wall-clock PTS synchronizer that anchors playback to `playback_start + (sample_pts / speed)`,
/// sleeps only for remaining slack, supports smooth live playback speed (`0.25x..=2.00x`),
/// and drops stale intermediate frames if decode lags by `> 1.5` effective frame intervals.
pub struct PtsPacer {
    playback_start: Instant,
    base_pts_100ns: Option<i64>,
    last_published_wall_offset: Duration,
    last_effective_pts_100ns: i64,
    last_present_instant: Option<Instant>,
    loop_floor_instant: Option<Instant>,
    frame_duration: Duration,
    speed: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacerAction {
    Present {
        target_instant: Instant,
        effective_pts_100ns: i64,
        wall_offset: Duration,
    },
    DropStale {
        effective_pts_100ns: i64,
    },
}

impl PtsPacer {
    pub fn new(frame_duration: Duration, now: Instant) -> Self {
        Self {
            playback_start: now,
            base_pts_100ns: None,
            last_published_wall_offset: Duration::ZERO,
            last_effective_pts_100ns: 0,
            last_present_instant: None,
            loop_floor_instant: None,
            frame_duration: frame_duration.max(Duration::from_millis(2)),
            speed: 1.0,
        }
    }

    pub fn set_frame_duration(&mut self, frame_duration: Duration) {
        self.frame_duration = frame_duration.max(Duration::from_millis(2));
    }

    /// Smoothly adjust live playback speed (`0.25..=2.00`), re-anchoring `playback_start` to `now`
    /// so speed changes take effect immediately without jumping forward/backward or dropping frames.
    pub fn set_speed(&mut self, speed: f64, now: Instant) {
        let clamped = if speed.is_finite() {
            speed.clamp(0.25, 2.0)
        } else {
            1.0
        };
        if (clamped - self.speed).abs() < 0.001 {
            return;
        }
        self.speed = clamped;
        if self.base_pts_100ns.is_some() {
            self.base_pts_100ns = Some(self.last_effective_pts_100ns);
            self.playback_start = now;
            self.last_published_wall_offset = Duration::ZERO;
        }
    }

    pub fn reset_for_loop(&mut self, now: Instant) {
        // Hold the final frame of the previous loop for one full effective frame interval
        // (`frame_duration / speed`) so loop wrap-around never cuts the last frame short at 0.25x..2.0x.
        let eff_frame = Duration::from_secs_f64(
            (self.frame_duration.as_secs_f64() / self.speed).max(0.002),
        );
        let floor = self
            .last_present_instant
            .map(|prev| prev + eff_frame)
            .filter(|&f| f > now && f <= now + Duration::from_secs(1));
        self.loop_floor_instant = floor;
        self.playback_start = floor.unwrap_or(now);
        self.base_pts_100ns = None;
        self.last_published_wall_offset = Duration::ZERO;
        self.last_effective_pts_100ns = 0;
    }

    #[allow(dead_code)]
    pub fn on_resume(&mut self, now: Instant) {
        self.loop_floor_instant = None;
        if self.base_pts_100ns.is_some() {
            self.playback_start = now
                .checked_sub(self.last_published_wall_offset)
                .unwrap_or(now);
        }
    }

    pub fn on_presented(&mut self, wall_offset: Duration) {
        self.last_published_wall_offset = wall_offset;
        self.last_present_instant = self.playback_start.checked_add(wall_offset);
    }

    pub fn evaluate(
        &mut self,
        raw_pts_100ns: i64,
        now: Instant,
        has_published_first: bool,
    ) -> PacerAction {
        let frame_100ns = (self.frame_duration.as_nanos() / 100).max(1) as i64;
        // A broken timestamp can jump hours ahead. Preserve low-FPS material
        // and VFR gaps, but don't put the decoder to sleep for a corrupt epoch.
        if self.base_pts_100ns.is_some()
            && raw_pts_100ns.saturating_sub(self.last_effective_pts_100ns)
                > frame_100ns.saturating_mul(120).max(300_000_000)
        {
            self.base_pts_100ns = None;
            self.loop_floor_instant = None;
        }
        let effective_pts_100ns = match self.base_pts_100ns {
            None => {
                self.base_pts_100ns = Some(raw_pts_100ns);
                self.last_effective_pts_100ns = raw_pts_100ns;
                let anchor = self
                    .loop_floor_instant
                    .take()
                    .map(|f| f.max(now))
                    .unwrap_or(now);
                self.playback_start = anchor;
                raw_pts_100ns
            }
            // A recovering container clock may still trail the synthetic timestamps.
            Some(_) if raw_pts_100ns <= self.last_effective_pts_100ns => {
                self.last_effective_pts_100ns.saturating_add(frame_100ns)
            }
            Some(_) => raw_pts_100ns,
        };
        self.last_effective_pts_100ns = effective_pts_100ns;

        let base = self.base_pts_100ns.unwrap_or(effective_pts_100ns);
        let rel_secs = (effective_pts_100ns.saturating_sub(base).max(0) as f64) / 10_000_000.0;
        // Clamp extreme corrupt container timestamps so `Instant::checked_add` never overflows or panics.
        let safe_secs = if rel_secs.is_finite() {
            (rel_secs / self.speed).clamp(0.0, 86_400.0 * 30.0)
        } else {
            0.0
        };
        let wall_offset = Duration::from_secs_f64(safe_secs);
        let target_instant = self
            .playback_start
            .checked_add(wall_offset)
            .unwrap_or(now);

        // If the process slept / suspended for > 2 seconds, re-anchor cleanly rather than burst-dropping.
        if target_instant
            .checked_add(Duration::from_secs(2))
            .is_some_and(|limit| now > limit)
        {
            self.playback_start = now.checked_sub(wall_offset).unwrap_or(now);
            return PacerAction::Present {
                target_instant: now,
                effective_pts_100ns,
                wall_offset,
            };
        }

        // Drop stale intermediate frames if decode fell behind wall clock by > 1.5 effective frame intervals.
        let effective_frame = Duration::from_secs_f64(
            (self.frame_duration.as_secs_f64() / self.speed).max(0.002),
        );
        let drop_threshold = effective_frame.mul_f64(1.5);
        if has_published_first
            && target_instant
                .checked_add(drop_threshold)
                .is_some_and(|limit| now > limit)
        {
            return PacerAction::DropStale {
                effective_pts_100ns,
            };
        }

        PacerAction::Present {
            target_instant,
            effective_pts_100ns,
            wall_offset,
        }
    }
}

// Publish both fixed-point fractions in one atomic word. Reading two
// separate bounds and then a generation could permanently miss a new seek.
fn pack_trim(start: f32, end: f32) -> u32 {
    let (start, end) = crate::config::sanitize_trim_bounds(start, end);
    let quantize = |fraction: f32| (fraction * 10_000.).round() as u32;
    (quantize(start) << 16) | quantize(end)
}

fn unpack_trim(bounds: u32) -> (f32, f32) {
    ((bounds >> 16) as f32 / 10_000., (bounds & 0xffff) as f32 / 10_000.)
}

fn reached_trim_end(timestamp: i64, end: i64, duration: i64) -> bool {
    // Unknown durations and full-length clips loop on the decoder's EOS flag.
    end > 0 && end < duration && timestamp >= end
}

fn skip_seek_preroll(timestamp: i64, target: i64, frame_ticks: i64) -> bool {
    target > 0 && timestamp.saturating_add(frame_ticks) < target
}

#[derive(Clone)]
pub struct PlaybackGpu {
    pub device: wgpu::Device,
    pub adapter: (u32, u32),
}

struct SharedVideoState {
    gpu: Option<PlaybackGpu>,
    latest_frame: Mutex<VideoFrameBuffer>,
    last_error: Mutex<Option<String>>,
    decoder_label: Mutex<String>,
    dropped_frames: AtomicU64,
    /// Fixed-point live playback speed (`speed * 1000`, e.g. `1000` = `1.00x`, range `250..=2000`).
    speed_x1000: AtomicU32,
    speed_gen: AtomicU32,
    trim_bounds: AtomicU32,
    smooth_loop: AtomicBool,
    paused: AtomicBool,
    /// Set to `true` once the worker has completely dropped its Media Foundation `IMFSourceReader`,
    /// D3D11 DXGI device manager, OS file handle, and CPU frame buffers while paused.
    reader_unloaded: AtomicBool,
    stop: AtomicBool,
    wake_mutex: Mutex<()>,
    wake_cvar: Condvar,
}

/// Hardware-accelerated native Windows Media Foundation video decoder running on a background thread.
/// Prefers native `MFVideoFormat_NV12` via `IMFDXGIDeviceManager` for true hardware DXVA decode
/// and zero-overhead GPU YUV->RGB conversion (62.5% less PCIe bandwidth for 2K/4K 60fps),
/// dropping its reader and CPU buffers completely whenever paused (`0% CPU`, `0 MB/s Disk`).
pub struct VideoDecoder {
    pub path: String,
    shared: Arc<SharedVideoState>,
    handle: Option<JoinHandle<()>>,
}

impl VideoDecoder {
    pub fn start(path: String) -> Self {
        Self::start_with_options_paused(path, 1.0, 0.0, 1.0, false, false)
    }

    pub fn start_with_speed(path: String, speed: f32) -> Self {
        Self::start_with_options_paused(path, speed, 0.0, 1.0, false, false)
    }

    #[allow(dead_code)]
    pub fn start_with_options(
        path: String,
        speed: f32,
        trim_start_pct: f32,
        trim_end_pct: f32,
        smooth_loop: bool,
    ) -> Self {
        Self::start_with_options_paused(
            path,
            speed,
            trim_start_pct,
            trim_end_pct,
            smooth_loop,
            false,
        )
    }

    pub fn start_with_options_paused(
        path: String,
        speed: f32,
        trim_start_pct: f32,
        trim_end_pct: f32,
        smooth_loop: bool,
        initially_paused: bool,
    ) -> Self {
        Self::start_playback(path, speed, trim_start_pct, trim_end_pct, smooth_loop, initially_paused, None)
    }

    pub fn start_playback(
        path: String,
        speed: f32,
        trim_start_pct: f32,
        trim_end_pct: f32,
        smooth_loop: bool,
        initially_paused: bool,
        gpu: Option<PlaybackGpu>,
    ) -> Self {
        let safe_speed = if speed.is_finite() {
            speed.clamp(0.25, 2.0)
        } else {
            1.0
        };
        let clamped_x1000 = ((safe_speed * 1000.0).round() as u32).clamp(250, 2000);
        let shared = Arc::new(SharedVideoState {
            gpu,
            latest_frame: Mutex::new(VideoFrameBuffer::default()),
            last_error: Mutex::new(None),
            decoder_label: Mutex::new(String::new()),
            dropped_frames: AtomicU64::new(0),
            speed_x1000: AtomicU32::new(clamped_x1000),
            speed_gen: AtomicU32::new(0),
            trim_bounds: AtomicU32::new(pack_trim(trim_start_pct, trim_end_pct)),
            smooth_loop: AtomicBool::new(smooth_loop),
            paused: AtomicBool::new(initially_paused),
            reader_unloaded: AtomicBool::new(initially_paused),
            stop: AtomicBool::new(false),
            wake_mutex: Mutex::new(()),
            wake_cvar: Condvar::new(),
        });

        let thread_shared = Arc::clone(&shared);
        let thread_path = path.clone();

        let handle = std::thread::Builder::new()
            .name("ourwallpaper-video".to_string())
            .spawn(move || {
                video_worker_loop(&thread_path, &thread_shared);
            })
            .ok();

        Self {
            path,
            shared,
            handle,
        }
    }

    pub fn set_trim_and_loop(&self, trim_start_pct: f32, trim_end_pct: f32, smooth_loop: bool) {
        self.shared.smooth_loop.store(smooth_loop, Ordering::Relaxed);
        self.shared.trim_bounds.store(pack_trim(trim_start_pct, trim_end_pct), Ordering::Release);
    }

    pub fn set_playback_speed(&self, speed: f32) {
        let safe_speed = if speed.is_finite() {
            speed.clamp(0.25, 2.0)
        } else {
            1.0
        };
        let clamped_x1000 = ((safe_speed * 1000.0).round() as u32).clamp(250, 2000);
        let prev = self.shared.speed_x1000.swap(clamped_x1000, Ordering::SeqCst);
        if prev != clamped_x1000 {
            self.shared.speed_gen.fetch_add(1, Ordering::SeqCst);
            let _g = self.shared.wake_mutex.lock();
            self.shared.wake_cvar.notify_all();
        }
    }

    pub fn is_paused(&self) -> bool {
        self.shared.paused.load(Ordering::Acquire)
    }

    pub fn set_paused(&self, paused: bool) {
        // Per-monitor visibility is evaluated every frame, transitions are rare.
        if paused == self.is_paused() {
            return;
        }
        let _guard = self
            .shared
            .wake_mutex
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = self.shared.paused.swap(paused, Ordering::SeqCst);
        if prev != paused {
            self.shared.wake_cvar.notify_all();
        }
    }

    /// Returns `true` when the decoder worker has completely unloaded its Media Foundation
    /// `IMFSourceReader`, D3D11 DXGI manager, OS file handle, and CPU frame buffers while paused.
    pub fn is_reader_unloaded(&self) -> bool {
        self.shared.reader_unloaded.load(Ordering::Acquire)
    }

    /// Wait up to `timeout` for a paused decoder to finish unloading its reader & OS file handle.
    pub fn wait_until_unloaded(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !self.is_reader_unloaded() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        true
    }

    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error.lock().ok().and_then(|g| g.clone())
    }

    pub fn decoder_label(&self) -> String {
        self.shared
            .decoder_label
            .lock()
            .ok()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn dropped_frames(&self) -> u64 {
        self.shared.dropped_frames.load(Ordering::Relaxed)
    }

    pub fn uses_device(&self, gpu: &PlaybackGpu) -> bool {
        self.shared.gpu.as_ref().is_some_and(|g| g.device == gpu.device)
    }

    // Only the worker's next frame and this mailbox own storage. The render
    // thread submits the planes by reference and never retains a third frame.
    pub fn visit_newer(&self, last: &mut u64, upload: impl FnOnce(&VideoFrameBuffer)) -> bool {
        let Ok(frame) = self.shared.latest_frame.lock() else { return false };
        if frame.seq <= *last || frame.width == 0 || frame.height == 0 {
            return false;
        }
        upload(&frame);
        *last = frame.seq;
        true
    }

    /// Zero-copy swap of the newest decoded frame into caller's reusable `VideoFrameBuffer`
    /// if a newer frame (`seq > *last_seen_seq`) has arrived.
    pub fn take_if_newer(&self, last_seen_seq: &mut u64, out: &mut VideoFrameBuffer) -> bool {
        let Ok(mut guard) = self.shared.latest_frame.lock() else {
            return false;
        };
        if guard.seq > *last_seen_seq && guard.width > 0 && guard.height > 0 {
            *last_seen_seq = guard.seq;
            std::mem::swap(&mut *guard, out);
            true
        } else {
            false
        }
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        {
            let _g = self
                .shared
                .wake_mutex
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.shared.stop.store(true, Ordering::SeqCst);
            self.shared.paused.store(false, Ordering::SeqCst);
            self.shared.wake_cvar.notify_all();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct ComMfGuard {
    com_ok: bool,
    mf_ok: bool,
}

impl ComMfGuard {
    fn init() -> Result<Self> {
        unsafe {
            let com_hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let com_ok = com_hr.is_ok();
            if let Err(err) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
                if com_ok {
                    CoUninitialize();
                }
                return Err(err).context("Media Foundation MFStartup failed");
            }
            Ok(Self {
                com_ok,
                mf_ok: true,
            })
        }
    }
}

impl Drop for ComMfGuard {
    fn drop(&mut self) {
        unsafe {
            if self.mf_ok {
                let _ = MFShutdown();
            }
            if self.com_ok {
                CoUninitialize();
            }
        }
    }
}

/// Lightweight D3D11 video-enabled device + `IMFDXGIDeviceManager` bound to Media Foundation via
/// `MF_SOURCE_READER_D3D_MANAGER`. Actual acceleration depends on the codec and driver.
struct D3D11VideoContext {
    device: ID3D11Device,
    manager: IMFDXGIDeviceManager,
}

impl Drop for D3D11VideoContext {
    fn drop(&mut self) {
        unsafe {
            // An unrelated reader may be using the same device. Do not reset
            // its immediate context when releasing our own Media Foundation pool.
            if let Ok(dxgi3) = self.device.cast::<IDXGIDevice3>() {
                dxgi3.Trim();
            }
        }
    }
}

type VideoAdapter = Option<(u32, u32)>;

// Recreating a D3D11 device on every lock/unlock accumulates driver handles.
// Cache at most one healthy, multithread-protected device, never an MF reader,
// manager or sample. A changed power preference or removed GPU retires it.
fn video_device(adapter_id: VideoAdapter) -> Option<ID3D11Device> {
    static DEVICE: Mutex<Option<(VideoAdapter, ID3D11Device)>> = Mutex::new(None);
    let mut cached = DEVICE.lock().ok()?;
    if let Some((id, device)) = cached.as_ref()
        && *id == adapter_id && unsafe { device.GetDeviceRemovedReason() }.is_ok()
    {
        return Some(device.clone());
    }
    *cached = None;
    let device = new_video_device(adapter_id)?;
    *cached = Some((adapter_id, device.clone()));
    Some(device)
}

fn new_video_device(adapter_id: VideoAdapter) -> Option<ID3D11Device> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIAdapter};
    unsafe {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        // Keep decode and presentation on the same GPU on hybrid systems.
        let adapter: Option<IDXGIAdapter> = if let Some(id) = adapter_id {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let mut index = 0;
            loop {
                let candidate = factory.EnumAdapters1(index).ok()?;
                let desc = candidate.GetDesc1().ok()?;
                if (desc.VendorId, desc.DeviceId) == id {
                    break Some(candidate.cast().ok()?);
                }
                index += 1;
            }
        } else { None };
        D3D11CreateDevice(
            adapter.as_ref(),
            if adapter.is_some() { windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN }
            else { D3D_DRIVER_TYPE_HARDWARE },
            windows::Win32::Foundation::HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .ok()?;
        let device = device?;
        let mt = device.cast::<ID3D11Multithread>().ok()?;
        let _ = mt.SetMultithreadProtected(true);
        Some(device)
    }
}

fn create_d3d11_video_context(adapter_id: VideoAdapter) -> Option<D3D11VideoContext> {
    let device = video_device(adapter_id)?;
    unsafe {
        let mut reset_token: u32 = 0;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut manager).ok()?;
        let manager = manager?;
        manager.ResetDevice(&device, reset_token).ok()?;
        Some(D3D11VideoContext { device, manager })
    }
}

struct OpenedReader {
    color: VideoColor,
    reader: IMFSourceReader,
    /// Kept alive strictly for the lifetime of `reader` so DXVA surfaces stay valid and are freed
    /// the instant `OpenedReader` is dropped during gaming/battery pause!
    _dxgi_ctx: Option<D3D11VideoContext>,
    /// Visible display width/height (cropped via `MF_MT_MINIMUM_DISPLAY_APERTURE` to hide 16px macroblock padding).
    width: u32,
    height: u32,
    /// Decoded macroblock surface height used to locate the exact NV12 UV plane offset (`src_stride * surface_height`).
    surface_height: u32,
    stride: i32,
    pixel_format: VideoPixelFormat,
    frame_duration: Duration,
    duration_100ns: i64,
    mode_label: &'static str,
}

fn sleep_until_or_interrupt(
    sleeper: &HighResSleeper,
    target: Instant,
    shared: &SharedVideoState,
    speed_gen_snapshot: u32,
    trim_snapshot: u32,
) {
    loop {
        if shared.stop.load(Ordering::Relaxed)
            || shared.paused.load(Ordering::Relaxed)
            || shared.speed_gen.load(Ordering::Relaxed) != speed_gen_snapshot
            || shared.trim_bounds.load(Ordering::Acquire) != trim_snapshot
        {
            return;
        }
        let now = Instant::now();
        if now >= target {
            return;
        }
        let remaining = target.saturating_duration_since(now);
        sleeper.sleep(remaining.min(Duration::from_millis(25)));
    }
}

// A successful open is not evidence of a playable frame. Bound recovery
// attempts until the reader actually publishes a sample.
#[derive(Default)]
struct ReadRecovery {
    errors: u8,
    reopened: bool,
}
impl ReadRecovery {
    fn failed(&mut self) -> Result<bool> {
        self.errors = self.errors.saturating_add(1);
        if self.errors < 4 {
            return Ok(false);
        }
        if self.reopened {
            bail!("ReadSample repeatedly failed after reopening the video");
        }
        self.reopened = true;
        self.errors = 0;
        Ok(true)
    }
}

fn video_worker_loop(path: &str, shared: &SharedVideoState) {
    let sleeper = HighResSleeper::new();
    let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut mf_guard_opt: Option<ComMfGuard> = None;
    let mut opened_opt: Option<OpenedReader> = None;
    let mut work_buf = VideoFrameBuffer::default();
    let mut last_preview = None;
    let mut seq = 0u64;
    let mut loop_wrap_gen = 0u64;
    let mut pacer = PtsPacer::new(Duration::from_secs_f64(1.0 / 30.0), Instant::now());
    let mut resume_pts_100ns: i64 = 0;
    let mut has_logged_open = false;
    let mut allow_dxva = true;
    let mut first_sample = true;
    let adapter = shared.gpu.as_ref().map(|gpu| gpu.adapter);
    let mut consecutive_eos = 0u32;
    let mut consecutive_trim_wraps = 0u32;
    let mut recovery = ReadRecovery::default();
    let mut conversion_failures = 0u8;
    let mut seen_trim = shared.trim_bounds.load(Ordering::Acquire);
    let mut preroll_target = 0;

    while !shared.stop.load(Ordering::Relaxed) {
        // 1. Deep pause: immediately drop `IMFSourceReader`, DXVA surfaces, OS file handle,
        //    all 4K CPU frame buffers, AND `ComMfGuard` (`MFShutdown()`) so Media Foundation
        //    releases its internal MFT/work-queue/sample pools (~175+ MB!), then block with ZERO
        //    wakeups on `Condvar::wait` (`0% CPU`, `0 MB/s Disk`, minimal RAM) until resumed!
        if shared.paused.load(Ordering::Relaxed) {
            let had_reader = opened_opt.take().is_some();
            {
                work_buf.clear_and_shrink();
                if let Ok(mut slot) = shared.latest_frame.lock() {
                    slot.clear_and_shrink();
                }
            }
            let had_mf = mf_guard_opt.take().is_some();
            if had_reader || had_mf {
                log::debug!(
                    "Unloaded Media Foundation decoder, MFT pools & CPU buffers for pause ('{path}')"
                );
            }
            shared.reader_unloaded.store(true, Ordering::Release);

            let mut guard = shared
                .wake_mutex
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while shared.paused.load(Ordering::SeqCst) && !shared.stop.load(Ordering::SeqCst) {
                guard = shared
                    .wake_cvar
                    .wait(guard)
                    .unwrap_or_else(|e| e.into_inner());
            }
            continue;
        }

        // 2. Lazily initialize COM/MF and open (or reopen after pause) `IMFSourceReader`.
        if mf_guard_opt.is_none() {
            match ComMfGuard::init() {
                Ok(g) => mf_guard_opt = Some(g),
                Err(err) => {
                    set_video_error(shared, format!("Video engine init failed: {err}"));
                    shared.reader_unloaded.store(true, Ordering::Release);
                    return;
                }
            }
        }
        if opened_opt.is_none() {
            shared.reader_unloaded.store(false, Ordering::Release);
            let reopened = match open_reader(path, allow_dxva, adapter) {
                Ok(o) => o,
                Err(err) => {
                    set_video_error(
                        shared,
                        format!(
                            "Unable to decode video '{}': {err}. Install Windows VP9/AV1 Video Extensions from Microsoft Store or choose 1080p H.264.",
                            path
                        ),
                    );
                    shared.reader_unloaded.store(true, Ordering::Release);
                    return;
                }
            };

            let desc = format!("{} [{}]", reopened.pixel_format.label(), reopened.mode_label);
            if let Ok(mut lbl) = shared.decoder_label.lock() {
                *lbl = desc.clone();
            }
            if !has_logged_open {
                has_logged_open = true;
                log::info!(
                    "Media Foundation opened '{}': {}x{}, stride={}, fmt={}, target_fps={:.2}",
                    path,
                    reopened.width,
                    reopened.height,
                    reopened.stride,
                    desc,
                    1.0 / reopened.frame_duration.as_secs_f64().max(0.001)
                );
            }

            pacer = PtsPacer::new(reopened.frame_duration, Instant::now());
            pacer.set_speed(
                shared.speed_x1000.load(Ordering::Relaxed) as f64 / 1000.0,
                Instant::now(),
            );

            // Seek to saved resume position (clamped to current trim window) so resuming after a
            // game feels seamless instead of snapping back to 0:00.
            seen_trim = shared.trim_bounds.load(Ordering::Acquire);
            let (ts_pct, te_pct) = unpack_trim(seen_trim);
            let (ts_100ns, te_100ns) =
                compute_trim_window_100ns(reopened.duration_100ns, ts_pct, te_pct);
            let target_seek = if resume_pts_100ns > ts_100ns
                && (te_100ns <= ts_100ns || resume_pts_100ns < te_100ns.saturating_sub(2_000_000))
            {
                resume_pts_100ns
            } else {
                ts_100ns
            };
            // MF can seek to an earlier keyframe. Decode its pre-roll silently
            // so resuming a long GOP does not replay several seconds visibly.
            preroll_target = ts_100ns;
            if target_seek > 0 {
                let pos = make_i64_propvariant(target_seek);
                if unsafe { reopened.reader.SetCurrentPosition(&GUID::zeroed(), &pos) }.is_ok() {
                    preroll_target = target_seek;
                }
            }
            consecutive_eos = 0;
            consecutive_trim_wraps = 0;
            recovery = ReadRecovery::default();
            first_sample = true;
            opened_opt = Some(reopened);
        }

        let Some(opened) = opened_opt.as_mut() else {
            continue;
        };

        let cur_trim = shared.trim_bounds.load(Ordering::Acquire);
        let (trim_start_pct, trim_end_pct) = unpack_trim(cur_trim);
        let _smooth_loop = shared.smooth_loop.load(Ordering::Relaxed);
        let (trim_start_100ns, trim_end_100ns) =
            compute_trim_window_100ns(opened.duration_100ns, trim_start_pct, trim_end_pct);

        if cur_trim != seen_trim {
            seen_trim = cur_trim;
            preroll_target = trim_start_100ns;
            resume_pts_100ns = trim_start_100ns;
            let seek_pos = make_i64_propvariant(trim_start_100ns);
            unsafe {
                let _ = opened.reader.SetCurrentPosition(&GUID::zeroed(), &seek_pos);
            }
            pacer.reset_for_loop(Instant::now());
        }

        let live_speed = shared.speed_x1000.load(Ordering::Relaxed) as f64 / 1000.0;
        pacer.set_speed(live_speed, Instant::now());

        let mut flags: u32 = 0;
        let mut timestamp_100ns: i64 = 0;
        let mut sample_opt: Option<IMFSample> = None;

        let read_res = unsafe {
            opened.reader.ReadSample(
                stream_index,
                0,
                None,
                Some(&mut flags),
                Some(&mut timestamp_100ns),
                Some(&mut sample_opt),
            )
        };

        if let Err(err) = read_res {
            let reopen = match recovery.failed() {
                Ok(reopen) => reopen,
                Err(context) => {
                    set_video_error(shared, format!("{context}: {err}"));
                    drop(opened_opt.take());
                    shared.reader_unloaded.store(true, Ordering::Release);
                    return;
                }
            };
            if reopen {
                allow_dxva &= opened._dxgi_ctx.is_none();
                // Attempt seamless off-thread reader reopen (e.g. GPU reset or transient VFR glitch)
                // while keeping the last valid GPU texture frozen cleanly on screen.
                drop(opened_opt.take());
                if let Ok(reopened) = open_reader(path, allow_dxva, adapter) {
                    preroll_target = trim_start_100ns;
                    if trim_start_100ns > 0 {
                        let seek_pos = make_i64_propvariant(trim_start_100ns);
                        unsafe {
                            let _ = reopened.reader.SetCurrentPosition(&GUID::zeroed(), &seek_pos);
                        }
                    }
                    first_sample = true;
                    opened_opt = Some(reopened);
                    pacer.reset_for_loop(Instant::now());
                    log::info!("Recovered video decoder cleanly after transient ReadSample error on '{path}'");
                } else {
                    set_video_error(shared, format!("Video decode error: {err}"));
                    shared.reader_unloaded.store(true, Ordering::Release);
                    return;
                }
            } else {
                std::thread::sleep(Duration::from_millis(60));
            }
            continue;
        }
        recovery.errors = 0;

        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0 {
            refresh_reader_metrics(opened, stream_index);
            pacer.set_frame_duration(opened.frame_duration);
        }

        let hit_trim_end = reached_trim_end(timestamp_100ns, trim_end_100ns, opened.duration_100ns);

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 || hit_trim_end {
            if hit_trim_end {
                consecutive_trim_wraps = consecutive_trim_wraps.saturating_add(1);
            } else {
                consecutive_eos = consecutive_eos.saturating_add(1);
            }
            if seq > 0 && consecutive_eos + consecutive_trim_wraps == 1 {
                loop_wrap_gen = loop_wrap_gen.wrapping_add(1);
            }
            resume_pts_100ns = trim_start_100ns;
            preroll_target = trim_start_100ns;
            let loop_pos = make_i64_propvariant(trim_start_100ns);
            let seek_ok = unsafe {
                opened
                    .reader
                    .SetCurrentPosition(&GUID::zeroed(), &loop_pos)
                    .is_ok()
            };
            pacer.reset_for_loop(Instant::now());

            // Guard against 100% CPU infinite EOS or trim-end spin on non-seekable / bad-keyframe files.
            if !seek_ok || consecutive_eos >= 3 || consecutive_trim_wraps >= 4 {
                if consecutive_eos >= 4 || consecutive_trim_wraps >= 6 {
                    set_video_error(
                        shared,
                        format!("Video file '{}' produced no playable frames on loop", path),
                    );
                    drop(opened_opt.take());
                    shared.reader_unloaded.store(true, Ordering::Release);
                    return;
                }
                drop(opened_opt.take());
                if let Ok(reopened) = open_reader(path, allow_dxva, adapter) {
                    if trim_start_100ns > 0 && consecutive_trim_wraps < 4 {
                        let seek_pos = make_i64_propvariant(trim_start_100ns);
                        unsafe {
                            let _ = reopened.reader.SetCurrentPosition(&GUID::zeroed(), &seek_pos);
                        }
                    }
                    first_sample = true;
                    opened_opt = Some(reopened);
                } else {
                    set_video_error(shared, format!("Failed to loop video '{}'", path));
                    shared.reader_unloaded.store(true, Ordering::Release);
                    return;
                }
            }
            continue;
        }

        if let Some(sample) = sample_opt {
            // Skip pre-roll keyframe samples decoded slightly before the user's trimmed start boundary.
            let frame_100ns = (opened.frame_duration.as_nanos() / 100).min(i64::MAX as u128) as i64;
            if skip_seek_preroll(timestamp_100ns, preroll_target, frame_100ns) {
                continue;
            }
            preroll_target = trim_start_100ns;
            consecutive_eos = 0;
            consecutive_trim_wraps = 0;
            resume_pts_100ns = timestamp_100ns.max(0);
            let gen_before_sleep = shared.speed_gen.load(Ordering::Relaxed);
            match pacer.evaluate(timestamp_100ns, Instant::now(), seq > 0) {
                PacerAction::DropStale { .. } => {
                    shared.dropped_frames.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                PacerAction::Present {
                    target_instant,
                    effective_pts_100ns,
                    mut wall_offset,
                } => {
                    if first_sample {
                        first_sample = false;
                        let dxgi = unsafe { sample.GetBufferByIndex(0) }
                            .and_then(|b| b.cast::<windows::Win32::Media::MediaFoundation::IMFDXGIBuffer>()).is_ok();
                        let memory = if dxgi { "DXGI surface" } else { "system buffer" };
                        let desc = format!("{} [{} / {memory}]", opened.pixel_format.label(), opened.mode_label);
                        log::info!("First video sample: {desc}");
                        if let Ok(mut label) = shared.decoder_label.lock() { *label = desc; }
                    }
                    if !work_buf.prepare_upload(shared.gpu.as_ref(), opened) {
                        // The GPU is behind. Pace this frame without queuing more allocations.
                        sleep_until_or_interrupt(&sleeper, target_instant, shared, gen_before_sleep, seen_trim);
                        shared.dropped_frames.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    work_buf.preview = super::live_frames::due(&mut last_preview).then(Vec::new);
                    let converted = extract_sample_to_aligned_planes(&sample, opened, &mut work_buf);
                    if converted.is_err() && opened._dxgi_ctx.is_some() {
                        log::warn!("DXVA transfer unavailable, retrying with system memory");
                        allow_dxva = false;
                        drop(opened_opt.take());
                        continue;
                    }
                    if let Err(err) = track_conversion(&mut conversion_failures, converted) {
                        set_video_error(shared, format!("Video frame conversion failed for '{path}': {err}"));
                        drop(opened_opt.take());
                        shared.reader_unloaded.store(true, Ordering::Release);
                        return;
                    }
                    if conversion_failures == 0 {
                        sleep_until_or_interrupt(
                            &sleeper,
                            target_instant,
                            shared,
                            gen_before_sleep,
                            seen_trim,
                        );
                        if shared.stop.load(Ordering::Relaxed)
                            || shared.paused.load(Ordering::Relaxed)
                            || shared.trim_bounds.load(Ordering::Acquire) != seen_trim
                        {
                            continue;
                        }
                        // If playback speed changed mid-sleep, re-anchor pacer cleanly instead of burst fast-forwarding.
                        let cur_gen = shared.speed_gen.load(Ordering::Relaxed);
                        if cur_gen != gen_before_sleep {
                            let new_speed =
                                (shared.speed_x1000.load(Ordering::Relaxed) as f64) / 1000.0;
                            pacer.set_speed(new_speed, Instant::now());
                            wall_offset = Duration::ZERO;
                        }

                        recovery.reopened = false;
                        seq = seq.wrapping_add(1);
                        work_buf.seq = seq;
                        work_buf.pts_100ns = effective_pts_100ns;
                        work_buf.loop_fade = 1.0;
                        work_buf.loop_wrap_gen = loop_wrap_gen;
                        work_buf.loop_span_ms = ((trim_end_100ns - trim_start_100ns).max(0)
                            / 10_000)
                            .min(u32::MAX as i64) as u32;
                        let preview = work_buf.preview.take();
                        if let Some(mut rgba) = preview {
                            if work_buf.upload.is_none() {
                                scale_preview(&mut rgba, &Planes {
                                    width: work_buf.width, height: work_buf.height,
                                    format: work_buf.format, color: work_buf.color,
                                    primary: &work_buf.primary, primary_stride: work_buf.primary_stride,
                                    uv: &work_buf.uv, uv_stride: work_buf.uv_stride,
                                });
                            }
                            super::live_frames::publish(path, rgba);
                        }
                        if let Ok(mut slot) = shared.latest_frame.lock() {
                            std::mem::swap(&mut *slot, &mut work_buf);
                        }
                        pacer.on_presented(wall_offset);
                    }
                }
            }
        } else {
            sleeper.sleep(Duration::from_millis(2));
        }
    }

    drop(opened_opt);
    drop(mf_guard_opt);
    super::live_frames::forget(path);
    work_buf.clear_and_shrink();
    if let Ok(mut slot) = shared.latest_frame.lock() {
        slot.clear_and_shrink();
    }
    shared.reader_unloaded.store(true, Ordering::Release);
}

fn make_i64_propvariant(val: i64) -> PROPVARIANT {
    PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { hVal: val },
            }),
        },
    }
}

/// Open a Media Foundation `IMFSourceReader` prioritizing native GPU-friendly `NV12` output first
/// (eliminating CPU/XVP color conversion and cutting 4K PCIe upload bandwidth by 62.5%),
/// with progressive fallbacks to `HW+XVP NV12`, `SW-DMO NV12`, and `RGB32`.
fn open_mf_reader(path: &str) -> Result<OpenedReader> {
    // Metadata probes and thumbnails do not need a dedicated DXVA decoder pool.
    open_reader(path, false, None)
}

fn open_reader(path: &str, allow_dxva: bool, adapter: Option<(u32, u32)>) -> Result<OpenedReader> {
    if !std::path::Path::new(path).exists() {
        bail!("Video file does not exist");
    }

    let strategies: &[(bool, bool, bool, VideoPixelFormat, &'static str)] = &[
        (true, true, false, VideoPixelFormat::Nv12, "DXVA"),
        (false, false, false, VideoPixelFormat::Nv12, "System"),
        (true, false, false, VideoPixelFormat::Nv12, "Direct"),
        (true, false, true, VideoPixelFormat::Bgra, "XVP"),
        (false, false, true, VideoPixelFormat::Bgra, "SW-XVP"),
    ];

    let mut last_err: Option<anyhow::Error> = None;

    for &(enable_hw, use_dxgi_mgr, enable_xvp, fmt, mode_label) in strategies {
        if use_dxgi_mgr && !allow_dxva { continue; }
        match try_open_mf_reader(path, enable_hw, use_dxgi_mgr, enable_xvp, fmt, mode_label, adapter) {
            Ok(opened) => return Ok(opened),
            Err(err) => {
                log::debug!(
                    "MF strategy {mode_label}/{} declined '{}': {err}",
                    fmt.label(),
                    path
                );
                last_err = Some(err);
            }
        }
    }

    Err(last_err
        .unwrap_or_else(|| anyhow::anyhow!("No compatible Windows Media Foundation decoder found")))
}

fn try_open_mf_reader(
    path: &str,
    enable_hw: bool,
    use_dxgi_mgr: bool,
    enable_xvp: bool,
    pixel_format: VideoPixelFormat,
    mode_label: &'static str,
    adapter: Option<(u32, u32)>,
) -> Result<OpenedReader> {
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 5).context("MFCreateAttributes failed")?;
        let attrs = attrs.context("MFCreateAttributes returned null")?;
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        if enable_hw {
            let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
        }
        let dxgi_ctx = if use_dxgi_mgr {
            let ctx = create_d3d11_video_context(adapter).context("D3D11 video device unavailable")?;
            attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &ctx.manager)?;
            Some(ctx)
        } else {
            None
        };
        if enable_xvp {
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
        }

        let url = HSTRING::from(path);
        let reader = MFCreateSourceReaderFromURL(&url, &attrs)
            .context("MFCreateSourceReaderFromURL failed (unsupported container or codec)")?;

        let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        // Deselect all audio/subtitle/metadata streams so Media Foundation never demuxes or buffers them.
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        let _ = reader.SetStreamSelection(stream_index, true);

        let out_type: IMFMediaType = MFCreateMediaType().context("MFCreateMediaType failed")?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .context("Failed to set MF_MT_MAJOR_TYPE")?;
        let subtype = match pixel_format {
            VideoPixelFormat::Bgra => MFVideoFormat_RGB32,
            VideoPixelFormat::Nv12 => MFVideoFormat_NV12,
        };
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &subtype)
            .context("Failed to set output video subtype")?;

        reader
            .SetCurrentMediaType(stream_index, None, &out_type)
            .with_context(|| format!("Decoder rejected output format {}", pixel_format.label()))?;

        let current_type = reader
            .GetCurrentMediaType(stream_index)
            .context("GetCurrentMediaType failed")?;

        let frame_size = current_type
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .context("Video stream missing MF_MT_FRAME_SIZE")?;
        let surface_w = (frame_size >> 32) as u32;
        let surface_h = (frame_size & 0xFFFF_FFFF) as u32;
        if surface_w == 0 || surface_h == 0 || surface_w > 8192 || surface_h > 8192 {
            bail!("Invalid video dimensions {surface_w}x{surface_h}");
        }
        let (width, height) = parse_display_aperture(&current_type)
            .map(|(aw, ah)| (aw.min(surface_w), ah.min(surface_h)))
            .unwrap_or((surface_w, surface_h));

        let fps = parse_mf_fps(&current_type).unwrap_or(30.0);

        let default_stride = current_type
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or(match pixel_format {
                VideoPixelFormat::Bgra => (surface_w * 4) as i32,
                VideoPixelFormat::Nv12 => surface_w as i32,
            });

        let frame_duration = Duration::from_secs_f64(1.0 / fps);
        let duration_100ns = read_reader_duration_100ns(&reader);
        Ok(OpenedReader {
            color: VideoColor::negotiated(&current_type),
            reader,
            _dxgi_ctx: dxgi_ctx,
            width,
            height,
            surface_height: surface_h,
            stride: default_stride,
            pixel_format,
            frame_duration,
            duration_100ns,
            mode_label,
        })
    }
}

unsafe fn parse_display_aperture(media_type: &IMFMediaType) -> Option<(u32, u32)> {
    let mut blob = [0u8; 16];
    let mut got = 0u32;
    unsafe {
        media_type
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut blob, Some(&mut got))
            .ok()?;
    }
    if got < 16 {
        return None;
    }
    let cx = i32::from_le_bytes([blob[8], blob[9], blob[10], blob[11]]);
    let cy = i32::from_le_bytes([blob[12], blob[13], blob[14], blob[15]]);
    if cx > 0 && cy > 0 {
        Some((cx as u32, cy as u32))
    } else {
        None
    }
}

unsafe fn parse_mf_fps(media_type: &IMFMediaType) -> Option<f64> {
    let packed = unsafe { media_type.GetUINT64(&MF_MT_FRAME_RATE).ok()? };
    let num = (packed >> 32) as u32;
    let den = (packed & 0xFFFF_FFFF) as u32;
    if num > 0 && den > 0 {
        Some((num as f64 / den as f64).clamp(1.0, 240.0))
    } else {
        None
    }
}

/// RAII lock guard guaranteeing `IMFMediaBuffer::Unlock` ALWAYS executes even on early return or panic.
struct MediaBufferLockGuard<'a> {
    buffer: &'a IMFMediaBuffer,
    ptr: *mut u8,
    len: usize,
}

impl<'a> MediaBufferLockGuard<'a> {
    unsafe fn lock(buffer: &'a IMFMediaBuffer) -> Result<Self> {
        let mut data_ptr: *mut u8 = std::ptr::null_mut();
        let mut current_len: u32 = 0;
        unsafe {
            buffer
                .Lock(&mut data_ptr, None, Some(&mut current_len))
                .context("IMFMediaBuffer::Lock failed")?;
        }
        Ok(Self {
            buffer,
            ptr: data_ptr,
            len: current_len as usize,
        })
    }

    fn as_slice(&self) -> Result<&[u8]> {
        if self.ptr.is_null() || self.len == 0 {
            bail!("Media Foundation returned empty frame buffer");
        }
        Ok(unsafe { std::slice::from_raw_parts(self.ptr, self.len) })
    }
}

impl Drop for MediaBufferLockGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.buffer.Unlock();
        }
    }
}

/// Extract a Media Foundation sample directly into `dst` with 256-byte aligned row strides so
/// `wgpu::Queue::write_texture` can upload `primary` (and `uv` for NV12) directly with zero extra copies.
fn extract_sample_to_aligned_planes(
    sample: &IMFSample,
    opened: &OpenedReader,
    dst: &mut VideoFrameBuffer,
) -> Result<()> {
    unsafe {
        use windows::Win32::Media::MediaFoundation::{IMF2DBuffer2, MF2DBuffer_LockFlags_Read};
        let buffer = if sample.GetBufferCount()? == 1 {
            sample.GetBufferByIndex(0)?
        } else {
            sample.ConvertToContiguousBuffer()?
        };
        dst.color = opened.color;
        if opened.pixel_format == VideoPixelFormat::Nv12
            && let Ok(plane) = buffer.cast::<IMF2DBuffer2>()
        {
            let (mut row, mut base) = (std::ptr::null_mut(), std::ptr::null_mut());
            let (mut pitch, mut len) = (0, 0);
            if plane.Lock2DSize(MF2DBuffer_LockFlags_Read, &mut row, &mut pitch, &mut base, &mut len).is_ok() {
                struct Unlock(IMF2DBuffer2);
                impl Drop for Unlock {
                    fn drop(&mut self) { unsafe { let _ = self.0.Unlock2D(); } }
                }
                let _guard = Unlock(plane);
                // Lock2DSize bounds the entire backing store including row padding.
                // A read-only lock avoids copying modifications back to the GPU.
                if !base.is_null() && row == base && pitch >= opened.width as i32
                    && len > 0 && len as usize <= isize::MAX as usize {
                    let bytes = std::slice::from_raw_parts(base, len as usize);
                    return copy_nv12_to_aligned_planes(bytes, opened.width, opened.height, opened.surface_height, pitch, dst);
                }
            }
        }
        let lock = MediaBufferLockGuard::lock(&buffer)?;
        let src = lock.as_slice()?;
        match opened.pixel_format {
            VideoPixelFormat::Nv12 => copy_nv12_to_aligned_planes(
                src,
                opened.width,
                opened.height,
                opened.surface_height,
                opened.stride,
                dst,
            ),
            VideoPixelFormat::Bgra => {
                copy_rgb32_to_aligned_bgra(src, opened.width, opened.height, opened.stride, dst)
            }
        }
    }
}

fn scale_preview(rgba: &mut Vec<u8>, planes: &Planes<'_>) {
    rgba.resize((HOVER_PREVIEW_W * HOVER_PREVIEW_H * 4) as usize, 0);
    if !scale_planes_to_preview_rgba(planes, HOVER_PREVIEW_W, HOVER_PREVIEW_H, rgba) {
        rgba.clear();
    }
}

fn copy_nv12_to_aligned_planes(
    src: &[u8],
    width: u32,
    height: u32,
    surface_height: u32,
    stride: i32,
    dst: &mut VideoFrameBuffer,
) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("Invalid NV12 dimensions {width}x{height}");
    }
    let w = width as usize;
    let h = height as usize;
    let surf_h = (surface_height as usize).max(h);
    let src_stride = (stride.unsigned_abs() as usize).max(w);

    let uv_h = h.div_ceil(2).max(1);
    let min_uv_rows = (h / 2).max(1);
    let min_packed = src_stride.saturating_mul(h + min_uv_rows);
    if src.len() < min_packed {
        bail!(
            "NV12 buffer shorter than expected ({} < {})",
            src.len(),
            min_packed
        );
    }

    // Use the decoder's reported macroblock slice height (e.g. 1088 for 1080p) when buffer fits,
    // else fall back to 16-row inference or visible height.
    let aligned16 = (h + 15) & !15;
    let y_plane_rows = if surf_h > h && src.len() >= src_stride.saturating_mul(surf_h + min_uv_rows)
    {
        surf_h
    } else if aligned16 > h {
        let padded_total = src_stride.saturating_mul(aligned16 + aligned16 / 2);
        if src.len() >= padded_total && src.len() < padded_total + src_stride * 32 {
            aligned16
        } else {
            h
        }
    } else {
        h
    };

    let Some(uv_base) = src_stride.checked_mul(y_plane_rows) else {
        bail!("NV12 Y plane offset overflow");
    };
    let Some(uv_min_bytes) = src_stride.checked_mul(min_uv_rows) else {
        bail!("NV12 UV plane size overflow");
    };
    let Some(min_total) = uv_base.checked_add(uv_min_bytes) else {
        bail!("NV12 total buffer size overflow");
    };
    if min_total > src.len() {
        bail!("NV12 UV plane exceeds buffer bounds");
    }

    let y_plane = &src[..uv_base];
    let uv_plane = &src[uv_base..];
    let avail_uv_rows = (uv_plane.len() / src_stride).max(1);
    if y_plane.len() < src_stride.saturating_mul(h) {
        bail!("NV12 Y plane truncated");
    }

    let y_dst_stride = align_up_256(w);
    let y_needed = y_dst_stride * h;
    let uv_w = w.div_ceil(2).max(1);
    let uv_row_bytes = (uv_w * 2).min(src_stride);
    let uv_dst_stride = align_up_256(uv_w * 2);
    let uv_needed = uv_dst_stride * uv_h;
    if let Some(slot) = &dst.upload {
        // Upload memory is slow to read back, so scale from the decoder's own planes.
        if let Some(rgba) = &mut dst.preview {
            scale_preview(rgba, &Planes {
                width, height, format: VideoPixelFormat::Nv12, color: dst.color,
                primary: y_plane, primary_stride: src_stride as u32,
                uv: uv_plane, uv_stride: src_stride as u32,
            });
        }
        // One CPU transfer, directly from the MF read lock into reusable GPU
        // upload memory. Preserve actual pitch and skip any macroblock padding.
        let mut mapped = slot.buffer.get_mapped_range_mut(..)?;
        for (plane, offset, stride, rows, visible) in [
            (y_plane, 0, y_dst_stride, h, w),
            (uv_plane, y_needed, uv_dst_stride, uv_h, uv_row_bytes),
        ] {
            let bytes = stride * rows;
            if src_stride == stride && plane.len() >= bytes {
                mapped.slice(offset..offset + bytes).copy_from_slice(&plane[..bytes]);
            } else {
                let available = plane.len() / src_stride;
                for r in 0..rows {
                    let from = r.min(available - 1) * src_stride;
                    let to = offset + r * stride;
                    mapped.slice(to..to + visible).copy_from_slice(&plane[from..from + visible]);
                }
            }
        }
    } else {
        if dst.primary.len() != y_needed {
            dst.primary.resize(y_needed, 0);
        }

        // Fast path: 4K (3840), 2K (2560), 720p (1280) are already 256-byte aligned -> single bulk memcpy!
        if src_stride == y_dst_stride {
            dst.primary[..y_needed].copy_from_slice(&y_plane[..y_needed]);
        } else {
            for y in 0..h {
                let s0 = y * src_stride;
                let d0 = y * y_dst_stride;
                dst.primary[d0..d0 + w].copy_from_slice(&y_plane[s0..s0 + w]);
            }
        }

        if dst.uv.len() != uv_needed {
            dst.uv.resize(uv_needed, 128);
        }

        if src_stride == uv_dst_stride && avail_uv_rows >= uv_h && uv_plane.len() >= uv_needed {
            dst.uv[..uv_needed].copy_from_slice(&uv_plane[..uv_needed]);
        } else {
            for r in 0..uv_h {
                let src_r = r.min(avail_uv_rows - 1);
                let s0 = src_r * src_stride;
                let d0 = r * uv_dst_stride;
                let avail = uv_plane.len().saturating_sub(s0).min(uv_row_bytes);
                if avail > 0 {
                    dst.uv[d0..d0 + avail].copy_from_slice(&uv_plane[s0..s0 + avail]);
                }
            }
        }

    }
    dst.width = width;
    dst.height = height;
    dst.format = VideoPixelFormat::Nv12;
    dst.primary_stride = y_dst_stride as u32;
    dst.uv_width = uv_w as u32;
    dst.uv_height = uv_h as u32;
    dst.uv_stride = uv_dst_stride as u32;
    Ok(())
}

fn copy_rgb32_to_aligned_bgra(
    src: &[u8],
    width: u32,
    height: u32,
    stride: i32,
    dst: &mut VideoFrameBuffer,
) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("Invalid RGB32 dimensions {width}x{height}");
    }
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w * 4;
    let src_stride = (stride.unsigned_abs() as usize).max(row_bytes);
    let required = src_stride.saturating_mul(h);
    if src.len() < required {
        bail!(
            "RGB32 buffer shorter than expected ({} < {})",
            src.len(),
            required
        );
    }

    let dst_stride = align_up_256(row_bytes);
    let needed = dst_stride * h;
    if dst.primary.len() != needed {
        dst.primary.resize(needed, 0);
    }

    if stride >= 0 && src_stride == dst_stride {
        dst.primary[..needed].copy_from_slice(&src[..needed]);
    } else if stride >= 0 {
        for y in 0..h {
            let s0 = y * src_stride;
            let d0 = y * dst_stride;
            dst.primary[d0..d0 + row_bytes].copy_from_slice(&src[s0..s0 + row_bytes]);
        }
    } else {
        for y in 0..h {
            let src_y = h - 1 - y;
            let s0 = src_y * src_stride;
            let d0 = y * dst_stride;
            dst.primary[d0..d0 + row_bytes].copy_from_slice(&src[s0..s0 + row_bytes]);
        }
    }

    dst.width = width;
    dst.height = height;
    dst.format = VideoPixelFormat::Bgra;
    dst.primary_stride = dst_stride as u32;
    dst.uv_width = 0;
    dst.uv_height = 0;
    dst.uv_stride = 0;
    Ok(())
}

fn extract_sample_to_bgra(
    sample: &IMFSample,
    opened: &OpenedReader,
    dst_bgra: &mut [u8],
) -> Result<()> {
    let (width, height, stride) = (opened.width, opened.height, opened.stride);
    unsafe {
        let buffer: IMFMediaBuffer = sample
            .ConvertToContiguousBuffer()
            .context("ConvertToContiguousBuffer failed")?;
        let lock = MediaBufferLockGuard::lock(&buffer)?;
        let src = lock.as_slice()?;
        match opened.pixel_format {
            VideoPixelFormat::Bgra => copy_rgb32_to_bgra(src, width, height, stride, dst_bgra),
            VideoPixelFormat::Nv12 => convert_nv12_to_bgra(
                src, width, height, opened.surface_height, stride, dst_bgra, opened.color,
            ),
        }
    }
}

fn copy_rgb32_to_bgra(
    src: &[u8],
    width: u32,
    height: u32,
    stride: i32,
    dst: &mut [u8],
) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("Invalid RGB32 dimensions {width}x{height}");
    }
    let row_bytes = (width as usize).saturating_mul(4);
    let dst_required = row_bytes.saturating_mul(height as usize);
    if dst.len() < dst_required {
        bail!(
            "Destination BGRA buffer too small ({} < {})",
            dst.len(),
            dst_required
        );
    }
    let abs_stride = stride.unsigned_abs() as usize;
    let src_stride = abs_stride.max(row_bytes);
    let required = src_stride.saturating_mul(height as usize);
    if src.len() < required {
        bail!(
            "RGB32 buffer shorter than expected ({} < {})",
            src.len(),
            required
        );
    }

    if stride >= 0 {
        for y in 0..(height as usize) {
            let s0 = y * src_stride;
            let d0 = y * row_bytes;
            dst[d0..d0 + row_bytes].copy_from_slice(&src[s0..s0 + row_bytes]);
        }
    } else {
        for y in 0..(height as usize) {
            let src_y = (height as usize) - 1 - y;
            let s0 = src_y * src_stride;
            let d0 = y * row_bytes;
            dst[d0..d0 + row_bytes].copy_from_slice(&src[s0..s0 + row_bytes]);
        }
    }
    Ok(())
}

#[cfg(test)]
pub fn convert_nv12_to_bgra_bt709(
    src: &[u8],
    width: u32,
    height: u32,
    stride: i32,
    dst: &mut [u8],
) -> Result<()> {
    convert_nv12_to_bgra(src, width, height, height, stride, dst, VideoColor::default())
}

fn convert_nv12_to_bgra(
    src: &[u8],
    width: u32,
    height: u32,
    surface_height: u32,
    stride: i32,
    dst: &mut [u8],
    color: VideoColor,
) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("Invalid NV12 dimensions {width}x{height}");
    }
    let w = width as usize;
    let h = height as usize;
    let surf_h = (surface_height as usize).max(h);
    if dst.len() < w * h * 4 {
        bail!("Destination BGRA buffer too small");
    }

    let abs_stride = stride.unsigned_abs() as usize;
    let src_stride = abs_stride.max(w);

    let min_uv_rows = (h / 2).max(1);
    let min_packed = src_stride.saturating_mul(h + min_uv_rows);
    if src.len() < min_packed {
        bail!(
            "NV12 buffer shorter than expected ({} < {})",
            src.len(),
            min_packed
        );
    }

    let aligned16 = (h + 15) & !15;
    let y_plane_rows = if surf_h > h && src.len() >= src_stride.saturating_mul(surf_h + min_uv_rows)
    {
        surf_h
    } else if aligned16 > h {
        let padded_total = src_stride.saturating_mul(aligned16 + aligned16 / 2);
        if src.len() >= padded_total && src.len() < padded_total + src_stride * 32 {
            aligned16
        } else {
            h
        }
    } else {
        h
    };

    let Some(uv_base) = src_stride.checked_mul(y_plane_rows) else {
        bail!("NV12 Y plane offset overflow");
    };
    let Some(uv_min_bytes) = src_stride.checked_mul(min_uv_rows) else {
        bail!("NV12 UV plane size overflow");
    };
    let Some(min_total) = uv_base.checked_add(uv_min_bytes) else {
        bail!("NV12 total buffer size overflow");
    };
    if min_total > src.len() {
        bail!("NV12 UV plane exceeds buffer bounds");
    }

    let y_plane = &src[..uv_base];
    let uv_plane = &src[uv_base..];
    let avail_uv_rows = (uv_plane.len() / src_stride).max(1);

    for y in 0..h {
        let y_row = &y_plane[y * src_stride..y * src_stride + w];
        let uv_r = (y >> 1).min(avail_uv_rows - 1);
        let uv_row_idx = uv_r * src_stride;
        let uv_row = &uv_plane[uv_row_idx..uv_row_idx + src_stride];
        let dst_row = &mut dst[y * w * 4..(y + 1) * w * 4];

        for (x, pixel) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let uv = (x & !1).min(uv_row.len().saturating_sub(2));
            let (u, v) = if uv + 1 < uv_row.len() {
                (uv_row[uv], uv_row[uv + 1])
            } else {
                (128, 128)
            };
            let [r, g, b] = color.rgb(y_row[x].into(), u.into(), v.into());
            pixel.copy_from_slice(&[b, g, r, 255]);
        }
    }

    Ok(())
}

// Do not spin forever when ReadSample succeeds but every frame fails conversion.
fn track_conversion(failures: &mut u8, result: Result<()>) -> Result<()> {
    match result {
        Ok(()) => *failures = 0,
        Err(err) => {
            *failures = failures.saturating_add(1);
            if *failures >= 4 {
                return Err(err);
            }
        }
    }
    Ok(())
}

fn set_video_error(shared: &SharedVideoState, msg: String) {
    log::warn!("{msg}");
    if let Ok(mut g) = shared.last_error.lock() {
        *g = Some(msg);
    }
}

/// Decode a single video frame into BGRA via Windows Media Foundation (supports NV12 and RGB32).
/// Used for first-frame thumbnail extraction (seeks ~1s in first).
pub fn extract_first_frame_bgra(path: &str) -> Result<(u32, u32, Vec<u8>)> {
    extract_frame_bgra_with_seek(path, true, None, None)
}

/// Decode a single video frame at normalized timestamp `pct` (`0.0..=1.0`, or ~1s intro skip when `0.0`)
/// for Seamless Static Boot Frame Sync, aborting early if `cancel` is signalled.
pub fn extract_frame_at_pct_bgra_cancellable(
    path: &str,
    pct: f32,
    cancel: Option<&AtomicBool>,
) -> Result<(u32, u32, Vec<u8>)> {
    if pct > 0.005 {
        extract_frame_bgra_with_seek(path, false, Some(pct.clamp(0.0, 0.95)), cancel)
    } else {
        extract_frame_bgra_with_seek(path, true, None, cancel)
    }
}

fn refresh_reader_metrics(opened: &mut OpenedReader, stream_index: u32) {
    unsafe {
        if let Ok(current_type) = opened.reader.GetCurrentMediaType(stream_index) {
            opened.color = VideoColor::negotiated(&current_type);
            if let Ok(frame_size) = current_type.GetUINT64(&MF_MT_FRAME_SIZE) {
                let sw = (frame_size >> 32) as u32;
                let sh = (frame_size & 0xFFFF_FFFF) as u32;
                if sw > 0 && sh > 0 && sw <= 16384 && sh <= 16384 {
                    opened.surface_height = sh;
                    if let Some((aw, ah)) = parse_display_aperture(&current_type) {
                        opened.width = aw.min(sw);
                        opened.height = ah.min(sh);
                    } else if opened.width == 0 || opened.height == 0 {
                        opened.width = sw;
                        opened.height = sh;
                    } else {
                        // Keep crisp visible dimensions when HW decoder merely expanded MF_MT_FRAME_SIZE to 16px macroblocks.
                        opened.width = opened.width.min(sw);
                        opened.height = opened.height.min(sh);
                    }
                }
            }
            if let Ok(stride_u32) = current_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
                opened.stride = stride_u32 as i32;
            }
            if let Some(fps) = parse_mf_fps(&current_type) {
                opened.frame_duration = Duration::from_secs_f64(1.0 / fps);
            }
        }
    }
}

/// Ground-truth decoded video properties read directly from Windows Media Foundation.
#[derive(Debug, Clone)]
pub struct VideoSpecs {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub duration_secs: f64,
    pub file_size_bytes: u64,
    pub bitrate_mbps: f64,
    pub decoder_desc: String,
}

impl VideoSpecs {
    /// Honest human-readable resolution tier (`TRUE 4K`, `2K`, `1080p`, `720p`, `{h}p`).
    pub fn tier_label(&self) -> String {
        crate::config::verified_tier_label_from_dims(self.width, self.height)
    }

    pub fn formatted_badge(&self) -> String {
        let tier = self.tier_label();
        if self.fps > 0 {
            format!("{tier} · {}×{} · {} FPS", self.width, self.height, self.fps)
        } else {
            format!("{tier} · {}×{}", self.width, self.height)
        }
    }

    pub fn formatted_badge_with_size(&self) -> String {
        let base = self.formatted_badge();
        if self.file_size_bytes > 0 {
            let mb = self.file_size_bytes as f64 / (1024.0 * 1024.0);
            format!("{base} · {mb:.1} MB")
        } else {
            base
        }
    }
}

fn read_reader_duration_100ns(reader: &IMFSourceReader) -> i64 {
    unsafe {
        let Ok(pv) = reader.GetPresentationAttribute(
            MF_SOURCE_READER_MEDIASOURCE.0 as u32,
            &MF_PD_DURATION,
        ) else {
            return 0;
        };
        let vt = pv.Anonymous.Anonymous.vt;
        if vt == VT_UI8 {
            pv.Anonymous.Anonymous.Anonymous.uhVal.min(i64::MAX as u64) as i64
        } else if vt == VT_I8 {
            pv.Anonymous.Anonymous.Anonymous.hVal.max(0)
        } else {
            0
        }
    }
}

fn read_reader_duration_secs(reader: &IMFSourceReader) -> f64 {
    let raw_100ns = read_reader_duration_100ns(reader);
    if raw_100ns > 0 {
        raw_100ns as f64 / 10_000_000.0
    } else {
        0.0
    }
}

/// Probe a video file with Windows Media Foundation, decoding at least one real frame to confirm
/// playability and returning exact ground-truth pixel dimensions, FPS, duration, file size & bitrate.
pub fn probe_video_specs(path: &str) -> Result<VideoSpecs> {
    let _guard = ComMfGuard::init()?;
    let mut opened = open_mf_reader(path)?;
    let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let duration_secs = read_reader_duration_secs(&opened.reader);
    let file_size_bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut frame_buf = VideoFrameBuffer::default();

    for _ in 0..24 {
        let mut flags: u32 = 0;
        let mut ts: i64 = 0;
        let mut sample_opt: Option<IMFSample> = None;
        unsafe {
            opened.reader.ReadSample(
                stream_index,
                0,
                None,
                Some(&mut flags),
                Some(&mut ts),
                Some(&mut sample_opt),
            )
        }
        .context("Media Foundation ReadSample failed during verification")?;

        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0 {
            refresh_reader_metrics(&mut opened, stream_index);
        }

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }

        if let Some(sample) = sample_opt {
            extract_sample_to_aligned_planes(&sample, &opened, &mut frame_buf)?;
            let fps_f = (1.0 / opened.frame_duration.as_secs_f64().max(0.001)).clamp(1.0, 240.0);
            let fps = fps_f.round() as u32;
            let bitrate_mbps = if duration_secs > 0.1 && file_size_bytes > 0 {
                (file_size_bytes as f64 * 8.0) / duration_secs / 1_000_000.0
            } else {
                0.0
            };
            let decoder_desc = format!("{} [{}]", opened.pixel_format.label(), opened.mode_label);
            return Ok(VideoSpecs {
                width: opened.width,
                height: opened.height,
                fps,
                duration_secs,
                file_size_bytes,
                bitrate_mbps,
                decoder_desc,
            });
        }
    }

    bail!("No decodable video frames found in '{path}'")
}

/// Verify that a video file decodes cleanly to valid GPU planes on this Windows system,
/// returning `(width, height, decoder_description)`.
pub fn verify_video_decodes(path: &str) -> Result<(u32, u32, String)> {
    let specs = probe_video_specs(path)?;
    Ok((specs.width, specs.height, specs.decoder_desc))
}

/// Sample Rec.709 luminance across an interior grid of a BGRA frame (ignoring potential
/// letterbox/pillarbox black bars) and return `(average_luma, p90_luma)` in `0..=255`.
fn sample_bgra_luma_stats(bgra: &[u8], width: u32, height: u32) -> (f32, u8) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || bgra.len() < w.saturating_mul(h).saturating_mul(4) {
        return (0.0, 0);
    }
    let cols = 24usize.min(w);
    let rows = 14usize.min(h);
    let x0 = (w as f32 * 0.08) as usize;
    let x1 = ((w as f32 * 0.92) as usize).max(x0 + 1).min(w);
    let y0 = (h as f32 * 0.08) as usize;
    let y1 = ((h as f32 * 0.92) as usize).max(y0 + 1).min(h);

    let mut samples = Vec::with_capacity(cols * rows);
    let mut sum = 0.0f64;
    for ry in 0..rows {
        let y = y0 + ((y1 - y0 - 1) * ry) / rows.saturating_sub(1).max(1);
        for rx in 0..cols {
            let x = x0 + ((x1 - x0 - 1) * rx) / cols.saturating_sub(1).max(1);
            let idx = (y * w + x) * 4;
            let b = bgra[idx] as f32;
            let g = bgra[idx + 1] as f32;
            let r = bgra[idx + 2] as f32;
            let luma = (0.2126 * r + 0.7152 * g + 0.0722 * b).clamp(0.0, 255.0);
            sum += luma as f64;
            samples.push(luma.round() as u8);
        }
    }
    if samples.is_empty() {
        return (0.0, 0);
    }
    samples.sort_unstable();
    let p90_idx = ((samples.len() - 1) * 90) / 100;
    let avg = (sum / samples.len() as f64) as f32;
    (avg, samples[p90_idx])
}

/// Returns true when a video frame looks like a solid black / near-black fade-in frame.
fn is_dark_fade_frame(avg_luma: f32, p90_luma: u8) -> bool {
    avg_luma < 14.0 && p90_luma < 36
}

/// Build smart candidate seek timestamps (in 100ns Media Foundation ticks) that skip black
/// fade-in intros while respecting short clips cleanly.
fn build_thumbnail_seek_candidates(duration_100ns: i64) -> Vec<i64> {
    if duration_100ns > 0 {
        let primary = if duration_100ns < 45_000_000 {
            // Short < 4.5s loop: start at 25% of duration
            (duration_100ns as f64 * 0.25).round() as i64
        } else {
            // Normal video: max(1.8s, 12% of duration), capped at 40%
            let pct12 = (duration_100ns as f64 * 0.12).round() as i64;
            let cap40 = (duration_100ns as f64 * 0.40).round() as i64;
            pct12.max(18_000_000).min(cap40)
        };
        let mut cands = vec![
            primary.max(0),
            (duration_100ns as f64 * 0.25).round() as i64,
            (duration_100ns as f64 * 0.45).round() as i64,
            (duration_100ns as f64 * 0.65).round() as i64,
            0,
        ];
        // Deduplicate candidates within 0.3s of an earlier target so we don't seek twice to the same spot
        let mut deduped: Vec<i64> = Vec::with_capacity(cands.len());
        for t in cands.drain(..) {
            if !deduped.iter().any(|&prev| (prev - t).abs() < 3_000_000) {
                deduped.push(t);
            }
        }
        deduped
    } else {
        vec![18_000_000, 0]
    }
}

fn extract_frame_bgra_with_seek(
    path: &str,
    seek_past_intro: bool,
    target_pct: Option<f32>,
    cancel: Option<&AtomicBool>,
) -> Result<(u32, u32, Vec<u8>)> {
    if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
        bail!("Video frame extraction cancelled");
    }
    let _guard = ComMfGuard::init()?;
    let mut opened = open_mf_reader(path)?;
    let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let init_bytes = (opened.width as usize)
        .checked_mul(opened.height as usize)
        .and_then(|px| px.checked_mul(4))
        .filter(|&b| b <= 7680 * 4320 * 4)
        .context("Video frame dimensions exceed safe 8K limit")?;
    let mut dst = vec![0u8; init_bytes];

    let candidates: Vec<i64> = if let Some(pct) = target_pct
        && opened.duration_100ns > 0
    {
        let ticks = ((opened.duration_100ns as f64 * pct.clamp(0.0, 0.95) as f64).round() as i64)
            .max(0);
        vec![ticks, 0]
    } else if seek_past_intro {
        build_thumbnail_seek_candidates(opened.duration_100ns)
    } else {
        vec![0]
    };

    let check_dark = seek_past_intro && target_pct.is_none();
    let mut best_frame: Option<(f32, u32, u32, Vec<u8>)> = None;

    for (cand_idx, &target_ticks) in candidates.iter().enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            bail!("Video frame extraction cancelled");
        }
        if target_ticks > 0 || cand_idx > 0 {
            let pos = make_i64_propvariant(target_ticks);
            unsafe {
                let _ = opened.reader.SetCurrentPosition(&GUID::zeroed(), &pos);
            }
        }

        // Media Foundation SetCurrentPosition snaps to the preceding keyframe (often 0.0s on
        // 2-5s GOP YouTube/anime fade-in clips). Drain forward lightly (skipping BGRA conversion
        // on intermediate frames) until `ts` reaches `target_ticks` so 60fps long-GOP clips
        // never hand back black frame 0!
        let max_reads = if target_ticks > 0 { 160 } else { 20 };
        for read_idx in 0..max_reads {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                bail!("Video frame extraction cancelled");
            }
            let mut flags: u32 = 0;
            let mut ts: i64 = 0;
            let mut sample_opt: Option<IMFSample> = None;
            let res = unsafe {
                opened.reader.ReadSample(
                    stream_index,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample_opt),
                )
            };
            if res.is_err() || (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                break;
            }
            if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0 {
                refresh_reader_metrics(&mut opened, stream_index);
                let resized_bytes = (opened.width as usize)
                    .checked_mul(opened.height as usize)
                    .and_then(|px| px.checked_mul(4))
                    .filter(|&b| b > 0 && b <= 7680 * 4320 * 4)
                    .context("Video stream changed to dimensions exceeding safe 8K limit")?;
                dst.resize(resized_bytes, 0);
            }
            if let Some(sample) = sample_opt {
                let reached_target = target_ticks <= 0
                    || ts >= target_ticks.saturating_sub(2_500_000)
                    || read_idx + 1 == max_reads;
                if !reached_target {
                    // Fast-skip pre-seek GOP frames without paying CPU BGRA conversion
                    continue;
                }
                if extract_sample_to_bgra(&sample, &opened, &mut dst)
                .is_ok()
                {
                    if !check_dark {
                        return Ok((opened.width, opened.height, dst));
                    }
                    let (avg_luma, p90_luma) = sample_bgra_luma_stats(&dst, opened.width, opened.height);
                    let score = avg_luma + (p90_luma as f32) * 0.5;
                    if !is_dark_fade_frame(avg_luma, p90_luma) {
                        return Ok((opened.width, opened.height, dst));
                    }
                    let replace = best_frame
                        .as_ref()
                        .is_none_or(|(prev_score, _, _, _)| score > *prev_score);
                    if replace {
                        best_frame = Some((score, opened.width, opened.height, dst.clone()));
                    }
                    if reached_target {
                        break;
                    }
                }
            }
        }
    }

    if let Some((_, w, h, pixels)) = best_frame {
        return Ok((w, h, pixels));
    }

    bail!("No decodable video frames found in '{path}'")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn bgra_luma_detector_rejects_black_fade_in_and_accepts_scene_frames() {
        let w = 64u32;
        let h = 36u32;
        let black = vec![0u8; (w * h * 4) as usize];
        let (avg_b, p90_b) = sample_bgra_luma_stats(&black, w, h);
        assert!(is_dark_fade_frame(avg_b, p90_b));

        // Subtle scene with visible midtones (~80 luma) must pass
        let mut lit = vec![0u8; (w * h * 4) as usize];
        for px in lit.as_chunks_mut::<4>().0 {
            px[0] = 90;
            px[1] = 80;
            px[2] = 75;
            px[3] = 255;
        }
        let (avg_l, p90_l) = sample_bgra_luma_stats(&lit, w, h);
        assert!(!is_dark_fade_frame(avg_l, p90_l));

        // Seek candidates for a 20s video start >= 1.8s and include deeper fallbacks
        let cands = build_thumbnail_seek_candidates(200_000_000);
        assert!(cands[0] >= 18_000_000);
        assert!(cands.len() >= 3);

        // Short 2s clip starts at ~0.5s (25%) rather than past EOS
        let short_cands = build_thumbnail_seek_candidates(20_000_000);
        assert_eq!(short_cands[0], 5_000_000);
    }

    #[test]
    fn negotiated_matrix_and_range_are_independent_and_match_cpu_pixels() {
        let fallback = VideoColor::from_mf(1, 2);
        assert_eq!(VideoColor::default(), fallback);
        assert_eq!(VideoColor::from_mf(99, 99), fallback);
        assert_eq!(fallback.rgb(16, 128, 128), [0; 3]);
        assert_eq!(fallback.rgb(235, 128, 128), [255; 3]);
        assert_eq!(VideoColor::from_mf(0, 1).rgb(16, 128, 128), [16; 3]);
        let sd = VideoColor::from_mf(2, 0);
        assert_eq!(sd.rgb(81, 90, 240), [254, 0, 0]);
        assert_ne!(sd, fallback);
        assert_eq!(VideoColor::from_mf(4, 1), VideoColor::from_mf(5, 1));
        let mut pixels = [0; 16];
        convert_nv12_to_bgra(&[81, 81, 81, 81, 90, 240], 2, 2, 2, 2, &mut pixels, sd).unwrap();
        assert_eq!(&pixels[..4], &[0, 0, 254, 255]);
    }

    #[test]
    fn nv12_bt709_converts_white_black_and_pure_colors_accurately() {
        let w = 4u32;
        let h = 2u32;
        let stride = 8i32;
        let mut nv12 = vec![0u8; (stride as usize) * 3];

        for y in 0..2 {
            for x in 0..4 {
                nv12[y * 8 + x] = 235;
            }
        }
        let uv_off = 16;
        nv12[uv_off] = 128;
        nv12[uv_off + 1] = 128;
        nv12[uv_off + 2] = 128;
        nv12[uv_off + 3] = 128;

        let mut bgra = vec![0u8; (w * h * 4) as usize];
        convert_nv12_to_bgra_bt709(&nv12, w, h, stride, &mut bgra)
            .expect("NV12 conversion should succeed");

        for px in bgra.as_chunks::<4>().0 {
            assert!(px[0] >= 253 && px[1] >= 253 && px[2] >= 253 && px[3] == 255);
        }
    }

    #[test]
    fn nv12_aligned_plane_copy_respects_256_byte_gpu_alignment() {
        // 1920x1080 with 1088 padded slice height -> 2048-byte GPU row alignment
        let w = 1920u32;
        let h = 1080u32;
        let src_stride = 1920i32;
        let mut src = vec![42u8; 1920 * (1088 + 544)];
        let uv_start = 1920 * 1088;
        src[uv_start..uv_start + 1920 * 540].fill(130);

        let mut buf = VideoFrameBuffer::default();
        copy_nv12_to_aligned_planes(&src, w, h, 1088, src_stride, &mut buf)
            .expect("NV12 aligned copy should succeed");

        assert_eq!(buf.format, VideoPixelFormat::Nv12);
        assert_eq!(buf.primary_stride, 2048);
        assert_eq!(buf.uv_stride, 2048);
        assert_eq!(buf.uv_width, 960);
        assert_eq!(buf.uv_height, 540);
        assert_eq!(buf.primary.len(), 2048 * 1080);
        assert_eq!(buf.uv.len(), 2048 * 540);
        assert_eq!(buf.primary[0], 42);
        assert_eq!(buf.uv[0], 130);
    }

    #[test]
    fn audit_reader_reopen_requires_progress_before_another_retry() {
        let mut r = ReadRecovery::default();
        for _ in 0..3 { assert!(!r.failed().unwrap()); }
        assert!(r.failed().unwrap());
        for _ in 0..3 { assert!(!r.failed().unwrap()); }
        assert!(r.failed().is_err());
    }

    #[test]
    fn audit_pts_discontinuity_and_sleep_recover_at_normal_cadence() {
        let start = Instant::now();
        let frame = Duration::from_millis(40);
        let mut clock = PtsPacer::new(frame, start);
        clock.evaluate(0, start, false);
        // An hour-long discontinuity in a 25 fps stream must not sleep for an hour.
        let gap = 36_000_000_000;
        let PacerAction::Present { target_instant, .. } = clock.evaluate(gap, start, true)
            else { panic!("expected a new anchor") };
        assert!(target_instant <= start + frame);
        let wake = start + Duration::from_secs(7200);
        let PacerAction::Present { target_instant, .. } = clock.evaluate(gap + 400_000, wake, true)
            else { panic!("expected reanchor after sleep") };
        assert_eq!(target_instant, wake);
        let PacerAction::Present { target_instant, .. } = clock.evaluate(gap + 800_000, wake, true)
            else { panic!("expected normal cadence") };
        assert_eq!(target_instant, wake + frame);
    }

    #[test]
    fn recovering_vfr_clock_never_rewinds_after_duplicate_samples() {
        let now = Instant::now();
        let mut pacer = PtsPacer::new(Duration::from_millis(10), now);
        for (raw, expected) in [(0, 0), (0, 100_000), (30_000, 200_000), (410_000, 410_000)] {
            let PacerAction::Present { effective_pts_100ns, .. } = pacer.evaluate(raw, now, true)
            else {
                panic!("early samples should be scheduled");
            };
            assert_eq!(effective_pts_100ns, expected);
        }
        pacer.reset_for_loop(now);
        assert!(matches!(pacer.evaluate(0, now, true), PacerAction::Present { effective_pts_100ns: 0, .. }));
    }

    #[test]
    fn pts_pacer_maintains_realtime_and_drops_stale_frames() {
        let t0 = Instant::now();
        let frame_dur = Duration::from_nanos(16_666_667); // 60 fps
        let mut pacer = PtsPacer::new(frame_dur, t0);

        // Frame 0 arrives at t0
        match pacer.evaluate(0, t0, false) {
            PacerAction::Present { target_instant, .. } => assert_eq!(target_instant, t0),
            other => panic!("Expected Present for frame 0, got {other:?}"),
        }

        // Frame 1 (PTS = 16.67ms) decoded early at t0 + 4ms -> targets t0 + 16.67ms
        match pacer.evaluate(166_667, t0 + Duration::from_millis(4), true) {
            PacerAction::Present { target_instant, .. } => {
                let target_ms = target_instant.duration_since(t0).as_secs_f64() * 1000.0;
                assert!((target_ms - 16.6667).abs() < 0.05);
            }
            other => panic!("Expected Present for early frame 1, got {other:?}"),
        }

        // Frame 2 (PTS = 33.33ms) decoded way late at t0 + 70ms (> 1.5 frames behind) -> DropStale!
        match pacer.evaluate(333_333, t0 + Duration::from_millis(70), true) {
            PacerAction::DropStale { .. } => {}
            other => panic!("Expected DropStale for late frame 2, got {other:?}"),
        }
    }

    #[test]
    fn persistent_frame_conversion_errors_stop_but_transient_ones_recover() {
        let mut failures = 0;
        let bad = || Err(anyhow::anyhow!("empty frame"));
        for _ in 0..3 {
            track_conversion(&mut failures, bad()).unwrap();
        }
        track_conversion(&mut failures, Ok(())).unwrap();
        assert_eq!(failures, 0);
        for _ in 0..3 {
            track_conversion(&mut failures, bad()).unwrap();
        }
        assert!(track_conversion(&mut failures, bad()).is_err());
    }

    #[test]
    fn pts_pacer_scales_intervals_for_live_playback_speed() {
        let t0 = Instant::now();
        let frame_dur = Duration::from_nanos(16_666_667); // 60 fps source
        let mut pacer = PtsPacer::new(frame_dur, t0);

        // Anchor frame 0 at t0, then switch to 2.0x speed -> 33.33ms PTS delta schedules at ~16.67ms
        let _ = pacer.evaluate(0, t0, false);
        pacer.set_speed(2.0, t0);
        match pacer.evaluate(333_333, t0 + Duration::from_millis(2), true) {
            PacerAction::Present { target_instant, .. } => {
                let target_ms = target_instant.duration_since(t0).as_secs_f64() * 1000.0;
                assert!(
                    (target_ms - 16.6667).abs() < 0.2,
                    "Expected ~16.67ms at 2.0x speed, got {target_ms:.2}ms"
                );
            }
            other => panic!("Expected Present at 2.0x speed, got {other:?}"),
        }

        // Switch to 0.5x slow-motion -> +16.67ms PTS delta schedules at +33.33ms wall clock
        let t1 = t0 + Duration::from_millis(17);
        pacer.set_speed(0.5, t1);
        match pacer.evaluate(500_000, t1 + Duration::from_millis(2), true) {
            PacerAction::Present { target_instant, .. } => {
                let delta_ms = target_instant.duration_since(t1).as_secs_f64() * 1000.0;
                assert!(
                    (delta_ms - 33.3333).abs() < 0.2,
                    "Expected ~33.33ms at 0.5x speed, got {delta_ms:.2}ms"
                );
            }
            other => panic!("Expected Present at 0.5x speed, got {other:?}"),
        }
    }

    #[test]
    fn nv12_handles_odd_dimensions_and_padded_surface_height_without_panicking() {
        // Odd width=1, height=3, stride=1 (extreme edge case that previously indexed uv_row[1])
        let src_1x3 = vec![128u8; 5];
        let mut dst_1x3 = vec![0u8; 3 * 4];
        convert_nv12_to_bgra_bt709(&src_1x3, 1, 3, 1, &mut dst_1x3)
            .expect("1x3 NV12 must not panic");

        // Odd width=7, height=5 with padded surface_height=16
        let stride = 8usize;
        let surf_h = 16usize;
        let mut src_odd = vec![16u8; stride * (surf_h + 4)];
        // Fill Y rows 0..5 with white (235)
        for y in 0..5 {
            for x in 0..7 {
                src_odd[y * stride + x] = 235;
            }
        }
        // Fill UV plane at exact surface_height offset with neutral 128
        for b in &mut src_odd[stride * surf_h..] {
            *b = 128;
        }
        let mut dst_odd = vec![0u8; 7 * 5 * 4];
        convert_nv12_to_bgra(&src_odd, 7, 5, surf_h as u32, stride as i32, &mut dst_odd, VideoColor::default())
            .expect("odd padded NV12 must decode cleanly");
        for px in dst_odd.as_chunks::<4>().0 {
            assert!(px[0] >= 253 && px[1] >= 253 && px[2] >= 253 && px[3] == 255);
        }

        // Also test aligned GPU plane copy for odd dimensions
        let mut frame = VideoFrameBuffer::default();
        copy_nv12_to_aligned_planes(&src_odd, 7, 5, surf_h as u32, stride as i32, &mut frame)
            .expect("odd GPU aligned plane copy must succeed");
        assert_eq!(frame.width, 7);
        assert_eq!(frame.height, 5);
        assert_eq!(frame.uv_width, 4);
        assert_eq!(frame.uv_height, 3);
    }

    #[test]
    fn vertical_9_16_scaling_uv_math_stays_finite_across_fill_fit_stretch() {
        // Mirror shaders/video_blit.wgsl scaling math across extreme vertical 9:16 (1080x1920)
        // on 16:9 (2560x1440), ultrawide (3440x1440), and degenerate 0x0 surfaces.
        let compute_uv = |screen: (f32, f32), video: (f32, f32), mode: u32, inp: (f32, f32)| {
            let sa = screen.0.max(1.0) / screen.1.max(1.0);
            let va = video.0.max(1.0) / video.1.max(1.0);
            let mut u = inp.0;
            let mut v = inp.1;
            if mode == 0 {
                if sa > va {
                    v = (v - 0.5) * (va / sa) + 0.5;
                } else {
                    u = (u - 0.5) * (sa / va) + 0.5;
                }
            } else if mode == 1 {
                if sa > va {
                    u = (u - 0.5) * (sa / va) + 0.5;
                } else {
                    v = (v - 0.5) * (va / sa) + 0.5;
                }
            }
            (u, v)
        };

        for screen in [(2560.0, 1440.0), (3440.0, 1440.0), (0.0, 0.0)] {
            for mode in 0..=2u32 {
                for &pt in &[(0.0, 0.0), (0.5, 0.5), (1.0, 1.0)] {
                    let (u, v) = compute_uv(screen, (1080.0, 1920.0), mode, pt);
                    assert!(u.is_finite() && v.is_finite(), "non-finite UV for mode={mode}");
                }
            }
        }
        // Fill on 16:9 screen + 9:16 video crops vertically while filling horizontally [0..1]
        let (u0, v0) = compute_uv((2560.0, 1440.0), (1080.0, 1920.0), 0, (0.0, 0.0));
        let (u1, v1) = compute_uv((2560.0, 1440.0), (1080.0, 1920.0), 0, (1.0, 1.0));
        assert!((u0 - 0.0).abs() < 1e-5 && (u1 - 1.0).abs() < 1e-5);
        assert!(v0 > 0.3 && v1 < 0.7, "vertical Fill should center-crop Y");

        // Fit on 16:9 screen + 9:16 video pillarboxes horizontally (out-of-range X -> black bars)
        let (fu0, fv0) = compute_uv((2560.0, 1440.0), (1080.0, 1920.0), 1, (0.0, 0.0));
        assert!(fu0 < 0.0 && (fv0 - 0.0).abs() < 1e-5);

        // Ultrawide 21:9 video (2560x1080) on 16:9 monitor (2560x1440):
        // - Fill crops X symmetrically while keeping Y in [0..1]
        let (uw_u0, uw_v0) = compute_uv((2560.0, 1440.0), (2560.0, 1080.0), 0, (0.0, 0.0));
        let (uw_u1, uw_v1) = compute_uv((2560.0, 1440.0), (2560.0, 1080.0), 0, (1.0, 1.0));
        assert!(uw_u0 > 0.1 && uw_u1 < 0.9 && (uw_v0 - 0.0).abs() < 1e-5 && (uw_v1 - 1.0).abs() < 1e-5);
        // - Fit letterboxes top & bottom (out-of-range Y -> clean black bars, X exact [0..1])
        let (uf_u0, uf_v0) = compute_uv((2560.0, 1440.0), (2560.0, 1080.0), 1, (0.0, 0.0));
        assert!((uf_u0 - 0.0).abs() < 1e-5 && uf_v0 < 0.0);
        // - Stretch maps corners cleanly to [0..1]
        let (us_u0, us_v0) = compute_uv((2560.0, 1440.0), (2560.0, 1080.0), 2, (0.0, 0.0));
        let (us_u1, us_v1) = compute_uv((2560.0, 1440.0), (2560.0, 1080.0), 2, (1.0, 1.0));
        assert!((us_u0 - 0.0).abs() < 1e-5 && (us_v0 - 0.0).abs() < 1e-5);
        assert!((us_u1 - 1.0).abs() < 1e-5 && (us_v1 - 1.0).abs() < 1e-5);
    }

    #[test]
    fn pts_pacer_multi_loop_wrap_around_preserves_last_frame_duration_across_speeds() {
        let base_t = Instant::now();
        let frame_dur = Duration::from_nanos(33_333_333); // 30 fps
        for speed in [0.25f64, 1.0, 2.0] {
            let mut pacer = PtsPacer::new(frame_dur, base_t);
            let mut cursor = base_t;
            pacer.set_speed(speed, cursor);
            let eff_ms = (frame_dur.as_secs_f64() / speed) * 1000.0;

            // Simulate 4 complete 5-frame loops (3 loop wrap-arounds)
            let mut prev_target: Option<Instant> = None;
            for _loop_idx in 0..4 {
                for f in 0..5i64 {
                    let pts = f * 333_333;
                    match pacer.evaluate(pts, cursor, prev_target.is_some()) {
                        PacerAction::Present {
                            target_instant,
                            wall_offset,
                            ..
                        } => {
                            if let Some(prev) = prev_target {
                                let gap_ms =
                                    target_instant.duration_since(prev).as_secs_f64() * 1000.0;
                                assert!(
                                    (gap_ms - eff_ms).abs() < 1.5,
                                    "loop wrap stutter at speed={speed}x (expected ~{eff_ms:.1}ms, got {gap_ms:.1}ms)"
                                );
                            }
                            prev_target = Some(target_instant);
                            cursor = target_instant + Duration::from_millis(2);
                            pacer.on_presented(wall_offset);
                        }
                        other => panic!("Unexpected DropStale during clean loop at {speed}x: {other:?}"),
                    }
                }
                // EOS reached right after last frame -> seek to 0 & reset_for_loop
                pacer.reset_for_loop(cursor);
            }
        }
    }

    #[test]
    fn copy_rgb32_to_bgra_rejects_zero_dims_and_undersized_dst_without_panicking() {
        let src = vec![0xAAu8; 64];
        let mut tiny_dst = vec![0u8; 8];
        assert!(copy_rgb32_to_bgra(&src, 0, 4, 16, &mut tiny_dst).is_err());
        assert!(copy_rgb32_to_bgra(&src, 4, 0, 16, &mut tiny_dst).is_err());
        assert!(copy_rgb32_to_bgra(&src, 4, 4, 16, &mut tiny_dst).is_err());

        let mut ok_dst = vec![0u8; 64];
        assert!(copy_rgb32_to_bgra(&src, 4, 4, 16, &mut ok_dst).is_ok());
        assert_eq!(ok_dst[0], 0xAA);
    }

    #[test]
    fn repeated_pause_does_not_wake_or_reload_a_reader() {
        let decoder = VideoDecoder::start_with_options_paused(
            String::new(), 1., 0., 1., false, true,
        );
        for _ in 0..120 {
            decoder.set_paused(true);
            assert!(decoder.is_paused());
            assert!(decoder.is_reader_unloaded());
        }
    }

    #[test]
    fn live_trim_edits_publish_complete_seek_windows_while_paused() {
        let decoder = VideoDecoder::start_with_options_paused(
            String::new(), 1., 0., 1., false, true,
        );
        for (start, end) in [(0.8, 0.99), (0., 0.2), (0.1, 0.9999)] {
            decoder.set_trim_and_loop(start, end, false);
            let snapshot = decoder.shared.trim_bounds.load(Ordering::Acquire);
            assert_eq!(unpack_trim(snapshot), (start, end));
            assert!(decoder.is_reader_unloaded());
        }
    }

    #[test]
    fn near_full_length_trim_ends_before_eos() {
        let duration = 36_000_000_000;
        let (_, end) = compute_trim_window_100ns(duration, 0., 0.999);
        assert!(!reached_trim_end(end - 1, end, duration));
        assert!(reached_trim_end(end, end, duration));
        assert!(!reached_trim_end(duration, duration, duration));
        assert!(!reached_trim_end(0, 0, 0));
    }

    #[test]
    fn long_gop_resume_discards_frames_before_saved_position() {
        let resume = 90_000_000;
        let frame = 333_333;
        assert!(skip_seek_preroll(70_000_000, resume, frame));
        assert!(!skip_seek_preroll(resume - frame, resume, frame));
        assert!(!skip_seek_preroll(resume, resume, frame));
        assert!(!skip_seek_preroll(0, 0, frame));
    }

    #[test]
    fn trim_window_and_smooth_loop_fade_stay_smooth_and_bounded() {
        // 10-second video (100_000_000 100ns ticks), trimmed 20%..80% -> [2.0s, 8.0s]
        let dur = 100_000_000i64;
        let (s, e) = compute_trim_window_100ns(dur, 0.20, 0.80);
        assert!((s - 20_000_000).abs() <= 10, "unexpected start={s}");
        assert!((e - 80_000_000).abs() <= 10, "unexpected end={e}");

        // Zero duration yields safe (0, 0)
        assert_eq!(compute_trim_window_100ns(0, 0.2, 0.8), (0, 0));

        // Disabled smooth_loop always returns 1.0
        assert!((compute_smooth_loop_fade(s, s, e, false) - 1.0).abs() < 1e-5);
        assert!((compute_smooth_loop_fade(e, s, e, false) - 1.0).abs() < 1e-5);

        // Enabled smooth_loop fades smoothly at start and end edges, and stays 1.0 in middle
        let fade_edge = compute_smooth_loop_fade(s, s, e, true);
        let fade_mid_edge = compute_smooth_loop_fade(s + 1_750_000, s, e, true);
        let fade_center = compute_smooth_loop_fade(50_000_000, s, e, true);
        let fade_end_edge = compute_smooth_loop_fade(e, s, e, true);
        assert!(fade_edge < 0.25 && fade_edge > 0.05);
        assert!(fade_mid_edge > fade_edge && fade_mid_edge < 0.95);
        assert!((fade_center - 1.0).abs() < 1e-5);
        assert!((fade_end_edge - fade_edge).abs() < 1e-5);
    }

    #[test]
    fn gpu_loop_crossfade_timing_bounds_short_and_standard_clips() {
        assert_eq!(clamp_loop_crossfade_ms(0, 10_000), 0);
        assert_eq!(clamp_loop_crossfade_ms(500, 10_000), 500);
        assert_eq!(clamp_loop_crossfade_ms(1000, 10_000), 1000);
        assert_eq!(clamp_loop_crossfade_ms(2000, 10_000), 2000);
        // Unknown duration keeps requested duration up to 2000ms
        assert_eq!(clamp_loop_crossfade_ms(2000, 0), 2000);
        // Short 2.0s trimmed clip caps 2.0s crossfade at 45% (900ms) so blend completes before next wrap
        assert_eq!(clamp_loop_crossfade_ms(2000, 2_000), 900);
        // Ultra-short 0.3s clip disables crossfade (< 150ms budget) cleanly
        assert_eq!(clamp_loop_crossfade_ms(500, 300), 0);
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCountersWin {
        read_op_count: u64,
        write_op_count: u64,
        other_op_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCountersExWin {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    #[repr(C)]
    #[derive(Default, Copy, Clone)]
    struct FileTimeWin {
        low: u32,
        high: u32,
    }

    impl FileTimeWin {
        fn to_100ns(self) -> u64 {
            ((self.high as u64) << 32) | (self.low as u64)
        }
    }

    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessIoCounters(hprocess: isize, lp_io_counters: *mut IoCountersWin) -> i32;
        fn K32GetProcessMemoryInfo(
            hprocess: isize,
            ppsmem_counters: *mut ProcessMemoryCountersExWin,
            cb: u32,
        ) -> i32;
        fn GetProcessTimes(
            hprocess: isize,
            creation: *mut FileTimeWin,
            exit: *mut FileTimeWin,
            kernel: *mut FileTimeWin,
            user: *mut FileTimeWin,
        ) -> i32;
    }

    pub(crate) fn sample_proc_metrics() -> (f64, f64, u64, u64) {
        unsafe {
            let hp = GetCurrentProcess();
            let mut mem = ProcessMemoryCountersExWin {
                cb: std::mem::size_of::<ProcessMemoryCountersExWin>() as u32,
                ..Default::default()
            };
            let _ = K32GetProcessMemoryInfo(hp, &mut mem, mem.cb);
            let mut io = IoCountersWin::default();
            let _ = GetProcessIoCounters(hp, &mut io);
            let mut c = FileTimeWin::default();
            let mut e = FileTimeWin::default();
            let mut k = FileTimeWin::default();
            let mut u = FileTimeWin::default();
            let _ = GetProcessTimes(hp, &mut c, &mut e, &mut k, &mut u);
            let ws_mb = mem.working_set_size as f64 / (1024.0 * 1024.0);
            let priv_mb = mem.private_usage as f64 / (1024.0 * 1024.0);
            let cpu_100ns = k.to_100ns().saturating_add(u.to_100ns());
            (ws_mb, priv_mb, io.read_transfer_count, cpu_100ns)
        }
    }

    /// Live Bug #2 benchmark (strictly isolated in %TEMP% via OURWALLPAPER_BENCH_MP4).
    /// Verifies 4K hardware decoding, working-set drop on pause, 0.0 MB/s disk read during pause,
    /// ~0% CPU during pause, and seamless resume.
    #[test]
    #[ignore]
    fn bench_bug2_4k_decode_pause_unload_and_disk_io() {
        let path_str = std::env::var("OURWALLPAPER_BENCH_MP4")
            .expect("Set OURWALLPAPER_BENCH_MP4 to a temp 4K mp4 path");
        let path = std::path::PathBuf::from(&path_str);
        assert!(path.is_file(), "Missing benchmark video: {}", path.display());

        let (ws_start, priv_start, _, _) = sample_proc_metrics();
        println!("[BUG2-BENCH] START:   WS={ws_start:.1} MB | Priv={priv_start:.1} MB");

        let specs = probe_video_specs(&path_str).expect("probe_video_specs failed");
        let (ws_probe, priv_probe, _, _) = sample_proc_metrics();
        println!(
            "[BUG2-BENCH] PROBED:  WS={ws_probe:.1} MB | Priv={priv_probe:.1} MB | {}x{} @ {} fps | {:.1} MB | decoder={}",
            specs.width,
            specs.height,
            specs.fps,
            specs.file_size_bytes as f64 / (1024.0 * 1024.0),
            specs.decoder_desc
        );

        let dec = VideoDecoder::start_with_options(
            path_str.clone(),
            1.0,
            crate::config::MIN_TRIM_START,
            crate::config::MAX_TRIM_END,
            false,
        );

        // Wait for playback to warm up and decode real frames
        let mut frame = VideoFrameBuffer::default();
        let mut last_seq = 0u64;
        let t_warm = Instant::now();
        while last_seq < 15 && t_warm.elapsed() < Duration::from_secs(6) {
            if let Some(err) = dec.last_error() {
                panic!("Decoder fatal error during warmup: {err}");
            }
            let _ = dec.take_if_newer(&mut last_seq, &mut frame);
            std::thread::sleep(Duration::from_millis(12));
        }
        assert!(last_seq >= 15, "Expected >=15 decoded frames, got {last_seq}");
        assert_eq!(frame.width, specs.width);
        assert_eq!(frame.height, specs.height);
        println!("[BUG2-BENCH] Active decoder label: {}", dec.decoder_label());

        // Measure ACTIVE playback for 2.0s (also verify monotonic PTS on B-frame streams!)
        let (_, _, io0, cpu0) = sample_proc_metrics();
        let active_start = Instant::now();
        let start_seq = last_seq;
        let mut prev_pts: Option<i64> = None;
        let mut pts_regressions = 0u32;
        while active_start.elapsed() < Duration::from_secs(2) {
            if dec.take_if_newer(&mut last_seq, &mut frame) {
                if let Some(pp) = prev_pts
                    && frame.pts_100ns < pp
                    && pp - frame.pts_100ns < 10_000_000
                {
                    pts_regressions += 1;
                }
                prev_pts = Some(frame.pts_100ns);
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        let active_secs = active_start.elapsed().as_secs_f64();
        let (ws_active, priv_active, io1, cpu1) = sample_proc_metrics();
        let active_disk_mb_s = (io1.saturating_sub(io0) as f64 / (1024.0 * 1024.0)) / active_secs;
        let active_cpu_pct =
            ((cpu1.saturating_sub(cpu0) as f64) * 1e-7 / active_secs) * 100.0;
        let active_fps = (last_seq.saturating_sub(start_seq) as f64) / active_secs;
        println!(
            "[BUG2-BENCH] ACTIVE:  WS={ws_active:.1} MB | Priv={priv_active:.1} MB | Disk={active_disk_mb_s:.2} MB/s | CPU={active_cpu_pct:.1}% (1-core eq) | Decoded={active_fps:.1} fps | Dropped={} | PtsRegressions={pts_regressions}",
            dec.dropped_frames()
        );
        assert_eq!(pts_regressions, 0, "Detected out-of-order PTS frames under MF_LOW_LATENCY!");

        // PAUSE (exact daemon sequence: set_paused + clear frame_buf + wait_until_unloaded + trim)
        dec.set_paused(true);
        frame.clear_and_shrink();
        let unloaded = dec.wait_until_unloaded(Duration::from_millis(800));
        assert!(unloaded, "VideoDecoder failed to unload IMFSourceReader on pause!");
        crate::platform::win32_desktop::trim_working_set();
        std::thread::sleep(Duration::from_millis(250));

        // Measure PAUSED steady state for 2.0s
        let (ws_p0, priv_p0, pio0, pcpu0) = sample_proc_metrics();
        let pause_start = Instant::now();
        std::thread::sleep(Duration::from_secs(2));
        let pause_secs = pause_start.elapsed().as_secs_f64();
        let (ws_paused, priv_paused, pio1, pcpu1) = sample_proc_metrics();
        let paused_disk_bytes = pio1.saturating_sub(pio0);
        let paused_disk_mb_s = (paused_disk_bytes as f64 / (1024.0 * 1024.0)) / pause_secs;
        let paused_cpu_pct =
            ((pcpu1.saturating_sub(pcpu0) as f64) * 1e-7 / pause_secs) * 100.0;
        println!(
            "[BUG2-BENCH] PAUSED:  WS={ws_paused:.1} MB (was {ws_p0:.1}) | Priv={priv_paused:.1} MB (was {priv_p0:.1}) | Disk={paused_disk_mb_s:.4} MB/s ({paused_disk_bytes} bytes) | CPU={paused_cpu_pct:.2}%"
        );

        assert_eq!(
            paused_disk_bytes, 0,
            "Paused decoder must read 0 bytes from disk!"
        );
        assert!(
            paused_cpu_pct < 1.0,
            "Paused decoder CPU must be ~0%, got {paused_cpu_pct:.2}%"
        );

        // RESUME and verify frames immediately continue without error
        dec.set_paused(false);
        let resume_seq0 = last_seq;
        let t_res = Instant::now();
        while last_seq < resume_seq0 + 10 && t_res.elapsed() < Duration::from_secs(4) {
            if let Some(err) = dec.last_error() {
                panic!("Decoder fatal error after resume: {err}");
            }
            let _ = dec.take_if_newer(&mut last_seq, &mut frame);
            std::thread::sleep(Duration::from_millis(12));
        }
        println!(
            "[BUG2-BENCH] RESUMED: {} frames in {:.0}ms | unloaded={}",
            last_seq.saturating_sub(resume_seq0),
            t_res.elapsed().as_secs_f64() * 1000.0,
            dec.is_reader_unloaded()
        );
        assert!(
            last_seq >= resume_seq0 + 10,
            "Decoder failed to resume smoothly after unload"
        );

        drop(dec);
        frame.clear_and_shrink();
        crate::platform::win32_desktop::trim_working_set();
        std::thread::sleep(Duration::from_millis(250));
        let (ws_drop, priv_drop, _, _) = sample_proc_metrics();
        println!("[BUG2-BENCH] DROPPED: WS={ws_drop:.1} MB | Priv={priv_drop:.1} MB");
    }

    /// Live Bug #3 benchmark (strictly isolated in %TEMP% via OURWALLPAPER_BENCH_BIG_MP4).
    /// Opens a real 520+ MB playable video simultaneously in VideoDecoder and HoverPreviewController,
    /// verifies UI handoff + daemon detach stay non-blocking (< 15ms), and verifies clean deletion
    /// on the background thread with zero OS Error 32 sharing violations.
    #[test]
    #[ignore]
    fn bench_bug3_520mb_active_video_nonblocking_delete() {
        let path_str = std::env::var("OURWALLPAPER_BENCH_BIG_MP4")
            .expect("Set OURWALLPAPER_BENCH_BIG_MP4 to a temp 520+ MB mp4 path");
        let path = std::path::PathBuf::from(&path_str);
        assert!(path.is_file(), "Missing big benchmark video: {}", path.display());
        let file_mb = std::fs::metadata(&path).unwrap().len() as f64 / (1024.0 * 1024.0);
        assert!(file_mb >= 500.0, "Expected >=500 MB file, got {file_mb:.1} MB");

        // 1. Start active daemon-style VideoDecoder on the 520+ MB file
        let dec = VideoDecoder::start_with_options(
            path_str.clone(),
            1.0,
            crate::config::MIN_TRIM_START,
            crate::config::MAX_TRIM_END,
            false,
        );
        let mut frame = VideoFrameBuffer::default();
        let t0 = Instant::now();
        let mut seq = 0u64;
        while seq < 5 && t0.elapsed() < Duration::from_secs(5) {
            let _ = dec.take_if_newer(&mut seq, &mut frame);
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(seq >= 5, "Big 520MB video failed to decode initial frames");

        // 2. Also hold a second concurrent Media Foundation reader (simulating HoverPreviewController!)
        let preview_dec = VideoDecoder::start_with_options(
            path_str.clone(),
            1.0,
            crate::config::MIN_TRIM_START,
            crate::config::MAX_TRIM_END,
            false,
        );
        std::thread::sleep(Duration::from_millis(250));

        // 3. Measure non-blocking UI/daemon detach latency (moving handles onto background thread)
        let mut hover_ctrl = crate::engine::hover_preview::HoverPreviewController::new();
        let t_ui = Instant::now();
        let preview_handles = hover_ctrl.take_workers_for_background_join();
        let ui_handoff_ms = t_ui.elapsed().as_secs_f64() * 1000.0;

        let t_detach = Instant::now();
        let bg_delete = std::thread::spawn(move || {
            for h in preview_handles {
                let _ = h.join();
            }
            // Drop both active MF readers off-thread, then delete the 520+ MB file
            drop(preview_dec);
            drop(dec);
            crate::config::delete_path_for_user(&path, false, false)
        });
        let daemon_detach_ms = t_detach.elapsed().as_secs_f64() * 1000.0;

        let bg_res = bg_delete.join().expect("background delete thread panicked");
        let total_bg_ms = t_detach.elapsed().as_secs_f64() * 1000.0;

        println!(
            "[BUG3-BENCH] File={file_mb:.1} MB | UI handoff={ui_handoff_ms:.3} ms | Daemon detach={daemon_detach_ms:.3} ms | Total bg teardown+delete={total_bg_ms:.1} ms | Result={bg_res:?}"
        );
        assert!(ui_handoff_ms < 10.0, "UI handoff blocked: {ui_handoff_ms:.2} ms");
        assert!(daemon_detach_ms < 15.0, "Daemon detach blocked: {daemon_detach_ms:.2} ms");
        assert!(bg_res.is_ok(), "Delete failed with sharing error: {bg_res:?}");
        assert!(
            !std::path::PathBuf::from(&path_str).exists(),
            "520 MB file still exists after delete"
        );
    }
}
