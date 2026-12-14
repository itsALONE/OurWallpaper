use anyhow::{Context, Result, bail};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaBuffer, IMFMediaType, IMFSample, IMFSourceReader, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
    MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Video,
    MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Variant::VT_I8;
use windows::core::{GUID, HSTRING};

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
/// Decodes `.mp4`, `.mkv`, `.webm`, `.mov` directly into reusable BGRA buffers with seamless looping.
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

fn video_worker_loop(path: &str, shared: &SharedVideoState) {
    let _guard = match ComMfGuard::init() {
        Ok(g) => g,
        Err(err) => {
            set_video_error(shared, format!("Video engine init failed: {err}"));
            return;
        }
    };

    let (reader, width, height, stride, frame_duration) = match open_mf_reader(path) {
        Ok(tuple) => tuple,
        Err(err) => {
            set_video_error(
                shared,
                format!(
                    "Unable to decode video '{}': {err}. Ensure Windows has the required codec (e.g. HEVC/VP9/AV1 extension from Microsoft Store for MKV/WebM).",
                    path
                ),
            );
            return;
        }
    };

    log::info!(
        "Media Foundation opened '{}': {}x{}, stride={}, target_fps={:.2}",
        path,
        width,
        height,
        stride,
        1.0 / frame_duration.as_secs_f64().max(0.001)
    );

    let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let frame_bytes = (width as usize) * (height as usize) * 4;
    let mut staging = vec![0u8; frame_bytes];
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
            reader.ReadSample(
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

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            // Seamless loop back to timestamp 0 (VT_I8 = 0 in 100ns units).
            let zero_pos = PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_I8,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: PROPVARIANT_0_0_0 { hVal: 0 },
                    }),
                },
            };
            unsafe {
                let _ = reader.SetCurrentPosition(&GUID::zeroed(), &zero_pos);
            }
            next_frame_due = Instant::now();
            continue;
        }

        if let Some(sample) = sample_opt {
            if let Ok(()) = extract_bgra_frame(&sample, width, height, stride, &mut staging) {
                seq = seq.wrapping_add(1);
                if let Ok(mut slot) = shared.latest_frame.lock() {
                    slot.width = width;
                    slot.height = height;
                    slot.bgra.clear();
                    slot.bgra.extend_from_slice(&staging);
                    slot.seq = seq;
                }
            }

            next_frame_due += frame_duration;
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

fn open_mf_reader(path: &str) -> Result<(IMFSourceReader, u32, u32, i32, Duration)> {
    if !std::path::Path::new(path).exists() {
        bail!("Video file does not exist");
    }

    unsafe {
        let mut attrs: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs, 2).context("MFCreateAttributes failed")?;
        let attrs = attrs.context("MFCreateAttributes returned null")?;
        attrs
            .SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)
            .context("Failed to enable MF hardware transforms")?;
        attrs
            .SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
            .context("Failed to enable MF advanced video processing")?;

        let url = HSTRING::from(path);
        let reader = MFCreateSourceReaderFromURL(&url, &attrs)
            .context("MFCreateSourceReaderFromURL failed (unsupported container or codec)")?;

        let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

        let out_type: IMFMediaType =
            MFCreateMediaType().context("MFCreateMediaType failed")?;
        out_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .context("Failed to set MF_MT_MAJOR_TYPE")?;
        out_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .context("Failed to set MFVideoFormat_RGB32")?;

        reader
            .SetCurrentMediaType(stream_index, None, &out_type)
            .context("Codec cannot convert stream to RGB32/BGRA")?;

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
            .unwrap_or((width * 4) as i32);

        let frame_duration = Duration::from_secs_f64(1.0 / fps);
        Ok((reader, width, height, default_stride, frame_duration))
    }
}

fn extract_bgra_frame(
    sample: &IMFSample,
    width: u32,
    height: u32,
    stride: i32,
    dst: &mut [u8],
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

        let row_bytes = (width as usize) * 4;
        let abs_stride = stride.unsigned_abs() as usize;
        let src_stride = if abs_stride >= row_bytes {
            abs_stride
        } else {
            row_bytes
        };

        let required = src_stride.saturating_mul(height as usize);
        let result = if !data_ptr.is_null() && (current_len as usize) >= required {
            let src_slice = std::slice::from_raw_parts(data_ptr, current_len as usize);
            if stride >= 0 {
                for y in 0..(height as usize) {
                    let s0 = y * src_stride;
                    let d0 = y * row_bytes;
                    dst[d0..d0 + row_bytes].copy_from_slice(&src_slice[s0..s0 + row_bytes]);
                }
            } else {
                // Bottom-up DIB layout -> flip vertically to top-down BGRA texture.
                for y in 0..(height as usize) {
                    let src_y = (height as usize) - 1 - y;
                    let s0 = src_y * src_stride;
                    let d0 = y * row_bytes;
                    dst[d0..d0 + row_bytes].copy_from_slice(&src_slice[s0..s0 + row_bytes]);
                }
            }
            Ok(())
        } else {
            Err(anyhow::anyhow!("Media Foundation buffer shorter than expected"))
        };

        let _ = buffer.Unlock();
        result
    }
}

fn set_video_error(shared: &SharedVideoState, msg: String) {
    log::warn!("{msg}");
    if let Ok(mut g) = shared.last_error.lock() {
        *g = Some(msg);
    }
}

/// Extract a single preview frame (BGRA pixels) from a local/downloaded video using Media Foundation.
/// Seeks ~1.0s in to skip black intro frames, falling back to the very first frame for short clips.
pub fn extract_first_frame_bgra(path: &str) -> Result<(u32, u32, Vec<u8>)> {
    let _guard = ComMfGuard::init()?;
    let (reader, width, height, stride, _) = open_mf_reader(path)?;
    let stream_index = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let mut dst = vec![0u8; (width as usize) * (height as usize) * 4];

    // Try seeking ~1 second in first to avoid black fade-in frames.
    let seek_1s = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { hVal: 10_000_000 },
            }),
        },
    };
    unsafe {
        let _ = reader.SetCurrentPosition(&GUID::zeroed(), &seek_1s);
    }

    for attempt in 0..2 {
        if attempt == 1 {
            let zero_pos = PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_I8,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: PROPVARIANT_0_0_0 { hVal: 0 },
                    }),
                },
            };
            unsafe {
                let _ = reader.SetCurrentPosition(&GUID::zeroed(), &zero_pos);
            }
        }

        // Read up to a few samples in case the first packet is a stream tick without frame data.
        for _ in 0..8 {
            let mut flags: u32 = 0;
            let mut ts: i64 = 0;
            let mut sample_opt: Option<IMFSample> = None;
            let res = unsafe {
                reader.ReadSample(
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
                && extract_bgra_frame(&sample, width, height, stride, &mut dst).is_ok()
            {
                return Ok((width, height, dst));
            }
        }
    }

    bail!("No decodable video frames found in '{path}'")
}
