//! A single request-driven sampler shared by all wallpaper surfaces. Never run PDH on the GPU thread.
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::mpsc,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::FILETIME,
        System::{
            Performance::*,
            Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS},
            SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX},
            Threading::GetSystemTimes,
        },
    },
    core::{PCWSTR, w},
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Placement {
    #[default]
    UnderClock,
    BottomLeft,
    BottomRight,
    TopRight,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    pub enabled: bool,
    pub cpu: bool,
    pub gpu: bool,
    pub ram: bool,
    pub battery: bool,
    pub fps: bool,
    pub placement: Placement,
    pub offset_x: i16,
    pub offset_y: i16,
    pub shadow: bool,
    pub scale: i16,
    pub opacity: i16,
    pub sync_color: bool,
    pub color: [u8; 3],
}
impl Default for Stats {
    fn default() -> Self {
        Self {
            enabled: false,
            cpu: true,
            gpu: true,
            ram: true,
            battery: false,
            fps: false,
            placement: Placement::UnderClock,
            offset_x: 0,
            offset_y: 0,
            shadow: true,
            scale: 100,
            opacity: 90,
            sync_color: true,
            color: [255; 3],
        }
    }
}
impl Stats {
    pub(crate) fn sanitize(&mut self) -> bool {
        let before = *self;
        self.scale = self.scale.clamp(50, 200);
        self.opacity = self.opacity.clamp(10, 100);
        self.offset_x = self.offset_x.clamp(-1000, 1000);
        self.offset_y = self.offset_y.clamp(-1000, 1000);
        before != *self
    }
    pub(crate) fn include_metrics(&mut self, other: Self) {
        if other.visible() {
            self.enabled = true;
            self.cpu |= other.cpu;
            self.gpu |= other.gpu;
            self.ram |= other.ram;
            self.battery |= other.battery;
        }
    }
    /// Metrics sampled by the worker. FPS is counted by each surface instead.
    fn metrics(self) -> [bool; 4] {
        [self.cpu, self.gpu, self.ram, self.battery]
    }
    pub fn visible(self) -> bool {
        self.enabled && (self.fps || self.metrics().contains(&true))
    }
    pub fn text(self, s: Reading) -> String {
        let mut out = vec![];
        let pct = |v: Option<u8>| v.map_or_else(|| "--%".into(), |n| format!("{n:3}%"));
        if self.fps {
            out.push(s.fps.map_or_else(|| "FPS --".into(), |n| format!("FPS {n:3}")))
        }
        if self.cpu {
            out.push(format!("CPU {}", pct(s.cpu)))
        }
        if self.gpu {
            out.push(format!("GPU {}", pct(s.gpu)))
        }
        if self.ram {
            out.push(s.ram.map_or_else(
                || "RAM -- GB".into(),
                |(used, total)| format!("RAM {}.{} / {total} GB", used / 10, used % 10),
            ))
        }
        if self.battery
            && let Some(charge) = s.battery
        {
            out.push(format!("BAT {charge}%"))
        }
        out.join("   ·   ")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reading {
    pub cpu: Option<u8>,
    pub gpu: Option<u8>,
    pub ram: Option<(u64, u64)>,
    pub battery: Option<u8>,
    pub fps: Option<u32>,
}

/// Counts new wallpaper images on one surface, averaged over one second. HUD repaints are not
/// counted, otherwise the counter would measure itself on videos and still images.
#[derive(Default)]
pub(super) struct FpsMeter {
    frames: u32,
    since: Option<Instant>,
    value: Option<u32>,
}
impl FpsMeter {
    pub fn count(&mut self) {
        self.frames = self.frames.saturating_add(1);
    }
    pub fn read(&mut self, now: Instant) -> Option<u32> {
        let since = *self.since.get_or_insert(now);
        let elapsed = now.saturating_duration_since(since);
        if elapsed >= Duration::from_secs(1) {
            self.value = Some((f64::from(self.frames) / elapsed.as_secs_f64()).round() as u32);
            self.frames = 0;
            self.since = Some(now);
        }
        self.value
    }
}

// Counters belong to a single worker thread. Running Time provides a second
// route on drivers where the formatted percentage counter is missing or invalid.
struct Gpu {
    query: PDH_HQUERY,
    utilization: Option<PDH_HCOUNTER>,
    running: Option<PDH_HCOUNTER>,
    prior: HashMap<String, (i64, u64)>,
    primed: bool,
}
impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}

fn pdh_array<T: Copy + Default>(
    mut read: impl FnMut(&mut u32, &mut u32, Option<*mut T>) -> u32,
) -> Option<(Vec<T>, usize)> {
    // Instance counts change when programs start or exit between the two calls.
    // Keep the allocation (including strings referenced by the item pointers) intact.
    for _ in 0..3 {
        let (mut bytes, mut count) = (0, 0);
        if read(&mut bytes, &mut count, None) != PDH_MORE_DATA
            || !(1..=16 * 1024 * 1024).contains(&bytes)
        {
            return None;
        }
        let mut items = vec![T::default(); (bytes as usize).div_ceil(size_of::<T>())];
        match read(&mut bytes, &mut count, Some(items.as_mut_ptr())) {
            PDH_MORE_DATA => continue,
            0 if count as usize <= items.len() => return Some((items, count as usize)),
            _ => return None,
        }
    }
    None
}

fn add_engine(totals: &mut HashMap<String, f64>, instance: &str, value: f64) {
    if value.is_finite() && value >= 0. {
        // Strip the process prefix, preserving adapter LUID and physical engine.
        let key = instance
            .split_once("_luid_")
            .map_or(instance, |(_, suffix)| suffix);
        *totals.entry(key.to_owned()).or_default() += value;
    }
}
fn busiest(totals: HashMap<String, f64>) -> Option<u8> {
    totals
        .into_values()
        .reduce(f64::max)
        .map(|v| v.round().clamp(0., 100.) as u8)
}

fn running_delta(old: (i64, u64), new: (i64, u64)) -> Option<f64> {
    // Running Time and PDH timestamps are both in 100 ns units.
    if old.0 < 0 || new.0 < old.0 || new.1 <= old.1 {
        return None;
    }
    Some(100. * (new.0 - old.0) as f64 / (new.1 - old.1) as f64)
}

impl Gpu {
    fn open() -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        // SAFETY: PDH owns the counter handles until the query is closed in Drop.
        unsafe {
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
                return None;
            }
            let add = |path: PCWSTR| {
                let mut c = PDH_HCOUNTER::default();
                (PdhAddEnglishCounterW(query, path, 0, &mut c) == 0
                    || PdhAddCounterW(query, path, 0, &mut c) == 0)
                    .then_some(c)
            };
            let gpu = Self {
                query,
                utilization: add(w!("\\GPU Engine(*)\\Utilization Percentage")),
                running: add(w!("\\GPU Engine(*)\\Running Time")),
                prior: HashMap::new(),
                primed: false,
            };
            (gpu.utilization.is_some() || gpu.running.is_some()).then_some(gpu)
        }
    }

    fn formatted(counter: PDH_HCOUNTER) -> Option<u8> {
        // SAFETY: pdh_array bounds the aligned buffer and count. Names remain
        // owned by that buffer. Only read the requested double for valid rows.
        unsafe {
            let (items, n) = pdh_array(|bytes, count, ptr| {
                PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, bytes, count, ptr)
            })?;
            let mut totals = HashMap::new();
            for item in &items[..n] {
                if item.FmtValue.CStatus <= 1
                    && !item.szName.is_null()
                    && let Ok(name) = item.szName.to_string()
                {
                    add_engine(
                        &mut totals,
                        &name.to_ascii_lowercase(),
                        item.FmtValue.Anonymous.doubleValue,
                    );
                }
            }
            busiest(totals)
        }
    }

    fn raw(&mut self, counter: PDH_HCOUNTER) -> Option<u8> {
        // SAFETY: same array and name lifetime as formatted(). Pair exact
        // process/engine instances before summing, so exits cannot skew deltas.
        unsafe {
            let (items, n) =
                pdh_array(|bytes, count, ptr| PdhGetRawCounterArrayW(counter, bytes, count, ptr))?;
            let mut totals = HashMap::new();
            let mut latest = HashMap::with_capacity(n);
            for item in &items[..n] {
                let raw = item.RawValue;
                if raw.CStatus > 1 || item.szName.is_null() {
                    continue;
                }
                let Ok(name) = item.szName.to_string() else {
                    continue;
                };
                let name = name.to_ascii_lowercase();
                let value = (raw.FirstValue, ticks(raw.TimeStamp));
                if let Some(old) = self.prior.get(&name)
                    && let Some(load) = running_delta(*old, value)
                {
                    add_engine(&mut totals, &name, load);
                }
                latest.insert(name, value);
            }
            self.prior = latest;
            busiest(totals)
        }
    }

    fn sample(&mut self) -> Option<u8> {
        let status = unsafe { PdhCollectQueryData(self.query) };
        if status != 0 && status != PDH_INVALID_DATA {
            return None;
        }
        let fallback = self.running.and_then(|c| self.raw(c));
        if !std::mem::replace(&mut self.primed, true) {
            return None;
        }
        self.utilization.and_then(Self::formatted).or(fallback)
    }
}

fn ticks(v: FILETIME) -> u64 {
    (u64::from(v.dwHighDateTime) << 32) | u64::from(v.dwLowDateTime)
}

fn cpu_percent((idle0, total0): (u64, u64), (idle, total): (u64, u64)) -> Option<u8> {
    // Kernel includes the idle time; total is kernel + user across processors.
    let elapsed = total.checked_sub(total0)?;
    let busy = elapsed.checked_sub(idle.checked_sub(idle0)?)?;
    (elapsed > 0).then(|| (100. * busy as f64 / elapsed as f64).round() as u8)
}

fn cpu_times() -> Option<(u64, u64)> {
    let mut idle = FILETIME::default();
    let mut kernel = idle;
    let mut user = idle;
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.ok()?;
    Some((ticks(idle), ticks(kernel) + ticks(user)))
}
fn memory() -> Option<(u64, u64)> {
    let mut m = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut m) }.ok()?;
    let gb = 1 << 30;
    Some((
        (m.ullTotalPhys.saturating_sub(m.ullAvailPhys) * 10 + gb / 2) / gb,
        (m.ullTotalPhys + gb / 2) / gb,
    ))
}
fn battery() -> Option<u8> {
    let mut b = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut b) }.ok()?;
    (b.BatteryFlag & 128 == 0 && b.BatteryLifePercent <= 100).then_some(b.BatteryLifePercent)
}
struct Worker {
    metrics: [bool; 4],
    requests: mpsc::SyncSender<()>,
    results: mpsc::Receiver<Reading>,
    next: Instant,
    pending: bool,
    reading: Reading,
}
impl Worker {
    fn start(metrics: [bool; 4], now: Instant) -> Option<Self> {
        let (requests, rx) = mpsc::sync_channel(1);
        let (tx, results) = mpsc::channel();
        let [cpu, gpu, ram, bat] = metrics;
        std::thread::Builder::new()
            .name("desktop-stats".into())
            .spawn(move || {
                let mut previous = None;
                let mut counter = None;
                let mut last = Reading::default();
                while rx.recv().is_ok() {
                    // Both Windows rate counters need a baseline. Wait only on the
                    // worker; dropping the request channel cancels warm-up on pause.
                    let prime_cpu = cpu && previous.is_none();
                    let prime_gpu = gpu && counter.is_none();
                    if prime_cpu {
                        previous = cpu_times();
                    }
                    if prime_gpu {
                        counter = Gpu::open();
                        if let Some(g) = &mut counter {
                            g.sample();
                        }
                    }
                    if (prime_cpu || prime_gpu)
                        && !matches!(
                            rx.recv_timeout(Duration::from_millis(200)),
                            Err(mpsc::RecvTimeoutError::Timeout)
                        )
                    {
                        break;
                    }
                    let mut r = Reading::default();
                    if cpu && let Some(next) = cpu_times() {
                        r.cpu = previous
                            .replace(next)
                            .and_then(|old| cpu_percent(old, next));
                    }
                    if ram {
                        r.ram = memory();
                    }
                    if bat {
                        r.battery = battery();
                    }
                    if gpu {
                        r.gpu = counter.as_mut().and_then(Gpu::sample);
                        // Reopen and re-prime a broken query on the next tick. Do
                        // not leave a dead provider in place after a GPU reset.
                        if r.gpu.is_none() {
                            counter = None;
                        }
                    }
                    // Bridge a single failed observation, never invent idle values
                    // or keep a stale reading indefinitely.
                    let fresh = r;
                    r.cpu = r.cpu.or(last.cpu);
                    r.gpu = r.gpu.or(last.gpu);
                    last = fresh;
                    if tx.send(r).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            metrics,
            requests,
            results,
            next: now,
            pending: false,
            reading: Reading::default(),
        })
    }
}
#[derive(Default)]
pub(super) struct Sampler(Option<Worker>);
impl Sampler {
    pub fn stop(&mut self) {
        self.0 = None
    }
    pub fn update(&mut self, c: Stats, visible: bool, now: Instant) -> Reading {
        if !visible || !c.enabled || !c.metrics().contains(&true) {
            self.stop();
            return Reading::default();
        }
        if self.0.as_ref().is_none_or(|w| w.metrics != c.metrics()) {
            self.0 = Worker::start(c.metrics(), now)
        }
        let Some(w) = self.0.as_mut() else {
            return Reading::default();
        };
        match w.results.try_recv() {
            Ok(value) => {
                w.reading = value;
                w.pending = false;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.stop();
                return Reading::default();
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if !w.pending && now >= w.next {
            w.pending = w.requests.try_send(()).is_ok();
            w.next = now + Duration::from_secs(2);
        }
        w.reading
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_enabled_displays_contribute_to_shared_sampling() {
        let mut combined = Stats { cpu: false, gpu: false, ram: false, battery: false, ..Default::default() };
        combined.include_metrics(Stats { gpu: true, ..Default::default() });
        assert!(!combined.visible());
        combined.include_metrics(Stats { enabled: true, cpu: true, ..combined });
        combined.include_metrics(Stats { enabled: true, cpu: false, ram: true, ..combined });
        assert_eq!(combined.metrics(), [true, false, true, false]);
    }

    #[test]
    fn metrics_hide_missing_battery_and_do_not_invent_gpu() {
        let c = Stats {
            battery: true,
            ..Default::default()
        };
        assert_eq!(
            c.text(Reading {
                cpu: Some(12),
                ram: Some((114, 32)),
                ..Default::default()
            }),
            "CPU  12%   ·   GPU --%   ·   RAM 11.4 / 32 GB"
        );
    }
    #[test]
    fn fps_is_opt_in_and_needs_no_sampling_worker() {
        assert!(!Stats::default().fps);
        let old: Stats = serde_json::from_str(r#"{"enabled":true,"cpu":true}"#).unwrap();
        assert!(!old.fps);
        let c = Stats {
            enabled: true,
            cpu: false,
            gpu: false,
            ram: false,
            fps: true,
            ..Default::default()
        };
        assert!(c.visible());
        assert_eq!(c.text(Reading::default()), "FPS --");
        assert_eq!(c.text(Reading { fps: Some(60), ..Default::default() }), "FPS  60");
        let mut s = Sampler::default();
        s.update(c, true, Instant::now());
        assert!(s.0.is_none());
    }
    #[test]
    fn fps_meter_averages_whole_seconds() {
        let t = Instant::now();
        let mut m = FpsMeter::default();
        assert_eq!(m.read(t), None);
        for i in 1..=30u32 {
            m.count();
            let now = t + Duration::from_secs(1) * i / 30;
            assert_eq!(m.read(now), (i == 30).then_some(30));
        }
        // No new images: hold the reading until the next window, then report zero.
        assert_eq!(m.read(t + Duration::from_millis(1500)), Some(30));
        assert_eq!(m.read(t + Duration::from_secs(2)), Some(0));
        for _ in 0..90 {
            m.count();
        }
        assert_eq!(m.read(t + Duration::from_millis(3500)), Some(60));
    }
    #[test]
    fn inactive_desktop_drops_worker_and_sample_history() {
        let c = Stats {
            enabled: true,
            gpu: false,
            ..Default::default()
        };
        let mut s = Sampler::default();
        let now = Instant::now();
        s.update(c, true, now);
        s.update(c, true, now + Duration::from_secs(1));
        assert_eq!(s.0.as_ref().unwrap().next, now + Duration::from_secs(2));
        s.update(c, false, now);
        assert!(s.0.is_none());
        s.update(Stats::default(), true, now);
        assert!(s.0.is_none());
    }
    #[test]
    fn cpu_deltas_subtract_idle_and_reject_invalid_pairs() {
        assert_eq!(cpu_percent((400, 1000), (475, 1100)), Some(25));
        assert_eq!(cpu_percent((400, 1000), (400, 1100)), Some(100));
        assert_eq!(cpu_percent((400, 1000), (500, 1100)), Some(0));
        assert_eq!(cpu_percent((400, 1000), (400, 1000)), None);
        assert_eq!(cpu_percent((400, 1000), (300, 1100)), None);
        assert_eq!(cpu_percent((400, 1000), (501, 1100)), None);
    }
    #[test]
    fn invalid_pdh_data_and_engine_churn_are_recoverable() {
        assert!(pdh_array::<u64>(|_, _, _| PDH_INVALID_DATA).is_none());
        let mut calls = 0;
        let (_, n) = pdh_array::<u64>(|bytes, count, _| {
            calls += 1;
            *bytes = 16;
            *count = 2;
            if calls < 4 { PDH_MORE_DATA } else { 0 }
        })
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(running_delta((500, 1000), (550, 1200)), Some(25.));
        assert_eq!(running_delta((500, 1000), (300, 1200)), None);
        let mut totals = HashMap::new();
        for (name, value) in [
            ("pid_1_luid_a_eng_0", 20.),
            ("pid_2_luid_a_eng_0", 17.),
            ("pid_2_luid_b_eng_0", 35.),
        ] {
            add_engine(&mut totals, name, value);
        }
        assert_eq!(busiest(totals), Some(37));
    }
    #[test]
    fn first_worker_reply_is_primed_before_regular_tick() {
        let w = Worker::start([true, true, true, false], Instant::now()).unwrap();
        w.requests.try_send(()).unwrap();
        let sample = w.results.recv_timeout(Duration::from_secs(5)).unwrap();
        eprintln!("first worker reading: {sample:?}");
        assert!(sample.cpu.is_some_and(|n| n <= 100));
        assert!(sample.ram.is_some());
    }
    #[test]
    fn native_running_time_fallback() {
        if let Some(mut g) = Gpu::open()
            && g.running.is_some()
        {
            g.utilization = None;
            assert_eq!(g.sample(), None);
            std::thread::sleep(Duration::from_millis(200));
            let value = g.sample();
            eprintln!("GPU running-time fallback {value:?}");
            assert!(value.is_none_or(|v| v <= 100));
        }
    }
    #[test]
    fn native_counters_report_supported_metrics() {
        let mut g = Gpu::open();
        let _ = g.as_mut().and_then(Gpu::sample);
        std::thread::sleep(Duration::from_millis(200));
        let v = g.as_mut().and_then(Gpu::sample);
        eprintln!("GPU engine reading {v:?}");
        assert!(v.is_none_or(|n| n <= 100));
        assert!(memory().is_some());
        assert!(cpu_times().is_some());
    }
}
