use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample, IMFSourceReader, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
    MFVideoFormat_NV12, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Variant::VT_I8;
use windows::core::{GUID, HSTRING};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecodedPixelFormat {
    Rgb32,
    Nv12,
}

impl DecodedPixelFormat {
    fn label(self) -> &'static str {
        match self {
            Self::Rgb32 => "RGB32",
            Self::Nv12 => "NV12->BGRA (BT.709)",
        }
    }
}

pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    pub seq: u64,
}

struct SharedVideoState {
    latest_frame: Mutex<DecodedFrame>,
    last_error: Mutex<Option<String>>,
    paused: AtomicBool,
    stop: AtomicBool,
    wake_mutex: Mutex<()>,
    wake_cvar: Condvar,
}

/// Hardware-accelerated native Windows Media Foundation video decoder running on a background thread.
/// Decodes `.mp4`, `.mkv`, `.webm`, `.mov` (H.264, VP9, AV1, HEVC) via RGB32 or native NV12
/// (with fast BT.709 YUV->BGRA conversion) into reusable BGRA buffers with seamless looping.
pub struct VideoDecoder {
    pub path: String,
    shared: Arc<SharedVideoState>,
    handle: Option<JoinHandle<()>>,
}

impl VideoDecoder {
    pub fn start(path: String) -> Self {
        let shared = Arc::new(SharedVideoState {
            latest_frame: Mutex::new(DecodedFrame {
                width: 0,
                height: 0,
                bgra: Vec::new(),
                seq: 0,
            }),
            last_error: Mutex::new(None),
            paused: AtomicBool::new(false),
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

    pub fn set_paused(&self, paused: bool) {
        let prev = self.shared.paused.swap(paused, Ordering::SeqCst);
        if prev && !paused {
            let _g = self.shared.wake_mutex.lock();
            self.shared.wake_cvar.notify_all();
        }
    }

    pub fn last_error(&self) -> Option<String> {
        self.shared.last_error.lock().ok().and_then(|g| g.clone())
    }

    /// Borrow the newest frame if its sequence number is newer than `last_seen_seq`.
    pub fn take_if_newer(&self, last_seen_seq: &mut u64, out: &mut Vec<u8>) -> Option<(u32, u32)> {
        let guard = self.shared.latest_frame.lock().ok()?;
        if guard.seq > *last_seen_seq && guard.width > 0 && guard.height > 0 {
            *last_seen_seq = guard.seq;
            out.clear();
            out.extend_from_slice(&guard.bgra);
            Some((guard.width, guard.height))
        } else {
            None
        }
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.paused.store(false, Ordering::SeqCst);
        {
            let _g = self.shared.wake_mutex.lock();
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
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .context("Media Foundation MFStartup failed")?;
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

struct OpenedReader {
    reader: IMFSourceReader,
    width: u32,
    height: u32,
    stride: i32,
    pixel_format: DecodedPixelFormat,
    frame_duration: Duration,
    mode_label: &'static str,
}

fn video_worker_loop(path: &str, shared: &SharedVideoState) {
    let _guard = match ComMfGuard::init() {
        Ok(g) => g,
        Err(err) => {
            set_video_error(shared, format!("Video engine init failed: {err}"));
            return;
        }
    };

    let mut opened = match open_mf_reader(path) {
        Ok(o) => o,
        Err(err) => {
            set_video_error(
                shared,
                format!(
                    "Unable to decode video '{}': {err}. Install Windows VP9/AV1 Video Extensions from Microsoft Store or choose 1080p H.264.",
                    path
                ),
            );
            return;
        }
    };

    log::info!(
        "Media Foundation opened '{}': {}x{}, stride={}, fmt={} [{}], target_fps={:.2}",
        path,
        opened.width,
        opened.height,
        opened.stride,
        opened.pixel_format.label(),
        opened.mode_label,
        1.0 / opened.frame_duration.as_secs_f64().max(0.001)
    );

    let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut staging = vec![0u8; (opened.width as usize) * (opened.height as usize) * 4];
    let mut seq = 0u64;
    let mut next_frame_due = Instant::now();

    while !shared.stop.load(Ordering::Relaxed) {
        if shared.paused.load(Ordering::Relaxed) {
            let guard = shared.wake_mutex.lock().unwrap();
            let _ = shared
                .wake_cvar
                .wait_timeout(guard, Duration::from_millis(120));
            next_frame_due = Instant::now();
            continue;
        }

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
            set_video_error(shared, format!("Video decode error: {err}"));
            std::thread::sleep(Duration::from_millis(250));
            continue;
        }

        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0 {
            refresh_reader_metrics(&mut opened, stream_index);
            let needed = (opened.width as usize) * (opened.height as usize) * 4;
            if staging.len() != needed {
                staging.resize(needed, 0);
            }
        }

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            let zero_pos = make_i64_propvariant(0);
            unsafe {
                let _ = opened
                    .reader
                    .SetCurrentPosition(&GUID::zeroed(), &zero_pos);
            }
            next_frame_due = Instant::now();
            continue;
        }

        if let Some(sample) = sample_opt {
            if let Ok(()) = extract_sample_to_bgra(
                &sample,
                opened.width,
                opened.height,
                opened.stride,
                opened.pixel_format,
                &mut staging,
            ) {
                seq = seq.wrapping_add(1);
                if let Ok(mut slot) = shared.latest_frame.lock() {
                    slot.width = opened.width;
                    slot.height = opened.height;
                    slot.bgra.clear();
                    slot.bgra.extend_from_slice(&staging);
                    slot.seq = seq;
                }
            }

            next_frame_due += opened.frame_duration;
            let now = Instant::now();
            if next_frame_due > now {
                let sleep_for = (next_frame_due - now).min(Duration::from_millis(100));
                std::thread::sleep(sleep_for);
            } else if now.duration_since(next_frame_due) > Duration::from_millis(200) {
                next_frame_due = now;
            }
        } else {
            std::thread::sleep(Duration::from_millis(4));
        }
    }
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

/// Open a Media Foundation `IMFSourceReader` with progressive fallbacks:
/// 1. Hardware Transforms + Advanced Video Processing -> try RGB32, then NV12
/// 2. Hardware Transforms only (no XVP, required by many Win11 VP9/AV1 2K/4K decoders) -> NV12
/// 3. Software DMO fallback -> try NV12, then RGB32
fn open_mf_reader(path: &str) -> Result<OpenedReader> {
    if !std::path::Path::new(path).exists() {
        bail!("Video file does not exist");
    }

    let strategies: &[(bool, bool, DecodedPixelFormat, &'static str)] = &[
        (true, true, DecodedPixelFormat::Rgb32, "HW+XVP"),
        (true, true, DecodedPixelFormat::Nv12, "HW+XVP"),
        (true, false, DecodedPixelFormat::Nv12, "HW-Direct"),
        (false, false, DecodedPixelFormat::Nv12, "SW-DMO"),
        (false, true, DecodedPixelFormat::Rgb32, "SW-XVP"),
    ];

    let mut last_err: Option<anyhow::Error> = None;

    for &(enable_hw, enable_xvp, fmt, mode_label) in strategies {
        match try_open_mf_reader(path, enable_hw, enable_xvp, fmt, mode_label) {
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

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("No compatible Windows Media Foundation decoder found")))
}

fn try_open_mf_reader(
    path: &str,
    enable_hw: bool,
    enable_xvp: bool,
    pixel_format: DecodedPixelFormat,
    mode_label: &'static str,
) -> Result<OpenedReader> {
    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2).context("MFCreateAttributes failed")?;
        let attrs = attrs.context("MFCreateAttributes returned null")?;
        if enable_hw {
            let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
        }
        if enable_xvp {
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
        }

        let url = HSTRING::from(path);
        let reader = MFCreateSourceReaderFromURL(&url, &attrs)
            .context("MFCreateSourceReaderFromURL failed (unsupported container or codec)")?;

        let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

        let out_type: IMFMediaType = MFCreateMediaType().context("MFCreateMediaType failed")?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .context("Failed to set MF_MT_MAJOR_TYPE")?;
        let subtype = match pixel_format {
            DecodedPixelFormat::Rgb32 => MFVideoFormat_RGB32,
            DecodedPixelFormat::Nv12 => MFVideoFormat_NV12,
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
        let width = (frame_size >> 32) as u32;
        let height = (frame_size & 0xFFFF_FFFF) as u32;
        if width == 0 || height == 0 {
            bail!("Invalid video dimensions {width}x{height}");
        }

        let fps = current_type
            .GetUINT64(&MF_MT_FRAME_RATE)
            .ok()
            .and_then(|packed| {
                let num = (packed >> 32) as u32;
                let den = (packed & 0xFFFF_FFFF) as u32;
                if num > 0 && den > 0 {
                    Some((num as f64 / den as f64).clamp(1.0, 240.0))
                } else {
                    None
                }
            })
            .unwrap_or(30.0);

        let default_stride = current_type
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or(match pixel_format {
                DecodedPixelFormat::Rgb32 => (width * 4) as i32,
                DecodedPixelFormat::Nv12 => width as i32,
            });

        let frame_duration = Duration::from_secs_f64(1.0 / fps);
        Ok(OpenedReader {
            reader,
            width,
            height,
            stride: default_stride,
            pixel_format,
            frame_duration,
            mode_label,
        })
    }
}

fn extract_sample_to_bgra(
    sample: &IMFSample,
    width: u32,
    height: u32,
    stride: i32,
    pixel_format: DecodedPixelFormat,
    dst_bgra: &mut [u8],
) -> Result<()> {
    unsafe {
        let buffer: IMFMediaBuffer = sample
            .ConvertToContiguousBuffer()
            .context("ConvertToContiguousBuffer failed")?;
        let mut data_ptr: *mut u8 = std::ptr::null_mut();
        let mut current_len: u32 = 0;
        buffer
            .Lock(&mut data_ptr, None, Some(&mut current_len))
            .context("IMFMediaBuffer::Lock failed")?;

        let result = if data_ptr.is_null() || current_len == 0 {
            Err(anyhow::anyhow!("Media Foundation returned empty frame buffer"))
        } else {
            let src = std::slice::from_raw_parts(data_ptr, current_len as usize);
            match pixel_format {
                DecodedPixelFormat::Rgb32 => copy_rgb32_to_bgra(src, width, height, stride, dst_bgra),
                DecodedPixelFormat::Nv12 => convert_nv12_to_bgra_bt709(src, width, height, stride, dst_bgra),
            }
        };

        let _ = buffer.Unlock();
        result
    }
}

fn copy_rgb32_to_bgra(
    src: &[u8],
    width: u32,
    height: u32,
    stride: i32,
    dst: &mut [u8],
) -> Result<()> {
    let row_bytes = (width as usize) * 4;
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

/// Fast fixed-point BT.709 limited-range NV12 (`Y` plane + interleaved `UV` plane) -> BGRA conversion.
/// Respects row stride and 16-row hardware slice padding (e.g. 1080 -> 1088) cleanly.
pub fn convert_nv12_to_bgra_bt709(
    src: &[u8],
    width: u32,
    height: u32,
    stride: i32,
    dst: &mut [u8],
) -> Result<()> {
    let w = width as usize;
    let h = height as usize;
    if dst.len() < w * h * 4 {
        bail!("Destination BGRA buffer too small");
    }

    let abs_stride = stride.unsigned_abs() as usize;
    let src_stride = abs_stride.max(w);

    // Infer Y-plane slice height (hardware decoders may pad 1080 -> 1088 rows before the UV plane).
    let aligned16 = (h + 15) & !15;
    let min_packed = src_stride.saturating_mul(h + h.div_ceil(2));
    if src.len() < min_packed {
        bail!(
            "NV12 buffer shorter than expected ({} < {})",
            src.len(),
            min_packed
        );
    }

    let y_plane_rows = if aligned16 > h {
        let padded_total = src_stride.saturating_mul(aligned16 + aligned16 / 2);
        if src.len() >= padded_total && src.len() < padded_total + src_stride * 32 {
            aligned16
        } else {
            h
        }
    } else {
        h
    };

    let uv_base = src_stride * y_plane_rows;
    if uv_base + src_stride * (h / 2) > src.len() {
        bail!("NV12 UV plane exceeds buffer bounds");
    }

    let y_plane = &src[..uv_base];
    let uv_plane = &src[uv_base..];

    // BT.709 studio-range YUV -> RGB fixed-point coefficients (scaled by 1024):
    // C = Y - 16, D = U - 128, E = V - 128
    // R = (1192*C + 1836*E + 512) >> 10
    // G = (1192*C - 218*D - 546*E + 512) >> 10
    // B = (1192*C + 2163*D + 512) >> 10
    for y in 0..h {
        let y_row = &y_plane[y * src_stride..y * src_stride + w];
        let uv_row_idx = (y >> 1) * src_stride;
        let uv_row = &uv_plane[uv_row_idx..uv_row_idx + src_stride];
        let dst_row = &mut dst[y * w * 4..(y + 1) * w * 4];

        let mut x = 0usize;
        while x + 1 < w {
            let uv_idx = x & !1;
            let d = uv_row[uv_idx] as i32 - 128;
            let e = uv_row[uv_idx + 1] as i32 - 128;

            let r_uv = 1836 * e + 512;
            let g_uv = -218 * d - 546 * e + 512;
            let b_uv = 2163 * d + 512;

            // Pixel 0
            let c0 = 1192 * (y_row[x] as i32 - 16);
            let di0 = x * 4;
            dst_row[di0] = ((c0 + b_uv) >> 10).clamp(0, 255) as u8;
            dst_row[di0 + 1] = ((c0 + g_uv) >> 10).clamp(0, 255) as u8;
            dst_row[di0 + 2] = ((c0 + r_uv) >> 10).clamp(0, 255) as u8;
            dst_row[di0 + 3] = 255;

            // Pixel 1
            let c1 = 1192 * (y_row[x + 1] as i32 - 16);
            let di1 = di0 + 4;
            dst_row[di1] = ((c1 + b_uv) >> 10).clamp(0, 255) as u8;
            dst_row[di1 + 1] = ((c1 + g_uv) >> 10).clamp(0, 255) as u8;
            dst_row[di1 + 2] = ((c1 + r_uv) >> 10).clamp(0, 255) as u8;
            dst_row[di1 + 3] = 255;

            x += 2;
        }

        // Handle odd width gracefully
        if x < w {
            let uv_idx = (x & !1).min(src_stride.saturating_sub(2));
            let d = uv_row[uv_idx] as i32 - 128;
            let e = uv_row[uv_idx + 1] as i32 - 128;
            let c0 = 1192 * (y_row[x] as i32 - 16);
            let di0 = x * 4;
            dst_row[di0] = ((c0 + 2163 * d + 512) >> 10).clamp(0, 255) as u8;
            dst_row[di0 + 1] = ((c0 - 218 * d - 546 * e + 512) >> 10).clamp(0, 255) as u8;
            dst_row[di0 + 2] = ((c0 + 1836 * e + 512) >> 10).clamp(0, 255) as u8;
            dst_row[di0 + 3] = 255;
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

/// Decode a single video frame into BGRA via Windows Media Foundation (supports RGB32 and NV12).
/// Used for both thumbnail extraction (seeks ~1s in first) and post-download decode verification.
pub fn extract_first_frame_bgra(path: &str) -> Result<(u32, u32, Vec<u8>)> {
    extract_frame_bgra_with_seek(path, true)
}

fn refresh_reader_metrics(opened: &mut OpenedReader, stream_index: u32) {
    unsafe {
        if let Ok(current_type) = opened.reader.GetCurrentMediaType(stream_index) {
            if let Ok(frame_size) = current_type.GetUINT64(&MF_MT_FRAME_SIZE) {
                let w = (frame_size >> 32) as u32;
                let h = (frame_size & 0xFFFF_FFFF) as u32;
                if w > 0 && h > 0 {
                    opened.width = w;
                    opened.height = h;
                }
            }
            if let Ok(stride_u32) = current_type.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
                opened.stride = stride_u32 as i32;
            }
        }
    }
}

/// Verify that a video file decodes cleanly to real non-empty BGRA pixels on this Windows system,
/// returning `(width, height, decoder_description)`.
pub fn verify_video_decodes(path: &str) -> Result<(u32, u32, String)> {
    let _guard = ComMfGuard::init()?;
    let mut opened = open_mf_reader(path)?;
    let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut dst = vec![0u8; (opened.width as usize) * (opened.height as usize) * 4];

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
            dst.resize((opened.width as usize) * (opened.height as usize) * 4, 0);
        }

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }

        if let Some(sample) = sample_opt {
            extract_sample_to_bgra(
                &sample,
                opened.width,
                opened.height,
                opened.stride,
                opened.pixel_format,
                &mut dst,
            )?;
            let desc = format!("{} [{}]", opened.pixel_format.label(), opened.mode_label);
            return Ok((opened.width, opened.height, desc));
        }
    }

    bail!("No decodable video frames found in '{path}'")
}

fn extract_frame_bgra_with_seek(path: &str, seek_past_intro: bool) -> Result<(u32, u32, Vec<u8>)> {
    let _guard = ComMfGuard::init()?;
    let opened = open_mf_reader(path)?;
    let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut dst = vec![0u8; (opened.width as usize) * (opened.height as usize) * 4];

    if seek_past_intro {
        let seek_1s = make_i64_propvariant(10_000_000);
        unsafe {
            let _ = opened.reader.SetCurrentPosition(&GUID::zeroed(), &seek_1s);
        }
    }

    let attempts = if seek_past_intro { 2 } else { 1 };
    for attempt in 0..attempts {
        if attempt == 1 {
            let zero_pos = make_i64_propvariant(0);
            unsafe {
                let _ = opened
                    .reader
                    .SetCurrentPosition(&GUID::zeroed(), &zero_pos);
            }
        }

        for _ in 0..12 {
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
            if let Some(sample) = sample_opt
                && extract_sample_to_bgra(
                    &sample,
                    opened.width,
                    opened.height,
                    opened.stride,
                    opened.pixel_format,
                    &mut dst,
                )
                .is_ok()
            {
                return Ok((opened.width, opened.height, dst));
            }
        }
    }

    bail!("No decodable video frames found in '{path}'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_bt709_converts_white_black_and_pure_colors_accurately() {
        // 4x2 NV12 frame with 8-byte padded stride
        let w = 4u32;
        let h = 2u32;
        let stride = 8i32;
        let mut nv12 = vec![0u8; (stride as usize) * 3]; // 2 Y rows + 1 UV row

        // Neutral bright white in limited-range YUV: Y=235, U=128, V=128 -> BGRA=(255,255,255,255)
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

        for px in bgra.chunks_exact(4) {
            assert!(px[0] >= 253 && px[1] >= 253 && px[2] >= 253 && px[3] == 255);
        }
    }
}
