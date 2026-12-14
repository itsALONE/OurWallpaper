use anyhow::{Context, Result};
use rustfft::{Fft, FftPlanner, num_complex::Complex};
use std::f32::consts::PI;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{
    KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::Media::Multimedia::{
    KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

pub const FFT_SIZE: usize = 1024;
pub const NUM_BANDS: usize = 64;

#[derive(Debug, Clone, Copy)]
pub struct AudioSnapshot {
    pub bands: [f32; NUM_BANDS],
    pub bass: f32,
    pub mid: f32,
    pub high: f32,
}

impl Default for AudioSnapshot {
    fn default() -> Self {
        Self {
            bands: [0.0; NUM_BANDS],
            bass: 0.0,
            mid: 0.0,
            high: 0.0,
        }
    }
}

/// Pure-Rust logarithmic 64-band FFT spectrum analyzer with Hann windowing,
/// exponential attack/decay smoothing, and automatic gain normalization.
pub struct SpectrumAnalyzer {
    fft: Arc<dyn Fft<f32>>,
    window: [f32; FFT_SIZE],
    ring: [f32; FFT_SIZE],
    ring_pos: usize,
    fft_buf: [Complex<f32>; FFT_SIZE],
    band_edges: [(usize, usize); NUM_BANDS],
    smoothed: [f32; NUM_BANDS],
    agc_peak: f32,
    sample_rate: u32,
}

impl SpectrumAnalyzer {
    pub fn new(sample_rate: u32) -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(FFT_SIZE);

        let mut window = [0.0f32; FFT_SIZE];
        for (i, w) in window.iter_mut().enumerate() {
            *w = 0.5 * (1.0 - (2.0 * PI * i as f32 / (FFT_SIZE - 1) as f32).cos());
        }

        let band_edges = compute_log_band_edges(sample_rate.max(8000));

        Self {
            fft,
            window,
            ring: [0.0; FFT_SIZE],
            ring_pos: 0,
            fft_buf: [Complex::new(0.0, 0.0); FFT_SIZE],
            band_edges,
            smoothed: [0.0; NUM_BANDS],
            agc_peak: 0.08,
            sample_rate: sample_rate.max(8000),
        }
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        let sr = sample_rate.max(8000);
        if sr != self.sample_rate {
            self.sample_rate = sr;
            self.band_edges = compute_log_band_edges(sr);
        }
    }

    /// Push mono PCM samples `[-1.0..1.0]` into the circular buffer and update the 64-band spectrum.
    pub fn push_samples(&mut self, mono_samples: &[f32]) -> AudioSnapshot {
        if mono_samples.is_empty() {
            return self.decay_silence();
        }

        let mut energy_sum = 0.0f32;
        for &s in mono_samples {
            let clamped = s.clamp(-4.0, 4.0);
            energy_sum += clamped * clamped;
            self.ring[self.ring_pos] = clamped;
            self.ring_pos = (self.ring_pos + 1) % FFT_SIZE;
        }

        let rms = (energy_sum / mono_samples.len() as f32).sqrt();
        if rms < 1.5e-5 {
            return self.decay_silence();
        }

        // Fill windowed FFT buffer starting from oldest sample in ring.
        for i in 0..FFT_SIZE {
            let idx = (self.ring_pos + i) % FFT_SIZE;
            self.fft_buf[i] = Complex::new(self.ring[idx] * self.window[i], 0.0);
        }

        self.fft.process(&mut self.fft_buf);

        let inv_n = 2.0 / FFT_SIZE as f32;
        let mut raw_bands = [0.0f32; NUM_BANDS];
        let mut frame_max = 0.0f32;

        for (b, &(lo, hi)) in self.band_edges.iter().enumerate() {
            let mut peak = 0.0f32;
            let mut sum = 0.0f32;
            let count = (hi - lo + 1).max(1) as f32;
            for k in lo..=hi {
                let mag = self.fft_buf[k].norm() * inv_n;
                sum += mag;
                if mag > peak {
                    peak = mag;
                }
            }
            // Perceptual loudness tilt: subtle high-frequency compensation + log compression.
            let tilt = 1.0 + (b as f32 / NUM_BANDS as f32) * 1.4;
            let val = ((peak * 0.65 + (sum / count) * 0.35) * tilt).sqrt();
            raw_bands[b] = val;
            if val > frame_max {
                frame_max = val;
            }
        }

        // Automatic gain control (fast rise, gentle release) with safe floor.
        if frame_max > self.agc_peak {
            self.agc_peak = self.agc_peak * 0.72 + frame_max * 0.28;
        } else {
            self.agc_peak = (self.agc_peak * 0.992).max(0.06);
        }

        let norm = 1.0 / self.agc_peak.max(0.06);
        for b in 0..NUM_BANDS {
            let target = (raw_bands[b] * norm).clamp(0.0, 1.0);
            let cur = self.smoothed[b];
            let alpha = if target > cur { 0.52 } else { 0.16 };
            self.smoothed[b] = cur + (target - cur) * alpha;
        }

        self.snapshot()
    }

    pub fn decay_silence(&mut self) -> AudioSnapshot {
        let mut any = false;
        for v in &mut self.smoothed {
            *v *= 0.80;
            if *v < 1e-4 {
                *v = 0.0;
            } else {
                any = true;
            }
        }
        if !any {
            self.agc_peak = (self.agc_peak * 0.98).max(0.06);
        }
        self.snapshot()
    }

    pub fn snapshot(&self) -> AudioSnapshot {
        let bass = band_energy(&self.smoothed[0..10]);
        let mid = band_energy(&self.smoothed[10..34]);
        let high = band_energy(&self.smoothed[34..64]);
        AudioSnapshot {
            bands: self.smoothed,
            bass,
            mid,
            high,
        }
    }
}

/// Blend band mean with peak energy so narrowband transients (hi-hats, kicks, synths)
/// stay visually crisp instead of being diluted across 30 logarithmic treble bands.
fn band_energy(s: &[f32]) -> f32 {
    if s.is_empty() {
        return 0.0;
    }
    let avg = s.iter().sum::<f32>() / s.len() as f32;
    let peak = s.iter().copied().fold(0.0f32, f32::max);
    (avg * 0.45 + peak * 0.55).clamp(0.0, 1.0)
}

fn compute_log_band_edges(sample_rate: u32) -> [(usize, usize); NUM_BANDS] {
    let min_hz = 28.0f32;
    let max_hz = (sample_rate as f32 * 0.46).min(18_000.0).max(2000.0);
    let bin_hz = sample_rate as f32 / FFT_SIZE as f32;
    let max_bin = FFT_SIZE / 2 - 1;

    let mut edges = [(1usize, 1usize); NUM_BANDS];
    let ratio = max_hz / min_hz;
    for (i, slot) in edges.iter_mut().enumerate() {
        let f0 = min_hz * ratio.powf(i as f32 / NUM_BANDS as f32);
        let f1 = min_hz * ratio.powf((i + 1) as f32 / NUM_BANDS as f32);
        let b0 = ((f0 / bin_hz).floor() as usize).clamp(1, max_bin);
        let b1 = ((f1 / bin_hz).ceil() as usize).clamp(b0, max_bin);
        *slot = (b0, b1);
    }
    edges
}

struct SharedAudioState {
    snapshot: Mutex<AudioSnapshot>,
    paused: AtomicBool,
    stop: AtomicBool,
    wake_mutex: Mutex<()>,
    wake_cvar: Condvar,
}

/// Low-priority background WASAPI Loopback audio capture feeding 64-band FFT spectrum data.
pub struct WasapiLoopbackCapture {
    shared: Arc<SharedAudioState>,
    handle: Option<JoinHandle<()>>,
}

impl WasapiLoopbackCapture {
    pub fn start() -> Self {
        let shared = Arc::new(SharedAudioState {
            snapshot: Mutex::new(AudioSnapshot::default()),
            paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            wake_mutex: Mutex::new(()),
            wake_cvar: Condvar::new(),
        });

        let thread_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("ourwallpaper-wasapi".to_string())
            .spawn(move || {
                wasapi_worker_loop(&thread_shared);
            })
            .ok();

        Self { shared, handle }
    }

    pub fn set_paused(&self, paused: bool) {
        let prev = self.shared.paused.swap(paused, Ordering::SeqCst);
        if paused
            && let Ok(mut s) = self.shared.snapshot.lock()
        {
            *s = AudioSnapshot::default();
        }
        if prev && !paused {
            let _g = self.shared.wake_mutex.lock();
            self.shared.wake_cvar.notify_all();
        }
    }

    pub fn snapshot(&self) -> AudioSnapshot {
        self.shared
            .snapshot
            .lock()
            .map(|g| *g)
            .unwrap_or_default()
    }
}

impl Drop for WasapiLoopbackCapture {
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

#[derive(Clone, Copy)]
enum SampleFormat {
    Float32,
    Int16,
}

fn wasapi_worker_loop(shared: &SharedAudioState) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();

        let mut analyzer = SpectrumAnalyzer::new(48_000);
        let mut mono_buf = Vec::<f32>::with_capacity(2048);

        while !shared.stop.load(Ordering::Relaxed) {
            if shared.paused.load(Ordering::Relaxed) {
                let guard = shared.wake_mutex.lock().unwrap();
                let _ = shared
                    .wake_cvar
                    .wait_timeout(guard, Duration::from_millis(200));
                continue;
            }

            match run_wasapi_session(shared, &mut analyzer, &mut mono_buf) {
                Ok(()) => {}
                Err(err) => {
                    log::debug!("WASAPI loopback reconnecting after: {err}");
                    if let Ok(mut s) = shared.snapshot.lock() {
                        *s = analyzer.decay_silence();
                    }
                    std::thread::sleep(Duration::from_millis(800));
                }
            }
        }

        if com_ok {
            CoUninitialize();
        }
    }
}

unsafe fn run_wasapi_session(
    shared: &SharedAudioState,
    analyzer: &mut SpectrumAnalyzer,
    mono_buf: &mut Vec<f32>,
) -> Result<()> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("CoCreateInstance(MMDeviceEnumerator) failed")?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("No default audio render endpoint available")?;
        let audio_client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) failed")?;

        let mix_ptr = audio_client
            .GetMixFormat()
            .context("IAudioClient::GetMixFormat failed")?;
        if mix_ptr.is_null() {
            anyhow::bail!("Mix format pointer was null");
        }

        let wf = *mix_ptr;
        let channels = wf.nChannels.max(1) as usize;
        let sample_rate = wf.nSamplesPerSec.max(8000);
        let sample_format = detect_sample_format(mix_ptr);

        // 50ms buffer in 100ns units (500_000).
        let init_res = audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            500_000,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as *const _));
        init_res.context("IAudioClient::Initialize(LOOPBACK) failed")?;

        let capture_client: IAudioCaptureClient = audio_client
            .GetService()
            .context("IAudioClient::GetService(IAudioCaptureClient) failed")?;

        analyzer.set_sample_rate(sample_rate);
        audio_client.Start().context("IAudioClient::Start failed")?;

        while !shared.stop.load(Ordering::Relaxed) && !shared.paused.load(Ordering::Relaxed) {
            let mut packet_len = capture_client.GetNextPacketSize()?;
            if packet_len == 0 {
                let snap = analyzer.decay_silence();
                if let Ok(mut s) = shared.snapshot.lock() {
                    *s = snap;
                }
                std::thread::sleep(Duration::from_millis(16));
                continue;
            }

            mono_buf.clear();
            while packet_len > 0 {
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;
                capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut flags,
                    None,
                    None,
                )?;

                let silent = (flags & 0x2) != 0 || data_ptr.is_null(); // AUDCLNT_BUFFERFLAGS_SILENT
                if !silent && num_frames > 0 {
                    downmix_to_mono(data_ptr, num_frames as usize, channels, sample_format, mono_buf);
                }

                capture_client.ReleaseBuffer(num_frames)?;
                packet_len = capture_client.GetNextPacketSize()?;
            }

            let snap = analyzer.push_samples(mono_buf);
            if let Ok(mut s) = shared.snapshot.lock() {
                *s = snap;
            }
            std::thread::sleep(Duration::from_millis(12));
        }

        let _ = audio_client.Stop();
        Ok(())
    }
}

unsafe fn detect_sample_format(mix_ptr: *const WAVEFORMATEX) -> SampleFormat {
    unsafe {
        let tag = (*mix_ptr).wFormatTag as u32;
        if tag == WAVE_FORMAT_IEEE_FLOAT {
            return SampleFormat::Float32;
        }
        if tag == WAVE_FORMAT_PCM {
            return SampleFormat::Int16;
        }
        if tag == WAVE_FORMAT_EXTENSIBLE {
            let ext = &*(mix_ptr as *const WAVEFORMATEXTENSIBLE);
            let sub = ext.SubFormat;
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                return SampleFormat::Float32;
            }
            if sub == KSDATAFORMAT_SUBTYPE_PCM {
                return SampleFormat::Int16;
            }
        }
        if (*mix_ptr).wBitsPerSample == 32 {
            SampleFormat::Float32
        } else {
            SampleFormat::Int16
        }
    }
}

unsafe fn downmix_to_mono(
    data_ptr: *const u8,
    frames: usize,
    channels: usize,
    fmt: SampleFormat,
    out: &mut Vec<f32>,
) {
    let inv_ch = 1.0 / channels as f32;
    unsafe {
        match fmt {
            SampleFormat::Float32 => {
                let floats = std::slice::from_raw_parts(data_ptr as *const f32, frames * channels);
                for f in 0..frames {
                    let mut sum = 0.0f32;
                    for c in 0..channels {
                        sum += floats[f * channels + c];
                    }
                    out.push(sum * inv_ch);
                }
            }
            SampleFormat::Int16 => {
                let ints = std::slice::from_raw_parts(data_ptr as *const i16, frames * channels);
                for f in 0..frames {
                    let mut sum = 0.0f32;
                    for c in 0..channels {
                        sum += ints[f * channels + c] as f32 / 32768.0;
                    }
                    out.push(sum * inv_ch);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fft_analyzer_separates_bass_from_high_and_handles_silence() {
        let sr = 48_000u32;
        let mut analyzer = SpectrumAnalyzer::new(sr);

        // 1. Silence produces zeroed bands.
        let silent_samples = vec![0.0f32; FFT_SIZE];
        let snap_silent = analyzer.push_samples(&silent_samples);
        assert_eq!(snap_silent.bass, 0.0);
        assert_eq!(snap_silent.high, 0.0);

        // 2. Pure 75 Hz bass sine wave should light up bass bands far stronger than high bands.
        let bass_sine: Vec<f32> = (0..FFT_SIZE * 2)
            .map(|i| (2.0 * PI * 75.0 * i as f32 / sr as f32).sin() * 0.7)
            .collect();
        let snap_bass = analyzer.push_samples(&bass_sine);
        assert!(
            snap_bass.bass > snap_bass.high * 3.0 && snap_bass.bass > 0.05,
            "Expected bass energy ({}) >> high energy ({})",
            snap_bass.bass,
            snap_bass.high
        );

        // 3. Pure 8000 Hz high sine wave should light up high bands far stronger than bass bands.
        let mut analyzer_hi = SpectrumAnalyzer::new(sr);
        let high_sine: Vec<f32> = (0..FFT_SIZE * 2)
            .map(|i| (2.0 * PI * 8000.0 * i as f32 / sr as f32).sin() * 0.7)
            .collect();
        let snap_high = analyzer_hi.push_samples(&high_sine);
        assert!(
            snap_high.high > snap_high.bass * 3.0 && snap_high.high > 0.05,
            "Expected high energy ({}) >> bass energy ({})",
            snap_high.high,
            snap_high.bass
        );
    }
}
