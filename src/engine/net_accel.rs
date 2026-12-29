use crate::engine::egress::{MediaRequest, VIDEO_ACCEPT};
use crate::engine::youtube::DownloadUpdate;
use anyhow::{Result, bail};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const ACCEL_PARALLEL_WORKERS: usize = 8;
pub const ACCEL_FALLBACK_WORKERS: usize = 2;
pub const ACCEL_MIN_PARALLEL_BYTES: u64 = 4 * 1024 * 1024;
pub const ACCEL_READ_BUF_BYTES: usize = 256 * 1024;
/// Maximum size per single HTTP Range request (10 MiB): defeats single-request CDN/YouTube
/// throttling while eliminating tail stragglers across all 8 persistent workers.
const MAX_RANGE_CHUNK_BYTES: u64 = 10 * 1024 * 1024;
const MIN_RANGE_CHUNK_BYTES: u64 = 512 * 1024;
const SINGLE_STREAM_MAX_ATTEMPTS: usize = 3;

const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const DEFAULT_ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";

/// Derive a clean site-root `Referer` (`https://host/`) for a media URL so CDN hotlink checks
/// pass without leaking path tokens or sending a `.mp4` URL as its own Referer.
pub fn origin_referer_for_url(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        ("https", r)
    } else {
        ("http", trimmed.strip_prefix("http://")?)
    };
    let authority = rest.split(['/', '?', '#']).next()?.trim();
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host_only = authority
        .split(':')
        .next()
        .unwrap_or(authority)
        .to_ascii_lowercase();
    if host_only == "motionbgs.com" || host_only.ends_with(".motionbgs.com") {
        return Some("https://motionbgs.com/".to_string());
    }
    if host_only == "moewalls.com" || host_only.ends_with(".moewalls.com") {
        return Some("https://moewalls.com/".to_string());
    }
    Some(format!("{scheme}://{authority}/"))
}

fn looks_like_direct_media_url(raw_url: &str) -> bool {
    let clean = raw_url
        .split(['?', '#'])
        .next()
        .unwrap_or(raw_url)
        .to_ascii_lowercase();
    [".mp4", ".webm", ".mov", ".mkv", ".jpg", ".jpeg", ".png", ".webp"]
        .iter()
        .any(|ext| clean.ends_with(ext))
}

/// Build browser-compatible headers (`User-Agent`, `Accept-Language`, and an origin-safe `Referer`)
/// for wallpaper media downloads, thumbnails, and preview clips.
pub fn browser_media_headers(
    media_url: &str,
    explicit_referer: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers = vec![
        ("User-Agent".to_string(), DEFAULT_USER_AGENT.to_string()),
        (
            "Accept-Language".to_string(),
            DEFAULT_ACCEPT_LANGUAGE.to_string(),
        ),
    ];
    let chosen_ref = explicit_referer
        .map(str::trim)
        .filter(|r| {
            (r.starts_with("https://") || r.starts_with("http://")) && !looks_like_direct_media_url(r)
        })
        .map(str::to_string)
        .or_else(|| origin_referer_for_url(media_url));
    if let Some(referer) = chosen_ref {
        headers.push(("Referer".to_string(), referer));
    }
    headers
}

fn sleep_cancellable(duration: Duration, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(Duration::from_millis(40)));
    }
}

const CLOUDFLARE_SPEED_PROBE_URL: &str = "https://speed.cloudflare.com/__down?bytes=25000000";
const BANDWIDTH_PROBE_STREAMS: usize = 4;
const BANDWIDTH_PROBE_WARMUP_MS: u64 = 300;
const BANDWIDTH_PROBE_TOTAL_MS: u64 = 2500;
/// Minimum cap applied by `Auto 80%` (512 KB/s = 0.5 MB/s) so a momentary blip never freezes downloads.
pub const MIN_AUTO_CAP_KBPS: u64 = 512;

/// Clean human-readable byte size formatter (`KB`, `MB`, or `GB` when `>= 1024 MB`).
pub fn format_bytes_human(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Format megabytes cleanly (`GB` when `>= 1024 MB`, otherwise `MB`).
pub fn format_mb_human(mb: f64) -> String {
    if !mb.is_finite() || mb <= 0.0 {
        return "0.0 MB".to_string();
    }
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else {
        format!("{mb:.1} MB")
    }
}

/// Compact badge size formatter (`42 MB`, `~680 MB`, `~87.9 GB`) for quality pills & action buttons.
pub fn format_bytes_compact(bytes: u64, estimated: bool) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let pfx = if estimated { "~" } else { "" };
    let b = bytes as f64;
    if b >= GB {
        format!("{pfx}{:.1} GB", b / GB)
    } else if b >= 10.0 * MB {
        format!("{pfx}{:.0} MB", b / MB)
    } else if b >= MB {
        format!("{pfx}{:.1} MB", b / MB)
    } else if bytes > 0 {
        format!("{pfx}{:.0} KB", (b / 1024.0).max(1.0))
    } else {
        String::new()
    }
}

/// Format an ETA in seconds cleanly (`6s left`, `2m 15s left`, `1h 04m left`).
pub fn format_eta_secs(secs: u64) -> String {
    if secs >= 3600 {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        format!("{h}h {m:02}m left")
    } else if secs >= 60 {
        format!("{}m {:02}s left", secs / 60, secs % 60)
    } else {
        format!("{secs}s left")
    }
}

/// Format live download progress with automatic `MB`/`GB` scaling, `MB/s` throughput, and ETA.
pub fn format_accel_progress(
    downloaded: u64,
    total: u64,
    bytes_per_sec: f64,
    prefix: Option<&str>,
) -> (f32, String) {
    let mb_s = bytes_per_sec / (1024.0 * 1024.0);
    let speed_str = if mb_s >= 0.1 {
        format!("{mb_s:.1} MB/s")
    } else if bytes_per_sec > 0.0 {
        format!("{:.0} KB/s", bytes_per_sec / 1024.0)
    } else {
        String::new()
    };

    let head = match prefix.filter(|s| !s.is_empty()) {
        Some(tag) => format!("Downloading ({tag})"),
        None => "Downloading".to_string(),
    };

    if total > 0 {
        let frac = (downloaded as f64 / total as f64).clamp(0.0, 1.0) as f32;
        let pct = (frac * 100.0).round() as u32;
        let mut msg = format!(
            "{head}: {} / {} ({pct}%)",
            format_bytes_human(downloaded),
            format_bytes_human(total)
        );
        if !speed_str.is_empty() {
            msg.push_str("  ·  ");
            msg.push_str(&speed_str);
        }
        if bytes_per_sec > 10_000.0 && total > downloaded {
            let eta_s = ((total - downloaded) as f64 / bytes_per_sec).ceil() as u64;
            if eta_s > 0 {
                msg.push_str("  ·  ");
                msg.push_str(&format_eta_secs(eta_s));
            }
        }
        (frac, msg)
    } else {
        let mut msg = format!("{head}: {}", format_bytes_human(downloaded));
        if !speed_str.is_empty() {
            msg.push_str("  ·  ");
            msg.push_str(&speed_str);
        }
        (0.0, msg)
    }
}

/// Format a KB/s download speed limit concisely (`Unlimited`, `5.0 MB/s`, `28.0 MB/s`, `512 KB/s`).
pub fn format_speed_limit_kbps(limit_kbps: u64) -> String {
    if limit_kbps == 0 {
        "Unlimited".to_string()
    } else if limit_kbps >= 1024 {
        let mb_s = limit_kbps as f64 / 1024.0;
        if (mb_s - mb_s.round()).abs() < 0.05 {
            format!("{:.0} MB/s", mb_s.round())
        } else {
            format!("{mb_s:.1} MB/s")
        }
    } else {
        format!("{limit_kbps} KB/s")
    }
}

/// Compute an `Auto 80%` bandwidth cap in KB/s from measured throughput in bytes/sec.
/// Example: `280 Mbps` (`35,000,000 B/s`) -> `80%` = `28,000,000 B/s` -> `27,344 KB/s` (`~26.7 MiB/s` / `28.0 MB/s`).
pub fn compute_auto_80_cap_kbps(measured_bytes_per_sec: f64) -> u64 {
    if !measured_bytes_per_sec.is_finite() || measured_bytes_per_sec <= 0.0 {
        return MIN_AUTO_CAP_KBPS;
    }
    let target_bytes_per_sec = measured_bytes_per_sec * 0.80;
    let kbps = (target_bytes_per_sec / 1024.0).round() as u64;
    kbps.max(MIN_AUTO_CAP_KBPS)
}

/// Shared thread-safe token-bucket rate limiter enforced across all parallel download workers.
pub struct TokenBucketLimiter {
    bytes_per_sec: f64,
    burst_bytes: f64,
    state: Mutex<BucketState>,
}

struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucketLimiter {
    /// Create a new limiter for `limit_kbps` KB/s (`0` = unlimited -> returns `None`).
    pub fn new(limit_kbps: u64) -> Option<Arc<Self>> {
        if limit_kbps == 0 {
            return None;
        }
        let bytes_per_sec = (limit_kbps as f64) * 1024.0;
        // Smooth burst window (~200 ms, at least 128 KB) so 8 concurrent workers stay fluid
        // while tracking the configured cap tightly over any > 0.5s interval.
        let burst_bytes = (bytes_per_sec * 0.20).clamp(128.0 * 1024.0, 4.0 * 1024.0 * 1024.0);
        Some(Arc::new(Self {
            bytes_per_sec,
            burst_bytes,
            state: Mutex::new(BucketState {
                tokens: burst_bytes,
                last_refill: Instant::now(),
            }),
        }))
    }

    /// Consume `bytes` from the shared bucket, sleeping in short cancellable slices if needed.
    /// Returns `false` if `cancel` or `abort` became set while waiting.
    pub fn acquire(
        &self,
        bytes: usize,
        cancel: &AtomicBool,
        abort: Option<&AtomicBool>,
    ) -> bool {
        let cancelled = || {
            cancel.load(Ordering::Relaxed) || abort.is_some_and(|a| a.load(Ordering::Relaxed))
        };
        if cancelled() {
            return false;
        }
        if bytes == 0 {
            return true;
        }
        let wait_dur = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let now = Instant::now();
            let dt = now.duration_since(st.last_refill).as_secs_f64();
            st.tokens = (st.tokens + dt * self.bytes_per_sec).min(self.burst_bytes);
            st.last_refill = now;
            st.tokens -= bytes as f64;
            if st.tokens >= 0.0 {
                Duration::ZERO
            } else {
                Duration::from_secs_f64((-st.tokens) / self.bytes_per_sec)
            }
        };

        let deadline = Instant::now() + wait_dur;
        loop {
            if cancelled() {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            let step = (deadline - now).min(Duration::from_millis(35));
            std::thread::sleep(step);
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BandwidthProbeResult {
    /// Measured steady-state line speed in decimal Mbps (e.g., `280.4` Mbps).
    pub measured_mbps: f64,
    /// Measured steady-state throughput in MiB/s (e.g., `33.4` MB/s).
    pub measured_mb_s: f64,
    /// Computed 80% cap in KB/s to persist in `AppConfig::download_speed_limit_kbps`.
    pub cap_kbps: u64,
}

/// Build an OS-TLS `ureq::Agent` configured for fast streaming with short cancellable per-read timeouts.
pub fn build_accel_agent(read_timeout_secs: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    crate::engine::egress::agent(ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(18)))
        .timeout_per_read(Some(Duration::from_secs(read_timeout_secs)))
        .max_redirects(8)
        .proxy(None)
        .timeout_resolve(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(86400)))
        .build(), false)
}

/// Measure real internet line throughput using 4 parallel Cloudflare streams over ~2.5s,
/// discarding the initial 300ms TCP slow-start ramp so 250–1000+ Mbps lines measure accurately.
pub fn probe_auto_bandwidth_cap(cancel: &Arc<AtomicBool>) -> Result<BandwidthProbeResult> {
    let start = Instant::now();
    let warmup = Duration::from_millis(BANDWIDTH_PROBE_WARMUP_MS);
    let deadline = start + Duration::from_millis(BANDWIDTH_PROBE_TOTAL_MS);
    let stop = Arc::new(AtomicBool::new(false));
    let steady_bytes = Arc::new(AtomicU64::new(0));
    let steady_start_ns = Arc::new(AtomicU64::new(0));
    let steady_end_ns = Arc::new(AtomicU64::new(0));
    let any_ok = Arc::new(AtomicBool::new(false));

    let mut handles = Vec::with_capacity(BANDWIDTH_PROBE_STREAMS);
    for _ in 0..BANDWIDTH_PROBE_STREAMS {
        let cancel_c = Arc::clone(cancel);
        let stop_c = Arc::clone(&stop);
        let bytes_c = Arc::clone(&steady_bytes);
        let s_ns = Arc::clone(&steady_start_ns);
        let e_ns = Arc::clone(&steady_end_ns);
        let ok_c = Arc::clone(&any_ok);

        handles.push(std::thread::spawn(move || {
            let agent = build_accel_agent(1);
            let Ok(mut resp) = agent
                .get(CLOUDFLARE_SPEED_PROBE_URL)
                .header("User-Agent", DEFAULT_USER_AGENT)
                .header("Cache-Control", "no-store")
                .call()
            else {
                return;
            };
            ok_c.store(true, Ordering::Relaxed);
            let mut reader = resp.body_mut().as_reader();
            let mut buf = vec![0u8; 128 * 1024];

            while !cancel_c.load(Ordering::Relaxed)
                && !stop_c.load(Ordering::Relaxed)
                && Instant::now() < deadline
            {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let elapsed = start.elapsed();
                        if elapsed >= warmup {
                            let ns = elapsed.as_nanos().min(u64::MAX as u128) as u64;
                            let _ = s_ns.compare_exchange(
                                0,
                                ns,
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                            );
                            e_ns.fetch_max(ns, Ordering::Relaxed);
                            bytes_c.fetch_add(n as u64, Ordering::Relaxed);
                        }
                    }
                    Err(err)
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                        ) || per_read_timeout(&err) =>
                    {
                        continue;
                    }
                    Err(_) => break,
                }
            }
        }));
    }

    while Instant::now() < deadline && !cancel.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(40));
    }
    stop.store(true, Ordering::SeqCst);
    for h in handles {
        let _ = h.join();
    }

    if cancel.load(Ordering::Relaxed) {
        bail!("Bandwidth measurement cancelled.");
    }
    let total_steady = steady_bytes.load(Ordering::Relaxed);
    if !any_ok.load(Ordering::Relaxed) || total_steady < 64 * 1024 {
        bail!("Could not measure internet speed. Check your connection and try again.");
    }

    let t0_ns = steady_start_ns.load(Ordering::Relaxed);
    let t1_ns = steady_end_ns.load(Ordering::Relaxed);
    let window_secs = if t1_ns > t0_ns + 150_000_000 {
        ((t1_ns - t0_ns) as f64) / 1_000_000_000.0
    } else {
        ((BANDWIDTH_PROBE_TOTAL_MS - BANDWIDTH_PROBE_WARMUP_MS) as f64) / 1000.0
    }
    .max(0.25);

    let bytes_per_sec = total_steady as f64 / window_secs;
    let measured_mbps = (bytes_per_sec * 8.0) / 1_000_000.0;
    let measured_mb_s = bytes_per_sec / (1024.0 * 1024.0);
    let cap_kbps = compute_auto_80_cap_kbps(bytes_per_sec);

    Ok(BandwidthProbeResult {
        measured_mbps,
        measured_mb_s,
        cap_kbps,
    })
}

pub struct AccelDownloadOptions<'a> {
    pub wallpaper_id: &'a str,
    pub url: &'a str,
    pub dest_part: &'a Path,
    pub headers: &'a [(String, String)],
    pub known_total_bytes: u64,
    pub max_bytes: Option<u64>,
    pub speed_limit_kbps: u64,
    pub progress_prefix: Option<&'a str>,
}

fn apply_headers<B>(
    mut req: ureq::RequestBuilder<B>,
    headers: &[(String, String)],
) -> ureq::RequestBuilder<B> {
    let mut has_ua = false;
    let mut has_lang = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("range")
            || k.eq_ignore_ascii_case("host")
            || k.eq_ignore_ascii_case("content-length")
            || k.eq_ignore_ascii_case("accept-encoding")
        {
            continue;
        }
        if k.eq_ignore_ascii_case("user-agent") {
            has_ua = true;
        } else if k.eq_ignore_ascii_case("accept-language") {
            has_lang = true;
        }
        req = req.header(k.as_str(), v.as_str());
    }
    if !has_ua {
        req = req.header("User-Agent", DEFAULT_USER_AGENT);
    }
    if !has_lang {
        req = req.header("Accept-Language", DEFAULT_ACCEPT_LANGUAGE);
    }
    req
}

/// Parse total entity size from a `Content-Range: bytes 0-0/123456` header.
pub fn parse_content_range_total(header_val: &str) -> Option<u64> {
    let slash = header_val.rfind('/')?;
    let total_str = header_val[slash + 1..].trim();
    if total_str == "*" {
        return None;
    }
    total_str.parse::<u64>().ok().filter(|&n| n > 0)
}

fn range_matches(header: &str, start: u64, end: u64, total: u64) -> bool {
    let Some((unit, range)) = header.trim().split_once(' ') else { return false };
    unit.eq_ignore_ascii_case("bytes") && range.trim() == format!("{start}-{end}/{total}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RangeProbeOutcome {
    total_bytes: u64,
    supports_ranges: bool,
    range_rejected: bool,
    dead_status: Option<u16>,
}

/// Probe remote URL for total byte size and HTTP `Range` support.
/// Uses `HEAD` first, then a tiny 1-byte `GET Range: bytes=0-0` fallback so servers/CDNs
/// (including YouTube `googlevideo.com`) that reject `HEAD` or omit `Accept-Ranges` are still accelerated,
/// while recording explicit Range rejections (`403`/`405`/`416`/`429`) and dead links (`404`/`410`).
fn probe_range_support_with<A>(
    build_agent: &A,
    id: &str,
    url: &str,
    headers: &[(String, String)],
    known_total_bytes: u64,
) -> RangeProbeOutcome
where
    A: Fn(u64) -> ureq::Agent,
{
    let agent = build_agent(6);
    let mut head_dead = None;
    match apply_headers(agent.head(url), headers).media_call(id, VIDEO_ACCEPT) {
        Ok(resp) => {
            let len = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let ranges = resp
                .headers()
                .get("accept-ranges")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.to_ascii_lowercase().contains("bytes"));
            if ranges && len > 0 {
                return RangeProbeOutcome {
                    total_bytes: len,
                    supports_ranges: true,
                    range_rejected: false,
                    dead_status: None,
                };
            }
            if len > 0 && len < ACCEL_MIN_PARALLEL_BYTES {
                return RangeProbeOutcome {
                    total_bytes: len,
                    supports_ranges: false,
                    range_rejected: false,
                    dead_status: None,
                };
            }
        }
        Err(ureq::Error::StatusCode(code @ (404 | 410))) => {
            head_dead = Some(code);
        }
        Err(_) => {}
    }

    // 1-byte Range probe (`bytes=0-0`) confirms real `206 Partial Content` + `Content-Range` total.
    match apply_headers(agent.get(url), headers)
        .header("Range", "bytes=0-0")
        .media_call(id, VIDEO_ACCEPT)
    {
        Ok(resp) => {
            if resp.status().as_u16() == 206 {
                let total = resp
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range_total)
                    .unwrap_or(known_total_bytes);
                return RangeProbeOutcome {
                    total_bytes: total,
                    supports_ranges: total > 0,
                    range_rejected: false,
                    dead_status: None,
                };
            }
            let len = resp
                .headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(known_total_bytes);
            RangeProbeOutcome {
                total_bytes: len,
                supports_ranges: false,
                range_rejected: false,
                dead_status: None,
            }
        }
        Err(ureq::Error::StatusCode(code @ (404 | 410))) => RangeProbeOutcome {
            total_bytes: known_total_bytes,
            supports_ranges: false,
            range_rejected: false,
            dead_status: Some(head_dead.unwrap_or(code)),
        },
        Err(ureq::Error::StatusCode(403 | 405 | 416 | 429)) => RangeProbeOutcome {
            total_bytes: known_total_bytes,
            supports_ranges: false,
            range_rejected: true,
            dead_status: None,
        },
        Err(_) => RangeProbeOutcome {
            total_bytes: known_total_bytes,
            supports_ranges: false,
            range_rejected: false,
            dead_status: None,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParallelFallbackPlan {
    /// Upstream returned `404`/`410`: try at most 1 non-Range GET (in case only Range was 404), zero retries.
    DeadLink,
    /// Host rejected `Range` semantics (`405`, `416`, or `200 OK` ignoring `Range`): go straight to single-stream GET.
    SingleStreamDirect,
    /// Host throttled/denied 8 concurrent connections (`403`, `429`, `5xx`, or dropped chunks): try 2-worker Range, then single-stream GET.
    StepDownConcurrency,
}

fn classify_parallel_failure(err: &anyhow::Error) -> ParallelFallbackPlan {
    if let Some(uerr) = err.downcast_ref::<ureq::Error>() {
        return match uerr {
            ureq::Error::StatusCode(404 | 410) => ParallelFallbackPlan::DeadLink,
            ureq::Error::StatusCode(405 | 416) => ParallelFallbackPlan::SingleStreamDirect,
            _ => ParallelFallbackPlan::StepDownConcurrency,
        };
    }
    let msg = err.to_string();
    if msg.contains("ignored Range header") || msg.contains("Mismatched Content-Range") {
        ParallelFallbackPlan::SingleStreamDirect
    } else {
        ParallelFallbackPlan::StepDownConcurrency
    }
}

fn alternate_headers_for_403(
    media_url: &str,
    original_headers: &[(String, String)],
    attempt_idx: usize,
) -> Vec<(String, String)> {
    // Attempt 1 (retry #1): replace/add canonical site-root Referer (`https://host/`).
    // Attempt 2 (retry #2): omit Referer completely (covers signed object-storage URLs that reject Referer).
    let mut out: Vec<(String, String)> = original_headers
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case("referer"))
        .cloned()
        .collect();
    if attempt_idx == 1
        && let Some(origin_ref) = origin_referer_for_url(media_url)
    {
        out.push(("Referer".to_string(), origin_ref));
    }
    out
}

// ureq wraps its own per-read timer in io::ErrorKind::Other. An HTTP
// refusal, a failed policy check and a global deadline are never retryable.
pub(crate) fn per_read_timeout(err: &std::io::Error) -> bool {
    matches!(
        err.get_ref().and_then(|e| e.downcast_ref::<ureq::Error>()),
        Some(ureq::Error::Timeout(ureq::Timeout::PerRead))
    )
}

fn read_chunk_cancellable<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    cancel: &AtomicBool,
    abort: Option<&AtomicBool>,
    max_timeouts: u32,
) -> Result<usize> {
    let mut timeouts = 0u32;
    loop {
        if cancel.load(Ordering::Relaxed)
            || abort.is_some_and(|a| a.load(Ordering::Relaxed))
        {
            return Ok(0);
        }
        match reader.read(buf) {
            Ok(n) => return Ok(n),
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::Interrupted
                ) || per_read_timeout(&err) =>
            {
                timeouts += 1;
                if timeouts >= max_timeouts {
                    return Err(err.into());
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Download any direct HTTP/HTTPS media URL using up to 8 parallel range workers (`<= 10 MB`
/// work-stealing chunks + `256 KB` buffers + shared `TokenBucketLimiter`), stepping down cleanly
/// to low concurrency (`2` workers) and then a single rate-limited stream with bounded retries
/// whenever a host rejects Range requests (`403`, `405`, `416`, `429`) or throttles connections.
///
/// Returns `Ok(true)` on complete download, `Ok(false)` on user cancellation.
pub fn download_url_accelerated<F>(
    opts: &AccelDownloadOptions<'_>,
    cancel: &Arc<AtomicBool>,
    on_update: &mut F,
) -> Result<bool>
where
    F: FnMut(DownloadUpdate),
{
    download_url_accelerated_with_agent(opts, &build_accel_agent, true, cancel, on_update)
}

fn download_url_accelerated_with_agent<F, A>(
    opts: &AccelDownloadOptions<'_>,
    build_agent: &A,
    require_public_link: bool,
    cancel: &Arc<AtomicBool>,
    on_update: &mut F,
) -> Result<bool>
where
    F: FnMut(DownloadUpdate),
    A: Fn(u64) -> ureq::Agent + Sync,
{
    if cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }

    if !crate::engine::local_files::ordinary(opts.dest_part) {
        anyhow::bail!("Choose a local wallpaper folder without links or junctions");
    }
    if require_public_link && !crate::engine::egress::valid_link(opts.url) {
        anyhow::bail!("Expected a public web address");
    }
    let probe = probe_range_support_with(
        build_agent,
        opts.wallpaper_id,
        opts.url,
        opts.headers,
        opts.known_total_bytes,
    );
    if cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }
    let total_bytes = if probe.total_bytes > 0 {
        probe.total_bytes
    } else {
        opts.known_total_bytes
    };

    let limit_bytes = download_limit(opts.max_bytes);
    if total_bytes > limit_bytes {
        let limit_mb = limit_bytes / (1024 * 1024);
        bail!(
            "Wallpaper ({}) exceeds your Max Download Size limit ({limit_mb} MB). Increase or remove the limit in Settings.",
            format_bytes_human(total_bytes)
        );
    }

    let limiter = TokenBucketLimiter::new(opts.speed_limit_kbps);
    let mut single_stream_attempts = if probe.dead_status.is_some() {
        1
    } else {
        SINGLE_STREAM_MAX_ATTEMPTS
    };

    if probe.range_rejected && !sleep_cancellable(Duration::from_millis(250), cancel) {
        return Ok(false);
    }

    if probe.supports_ranges && total_bytes >= ACCEL_MIN_PARALLEL_BYTES {
        match download_parallel_work_stealing(
            opts,
            build_agent,
            total_bytes,
            ACCEL_PARALLEL_WORKERS,
            limiter.clone(),
            cancel,
            on_update,
        ) {
            Ok(done) => return Ok(done),
            Err(err) => {
                let _ = std::fs::remove_file(opts.dest_part);
                if cancel.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                match classify_parallel_failure(&err) {
                    ParallelFallbackPlan::DeadLink => {
                        log::warn!("8x Range worker hit missing upstream ({err}); verifying once via GET");
                        single_stream_attempts = 1;
                    }
                    ParallelFallbackPlan::SingleStreamDirect => {
                        log::warn!("8x Range rejected by host ({err}); falling back to single-stream GET");
                    }
                    ParallelFallbackPlan::StepDownConcurrency => {
                        log::warn!(
                            "8x Range throttled/rejected ({err}); stepping down to {ACCEL_FALLBACK_WORKERS}x Range"
                        );
                        if !sleep_cancellable(Duration::from_millis(350), cancel) {
                            return Ok(false);
                        }
                        match download_parallel_work_stealing(
                            opts,
                            build_agent,
                            total_bytes,
                            ACCEL_FALLBACK_WORKERS,
                            limiter.clone(),
                            cancel,
                            on_update,
                        ) {
                            Ok(done) => return Ok(done),
                            Err(err2) => {
                                let _ = std::fs::remove_file(opts.dest_part);
                                if cancel.load(Ordering::Relaxed) {
                                    return Ok(false);
                                }
                                if matches!(classify_parallel_failure(&err2), ParallelFallbackPlan::DeadLink) {
                                    single_stream_attempts = 1;
                                } else if !sleep_cancellable(Duration::from_millis(400), cancel) {
                                    return Ok(false);
                                }
                                log::warn!(
                                    "{ACCEL_FALLBACK_WORKERS}x Range also declined ({err2}); falling back to single-stream GET"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    let res = download_single_stream_with_retries(
        opts,
        build_agent,
        total_bytes,
        single_stream_attempts,
        limiter,
        cancel,
        on_update,
    );
    if res.is_err() {
        let _ = std::fs::remove_file(opts.dest_part);
    }
    res
}

fn download_parallel_work_stealing<F, A>(
    opts: &AccelDownloadOptions<'_>,
    build_agent: &A,
    total_bytes: u64,
    max_workers: usize,
    limiter: Option<Arc<TokenBucketLimiter>>,
    cancel: &Arc<AtomicBool>,
    on_update: &mut F,
) -> Result<bool>
where
    F: FnMut(DownloadUpdate),
    A: Fn(u64) -> ureq::Agent + Sync,
{
    let worker_cap = max_workers.clamp(1, ACCEL_PARALLEL_WORKERS);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(opts.dest_part)?;
    file.set_len(total_bytes)?;
    drop(file);

    // Choose chunk size so we fan out across `worker_cap` workers while keeping every single
    // HTTP Range request <= 10 MiB (defeating single-request throttling on YouTube / CDNs).
    let target_chunk = total_bytes
        .div_ceil(worker_cap as u64)
        .clamp(MIN_RANGE_CHUNK_BYTES, MAX_RANGE_CHUNK_BYTES);
    let worker_count = ((total_bytes.div_ceil(target_chunk)) as usize).clamp(1, worker_cap);

    let next_offset = Arc::new(AtomicU64::new(0));
    let downloaded = Arc::new(AtomicU64::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let finished_workers = Arc::new(AtomicUsize::new(0));

    let headers_arc = Arc::new(opts.headers.to_vec());
    let mut worker_agents = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        worker_agents.push(build_agent(1));
    }
    let mut handles = Vec::with_capacity(worker_count);

    for agent in worker_agents {
        let url_s = opts.url.to_string();
        let id = opts.wallpaper_id.to_owned();
        let path_s = opts.dest_part.to_path_buf();
        let headers_c = Arc::clone(&headers_arc);
        let cursor_c = Arc::clone(&next_offset);
        let dl_c = Arc::clone(&downloaded);
        let failed_c = Arc::clone(&failed);
        let fin_c = Arc::clone(&finished_workers);
        let cancel_c = Arc::clone(cancel);
        let limiter_c = limiter.clone();

        handles.push(std::thread::spawn(move || -> Result<()> {
            struct WorkerGuard {
                fin: Arc<AtomicUsize>,
                failed: Arc<AtomicBool>,
                ok: bool,
            }
            impl Drop for WorkerGuard {
                fn drop(&mut self) {
                    if !self.ok {
                        self.failed.store(true, Ordering::SeqCst);
                    }
                    self.fin.fetch_add(1, Ordering::SeqCst);
                }
            }
            let mut guard = WorkerGuard {
                fin: fin_c,
                failed: Arc::clone(&failed_c),
                ok: false,
            };

            let res = (|| -> Result<()> {
                let mut f = std::fs::OpenOptions::new().write(true).open(&path_s)?;
                let mut buf = vec![0u8; ACCEL_READ_BUF_BYTES];

                loop {
                    if cancel_c.load(Ordering::Relaxed) || failed_c.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let range_start = cursor_c.fetch_add(target_chunk, Ordering::SeqCst);
                    if range_start >= total_bytes {
                        break;
                    }
                    let range_end = (range_start + target_chunk - 1).min(total_bytes - 1);
                    let expected = range_end - range_start + 1;

                    // Up to 2 attempts per chunk on transient socket drop
                    let mut chunk_done = false;
                    let mut last_chunk_err: Option<anyhow::Error> = None;
                    for attempt in 0..2u8 {
                        if cancel_c.load(Ordering::Relaxed) || failed_c.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        if attempt > 0 {
                            std::thread::sleep(Duration::from_millis(200));
                        }
                        let call_res = apply_headers(agent.get(&url_s), &headers_c)
                            .header("Range", &format!("bytes={range_start}-{range_end}"))
                            .media_call(&id, VIDEO_ACCEPT);
                        let mut resp = match call_res {
                            Ok(r) => r,
                            // Do not hammer rejected ranges (`403`, `405`, `416`, `429`) or missing
                            // files (`404`, `410`) across parallel workers; step down cleanly outside.
                            Err(e @ ureq::Error::StatusCode(403 | 404 | 405 | 410 | 416 | 429)) => {
                                return Err(e.into());
                            }
                            Err(e) => {
                                last_chunk_err = Some(e.into());
                                continue;
                            }
                        };
                        if resp.status().as_u16() != 206 {
                            bail!("Server ignored Range header (HTTP {})", resp.status().as_u16());
                        }

                        let valid_range = resp
                            .headers()
                            .get("content-range")
                            .and_then(|value| value.to_str().ok())
                            .is_some_and(|value| range_matches(value, range_start, range_end, total_bytes));
                        if !valid_range {
                            bail!("Mismatched Content-Range, retrying as a single stream");
                        }
                        f.seek(SeekFrom::Start(range_start))?;
                        let mut reader = resp.body_mut().as_reader();
                        let mut written = 0u64;
                        let mut read_err: Option<anyhow::Error> = None;

                        while written < expected {
                            if cancel_c.load(Ordering::Relaxed) || failed_c.load(Ordering::Relaxed)
                            {
                                return Ok(());
                            }
                            let want = ((expected - written) as usize).min(buf.len());
                            let n = match read_chunk_cancellable(
                                &mut reader,
                                &mut buf[..want],
                                &cancel_c,
                                Some(&failed_c),
                                45,
                            ) {
                                Ok(n) => n,
                                Err(e) => {
                                    read_err = Some(e);
                                    break;
                                }
                            };
                            if cancel_c.load(Ordering::Relaxed) || failed_c.load(Ordering::Relaxed)
                            {
                                return Ok(());
                            }
                            if n == 0 {
                                break;
                            }
                            if let Some(ref lim) = limiter_c
                                && !lim.acquire(n, &cancel_c, Some(&failed_c))
                            {
                                return Ok(());
                            }
                            f.write_all(&buf[..n])?;
                            written += n as u64;
                            dl_c.fetch_add(n as u64, Ordering::Relaxed);
                        }

                        if written == expected {
                            chunk_done = true;
                            break;
                        }
                        // Roll back partial progress count before retrying this chunk
                        if written > 0 {
                            dl_c.fetch_sub(written, Ordering::Relaxed);
                        }
                        last_chunk_err = Some(read_err.unwrap_or_else(|| {
                            anyhow::anyhow!("Truncated Range chunk ({written}/{expected} bytes)")
                        }));
                    }
                    if !chunk_done {
                        return Err(last_chunk_err
                            .unwrap_or_else(|| anyhow::anyhow!("Range chunk download failed")));
                    }
                }
                f.flush()?;
                Ok(())
            })();

            if res.is_ok() {
                guard.ok = true;
            }
            res
        }));
    }

    let start = Instant::now();
    while finished_workers.load(Ordering::SeqCst) < worker_count {
        if !cancel.load(Ordering::Relaxed) {
            let done = downloaded.load(Ordering::Relaxed).min(total_bytes);
            let elapsed = start.elapsed().as_secs_f64().max(0.05);
            let (frac, label) = format_accel_progress(
                done,
                total_bytes,
                done as f64 / elapsed,
                opts.progress_prefix,
            );
            on_update(DownloadUpdate::Progress {
                fraction: frac,
                message: label,
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let mut first_err: Option<anyhow::Error> = None;
    for h in handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some(anyhow::anyhow!("Download worker panicked"));
                }
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(opts.dest_part);
        return Ok(false);
    }
    if let Some(err) = first_err {
        let _ = std::fs::remove_file(opts.dest_part);
        return Err(err);
    }

    let final_done = downloaded.load(Ordering::Relaxed);
    if final_done < total_bytes {
        let _ = std::fs::remove_file(opts.dest_part);
        bail!("Incomplete parallel download ({final_done}/{total_bytes} bytes)");
    }

    let elapsed = start.elapsed().as_secs_f64().max(0.05);
    let (_, label) = format_accel_progress(
        total_bytes,
        total_bytes,
        total_bytes as f64 / elapsed,
        opts.progress_prefix,
    );
    on_update(DownloadUpdate::Progress {
        fraction: 1.0,
        message: label,
    });
    Ok(true)
}

enum SingleStreamAttemptErr {
    Fatal(anyhow::Error),
    Retryable {
        err: anyhow::Error,
        was_403: bool,
        delay: Duration,
    },
}

fn download_single_stream_with_retries<F, A>(
    opts: &AccelDownloadOptions<'_>,
    build_agent: &A,
    fallback_total: u64,
    max_attempts: usize,
    limiter: Option<Arc<TokenBucketLimiter>>,
    cancel: &Arc<AtomicBool>,
    on_update: &mut F,
) -> Result<bool>
where
    F: FnMut(DownloadUpdate),
    A: Fn(u64) -> ureq::Agent,
{
    let total_attempts = max_attempts.max(1);
    let mut active_headers: Option<Vec<(String, String)>> = None;

    for attempt in 0..total_attempts {
        if cancel.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(opts.dest_part);
            return Ok(false);
        }
        let hdrs = active_headers.as_deref().unwrap_or(opts.headers);
        match download_single_stream_once(
            opts,
            hdrs,
            build_agent,
            fallback_total,
            limiter.clone(),
            cancel,
            on_update,
        ) {
            Ok(done) => return Ok(done),
            Err(SingleStreamAttemptErr::Fatal(err)) => {
                let _ = std::fs::remove_file(opts.dest_part);
                return Err(err);
            }
            Err(SingleStreamAttemptErr::Retryable { err, was_403, delay }) => {
                let _ = std::fs::remove_file(opts.dest_part);
                if attempt + 1 >= total_attempts || cancel.load(Ordering::Relaxed) {
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(false);
                    }
                    return Err(err);
                }
                if was_403 {
                    active_headers = Some(alternate_headers_for_403(
                        opts.url,
                        opts.headers,
                        attempt + 1,
                    ));
                }
                let backoff = if attempt == 0 { delay } else { delay.saturating_mul(2) };
                log::warn!(
                    "Single-stream download attempt {}/{} for '{}' failed ({err}); retrying in {}ms",
                    attempt + 1,
                    total_attempts,
                    opts.wallpaper_id,
                    backoff.as_millis()
                );
                if !sleep_cancellable(backoff, cancel) {
                    return Ok(false);
                }
            }
        }
    }
    unreachable!("total_attempts is always >= 1")
}

fn classify_ureq_single_stream_err(err: ureq::Error) -> SingleStreamAttemptErr {
    let friendly = anyhow::anyhow!("{}", crate::engine::discover::friendly_network_error(&err));
    match err {
        // Dead links (`404`/`410`) and client format errors must fail immediately without retries.
        ureq::Error::StatusCode(404 | 410 | 400 | 401 | 405 | 416) => {
            SingleStreamAttemptErr::Fatal(friendly)
        }
        ureq::Error::StatusCode(403) => SingleStreamAttemptErr::Retryable {
            err: friendly,
            was_403: true,
            delay: Duration::from_millis(500),
        },
        ureq::Error::StatusCode(429) => SingleStreamAttemptErr::Retryable {
            err: friendly,
            was_403: false,
            delay: Duration::from_millis(800),
        },
        ureq::Error::StatusCode(500..=599)
        | ureq::Error::Timeout(_)
        | ureq::Error::ConnectionFailed
        | ureq::Error::Io(_) => SingleStreamAttemptErr::Retryable {
            err: friendly,
            was_403: false,
            delay: Duration::from_millis(450),
        },
        _ => SingleStreamAttemptErr::Fatal(friendly),
    }
}

fn download_single_stream_once<F, A>(
    opts: &AccelDownloadOptions<'_>,
    headers: &[(String, String)],
    build_agent: &A,
    fallback_total: u64,
    limiter: Option<Arc<TokenBucketLimiter>>,
    cancel: &Arc<AtomicBool>,
    on_update: &mut F,
) -> std::result::Result<bool, SingleStreamAttemptErr>
where
    F: FnMut(DownloadUpdate),
    A: Fn(u64) -> ureq::Agent,
{
    let agent = build_agent(4);
    let mut resp = apply_headers(agent.get(opts.url), headers)
        .media_call(opts.wallpaper_id, VIDEO_ACCEPT)
        .map_err(classify_ureq_single_stream_err)?;

    let declared_length = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0);
    let stream_total = declared_length.unwrap_or(fallback_total);

    let limit_bytes = download_limit(opts.max_bytes);
    if stream_total > limit_bytes {
        let limit_mb = limit_bytes / (1024 * 1024);
        return Err(SingleStreamAttemptErr::Fatal(anyhow::anyhow!(
            "Wallpaper ({}) exceeds your Max Download Size limit ({limit_mb} MB). Increase or remove the limit in Settings.",
            format_bytes_human(stream_total)
        )));
    }

    let mut reader = resp.body_mut().as_reader();
    let mut out = std::fs::File::create(opts.dest_part)
        .map_err(|e| SingleStreamAttemptErr::Fatal(e.into()))?;
    let mut buf = vec![0u8; ACCEL_READ_BUF_BYTES];
    let mut downloaded: u64 = 0;
    let start = Instant::now();
    let mut last_emit: Option<Instant> = None;

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(out);
            let _ = std::fs::remove_file(opts.dest_part);
            return Ok(false);
        }
        let n = match read_chunk_cancellable(&mut reader, &mut buf, cancel, None, 12) {
            Ok(n) => n,
            Err(err) => {
                drop(out);
                let _ = std::fs::remove_file(opts.dest_part);
                let wrapped = if err.downcast_ref::<std::io::Error>().is_some_and(per_read_timeout) {
                    err.context("The video transfer timed out. Check your connection and retry.")
                } else {
                    err
                };
                return Err(SingleStreamAttemptErr::Retryable {
                    err: wrapped,
                    was_403: false,
                    delay: Duration::from_millis(450),
                });
            }
        };
        if cancel.load(Ordering::Relaxed) {
            drop(out);
            let _ = std::fs::remove_file(opts.dest_part);
            return Ok(false);
        }
        if n == 0 {
            break;
        }
        if let Some(ref lim) = limiter
            && !lim.acquire(n, cancel, None)
        {
            drop(out);
            let _ = std::fs::remove_file(opts.dest_part);
            return Ok(false);
        }
        downloaded += n as u64;
        let limit_bytes = download_limit(opts.max_bytes);
        if downloaded > limit_bytes {
            drop(out);
            let _ = std::fs::remove_file(opts.dest_part);
            let limit_mb = limit_bytes / (1024 * 1024);
            return Err(SingleStreamAttemptErr::Fatal(anyhow::anyhow!(
                "Download exceeded your Max Download Size limit ({limit_mb} MB). Increase or remove the limit in Settings."
            )));
        }
        out.write_all(&buf[..n])
            .map_err(|e| SingleStreamAttemptErr::Fatal(e.into()))?;
        if last_emit.is_none_or(|t| t.elapsed() >= Duration::from_millis(100)) {
            let elapsed = start.elapsed().as_secs_f64().max(0.05);
            let (frac, label) = format_accel_progress(
                downloaded,
                stream_total,
                downloaded as f64 / elapsed,
                opts.progress_prefix,
            );
            on_update(DownloadUpdate::Progress {
                fraction: frac,
                message: label,
            });
            last_emit = Some(Instant::now());
        }
    }
    out.flush()
        .map_err(|e| SingleStreamAttemptErr::Fatal(e.into()))?;
    drop(out);

    if let Some(expected) = declared_length
        && downloaded != expected
    {
        return Err(SingleStreamAttemptErr::Retryable {
            err: anyhow::anyhow!("Incomplete stream ({downloaded}/{expected} bytes)"),
            was_403: false,
            delay: Duration::from_millis(450),
        });
    }
    if downloaded < 16 * 1024 {
        let _ = std::fs::remove_file(opts.dest_part);
        return Err(SingleStreamAttemptErr::Fatal(anyhow::anyhow!(
            "Downloaded file was too small ({downloaded} bytes)"
        )));
    }

    let elapsed = start.elapsed().as_secs_f64().max(0.05);
    let (_, label) = format_accel_progress(
        downloaded,
        stream_total.max(downloaded),
        downloaded as f64 / elapsed,
        opts.progress_prefix,
    );
    on_update(DownloadUpdate::Progress {
        fraction: 1.0,
        message: label,
    });
    Ok(true)
}

pub(crate) fn download_limit(requested: Option<u64>) -> u64 {
    const MAX: u64 = 100 * 1024 * 1024 * 1024;
    requested.unwrap_or(MAX).min(MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_body_timeout_is_distinct_from_permanent_http_failures() {
        let err = ureq::Error::Timeout(ureq::Timeout::PerRead).into_io();
        assert!(per_read_timeout(&err));
        let contextual = anyhow::Error::new(err).context("transfer timed out");
        assert!(contextual.downcast_ref::<std::io::Error>().is_some_and(per_read_timeout));
        for code in [403, 404, 429] {
            assert!(!per_read_timeout(&ureq::Error::StatusCode(code).into_io()));
        }
        assert!(!per_read_timeout(&std::io::Error::other("disk")));
    }

    #[test]
    fn read_chunk_cancellable_retries_ureq_per_read_timeout_and_bounds_stalls() {
        struct FlakyPerReadReader {
            timeouts_left: u32,
            payload: &'static [u8],
            sent: bool,
        }
        impl Read for FlakyPerReadReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.timeouts_left > 0 {
                    self.timeouts_left -= 1;
                    return Err(ureq::Error::Timeout(ureq::Timeout::PerRead).into_io());
                }
                if self.sent {
                    return Ok(0);
                }
                self.sent = true;
                let n = self.payload.len().min(buf.len());
                buf[..n].copy_from_slice(&self.payload[..n]);
                Ok(n)
            }
        }

        let cancel = AtomicBool::new(false);
        let mut buf = [0u8; 32];

        // Transient PerRead stalls (2 < max_timeouts 3) must retry and read the payload cleanly.
        let mut recovering = FlakyPerReadReader {
            timeouts_left: 2,
            payload: b"hello-4k",
            sent: false,
        };
        let n = read_chunk_cancellable(&mut recovering, &mut buf, &cancel, None, 3).unwrap();
        assert_eq!(&buf[..n], b"hello-4k");

        // Persistent PerRead stalls (>= max_timeouts 3) must abort cleanly and preserve PerRead.
        let mut stalled = FlakyPerReadReader {
            timeouts_left: 5,
            payload: b"never",
            sent: false,
        };
        let err = read_chunk_cancellable(&mut stalled, &mut buf, &cancel, None, 3).unwrap_err();
        assert!(err.downcast_ref::<std::io::Error>().is_some_and(per_read_timeout));
    }

    #[test]
    fn download_budget_keeps_stricter_limit() {
        assert_eq!(download_limit(Some(500)), 500);
        assert_eq!(download_limit(Some(u64::MAX)), download_limit(None));
        assert_eq!(download_limit(None), 100 * 1024 * 1024 * 1024);
    }

    #[test]
    fn mb_and_gb_formatting_switches_cleanly_at_1024_mb() {
        assert_eq!(format_bytes_human(512 * 1024), "512 KB");
        assert_eq!(format_bytes_human(42 * 1024 * 1024), "42.0 MB");
        assert_eq!(format_bytes_human(1024 * 1024 * 1024), "1.0 GB");
        // 89,990.3 MiB must render cleanly as `87.9 GB` (never `89990.3 MB`)
        let big = (87.9_f64 * 1024.0 * 1024.0 * 1024.0).round() as u64;
        assert_eq!(format_bytes_human(big), "87.9 GB");
        assert_eq!(format_bytes_compact(big, true), "~87.9 GB");
        assert_eq!(format_bytes_compact(42 * 1024 * 1024, false), "42 MB");
        assert_eq!(format_mb_human(89_990.3), "87.9 GB");
        assert_eq!(format_mb_human(680.4), "680.4 MB");

        let (frac, label) = format_accel_progress(big / 2, big, 28.0 * 1024.0 * 1024.0, Some("4K"));
        assert!((frac - 0.5).abs() < 0.01);
        assert!(label.contains("GB"), "Expected GB formatting in '{label}'");
        assert!(!label.contains("89990"), "Must not print raw tens-of-thousands MB");
    }

    #[test]
    fn auto_80_cap_math_handles_high_speed_lines_and_edge_cases() {
        // 280 Mbps decimal = 35,000,000 B/s -> 80% = 28,000,000 B/s = 27,344 KB/s (~26.7 MiB/s)
        let cap_280 = compute_auto_80_cap_kbps(35_000_000.0);
        assert!((27_300..=27_400).contains(&cap_280), "got {cap_280}");
        // 1000 Mbps decimal = 125,000,000 B/s -> 80% = 97,656 KB/s
        let cap_1g = compute_auto_80_cap_kbps(125_000_000.0);
        assert!((97_600..=97_700).contains(&cap_1g), "got {cap_1g}");
        // Very slow / NaN / zero clamps cleanly to minimum floor
        assert_eq!(compute_auto_80_cap_kbps(0.0), MIN_AUTO_CAP_KBPS);
        assert_eq!(compute_auto_80_cap_kbps(f64::NAN), MIN_AUTO_CAP_KBPS);
        assert_eq!(compute_auto_80_cap_kbps(100_000.0), MIN_AUTO_CAP_KBPS);
        assert_eq!(format_speed_limit_kbps(0), "Unlimited");
        assert_eq!(format_speed_limit_kbps(5120), "5 MB/s");
        assert_eq!(format_speed_limit_kbps(28_672), "28 MB/s");
    }

    #[test]
    fn available_burst_does_not_override_cancellation_or_a_failed_peer() {
        let limiter = TokenBucketLimiter::new(1024).unwrap();
        let yes = AtomicBool::new(true);
        let no = AtomicBool::new(false);
        assert!(!limiter.acquire(64, &yes, None));
        assert!(!limiter.acquire(64, &no, Some(&yes)));
        assert_eq!(limiter.state.lock().unwrap().tokens, limiter.burst_bytes);
        assert!(limiter.acquire(64, &no, Some(&no)));
    }

    #[test]
    fn token_bucket_enforces_rate_cap_and_aborts_immediately_on_cancel() {
        assert!(TokenBucketLimiter::new(0).is_none());

        // 1024 KB/s (1 MiB/s), burst = 204.8 KiB -> consuming 512 KiB must wait ~300ms
        let lim = TokenBucketLimiter::new(1024).unwrap();
        let cancel = AtomicBool::new(false);
        let t0 = Instant::now();
        for _ in 0..8 {
            assert!(lim.acquire(64 * 1024, &cancel, None));
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(200),
            "Limiter should pace throughput (~300ms expected), got {elapsed:?}"
        );

        // Cancel must interrupt a long wait within < 120ms
        let slow = TokenBucketLimiter::new(512).unwrap();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let c2 = Arc::clone(&cancel_flag);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            c2.store(true, Ordering::Relaxed);
        });
        let t1 = Instant::now();
        // Ask for 2 MiB at 512 KB/s (~4s wait) -> must abort promptly when cancelled
        let ok = slow.acquire(2 * 1024 * 1024, &cancel_flag, None);
        assert!(!ok, "acquire must return false when cancelled");
        assert!(
            t1.elapsed() < Duration::from_millis(400),
            "Cancel took too long: {:?}",
            t1.elapsed()
        );
    }

    #[test]
    fn ranges_must_match_requested_chunk_and_total() {
        assert!(range_matches("bytes 1024-2047/4096", 1024, 2047, 4096));
        assert!(!range_matches("bytes 0-1023/4096", 1024, 2047, 4096));
        assert!(!range_matches("bytes 1024-2047/8192", 1024, 2047, 4096));
        assert!(!range_matches("bytes */4096", 1024, 2047, 4096));
    }

    #[test]
    fn parses_content_range_headers_cleanly() {
        assert_eq!(parse_content_range_total("bytes 0-0/123456789"), Some(123_456_789));
        assert_eq!(parse_content_range_total("bytes 0-1023/*"), None);
        assert_eq!(parse_content_range_total("invalid"), None);
    }

    #[test]
    fn browser_media_headers_derive_clean_site_origin_referers() {
        assert_eq!(
            origin_referer_for_url("https://cdn.motionbgs.com/dl/4k/2055/"),
            Some("https://motionbgs.com/".to_string())
        );
        assert_eq!(
            origin_referer_for_url("https://go.moewalls.com/download.php?video=abc"),
            Some("https://moewalls.com/".to_string())
        );
        assert_eq!(
            origin_referer_for_url("https://cdn.example.org/videos/forest.mp4"),
            Some("https://cdn.example.org/".to_string())
        );
        assert_eq!(
            origin_referer_for_url("https://user@cdn.example.org/videos/forest.mp4"),
            None
        );

        // When explicit_referer is a direct `.mp4` URL itself, normalize to site-root origin.
        let direct_hdrs = browser_media_headers(
            "https://cdn.example.org/videos/forest.mp4",
            Some("https://cdn.example.org/videos/forest.mp4"),
        );
        let ref_val = direct_hdrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
            .map(|(_, v)| v.as_str());
        assert_eq!(ref_val, Some("https://cdn.example.org/"));

        // When explicit_referer is an HTML page URL, preserve it verbatim.
        let page_hdrs = browser_media_headers(
            "https://cdn.example.org/videos/forest.mp4",
            Some("https://example.org/wallpapers/forest-4k"),
        );
        let page_ref = page_hdrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("referer"))
            .map(|(_, v)| v.as_str());
        assert_eq!(page_ref, Some("https://example.org/wallpapers/forest-4k"));
    }

    fn loopback_test_agent(read_timeout_secs: u64) -> ureq::Agent {
        ureq::Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(3)))
            .timeout_recv_response(Some(Duration::from_secs(5)))
            .timeout_per_read(Some(Duration::from_secs(read_timeout_secs.max(1))))
            .proxy(None)
            .build()
            .new_agent()
    }

    #[test]
    fn rejected_range_codes_403_405_416_429_fall_back_to_single_stream_get() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let payload: Vec<u8> = (0..(4 * 1024 * 1024 + 8192))
            .map(|i| ((i * 31 + 7) & 0xFF) as u8)
            .collect();
        let total = payload.len();

        for reject_code in [403u16, 405, 416, 429] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let body_arc = Arc::new(payload.clone());
            let body_srv = Arc::clone(&body_arc);
            let saw_single_get = Arc::new(AtomicBool::new(false));
            let saw_srv = Arc::clone(&saw_single_get);

            let srv = std::thread::spawn(move || {
                while !saw_srv.load(Ordering::SeqCst) {
                    let Ok((mut conn, _)) = listener.accept() else {
                        break;
                    };
                    let _ = conn.set_read_timeout(Some(Duration::from_secs(3)));
                    let req_lines: Vec<String> = BufReader::new(&conn)
                        .lines()
                        .map_while(std::result::Result::ok)
                        .take_while(|l| !l.is_empty())
                        .collect();
                    if req_lines.is_empty() {
                        continue;
                    }
                    let first = req_lines[0].to_ascii_lowercase();
                    let has_range = req_lines
                        .iter()
                        .any(|l| l.to_ascii_lowercase().starts_with("range:"));

                    if first.starts_with("head ") {
                        let _ = write!(
                            conn,
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                        );
                    } else if has_range {
                        let _ = write!(
                            conn,
                            "HTTP/1.1 {reject_code} Range Rejected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                    } else {
                        saw_srv.store(true, Ordering::SeqCst);
                        let _ = write!(
                            conn,
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                        );
                        let _ = conn.write_all(&body_srv);
                    }
                }
            });

            let dir = std::env::temp_dir().join(format!(
                "ow_range_fb_{reject_code}_{}",
                std::process::id()
            ));
            let _ = std::fs::create_dir_all(&dir);
            let part = dir.join("stream.part");
            let url = format!("http://{addr}/video.mp4");
            let headers = browser_media_headers(&url, None);
            let opts = AccelDownloadOptions {
                wallpaper_id: "test_fb",
                url: &url,
                dest_part: &part,
                headers: &headers,
                known_total_bytes: 0,
                max_bytes: None,
                speed_limit_kbps: 0,
                progress_prefix: Some("4K"),
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let ok = download_url_accelerated_with_agent(
                &opts,
                &loopback_test_agent,
                false,
                &cancel,
                &mut |_| {},
            )
            .unwrap_or_else(|e| panic!("Fallback failed for HTTP {reject_code}: {e}"));
            assert!(ok);
            assert!(saw_single_get.load(Ordering::SeqCst));
            let saved = std::fs::read(&part).unwrap();
            assert_eq!(saved.len(), total);
            assert_eq!(saved, payload);
            let _ = std::fs::remove_dir_all(&dir);
            let _ = srv.join();
        }
    }

    #[test]
    fn eight_worker_throttle_steps_down_to_two_worker_range_and_dead_404_fails_fast() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        // 1. Server allows <= 2 concurrent Range chunks; rejects smaller 8-worker chunks with 429
        let payload: Vec<u8> = (0..(4 * 1024 * 1024))
            .map(|i| ((i * 17 + 3) & 0xFF) as u8)
            .collect();
        let total = payload.len();
        let two_worker_chunk = total.div_ceil(ACCEL_FALLBACK_WORKERS);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body_srv = Arc::new(payload.clone());
        let done_flag = Arc::new(AtomicBool::new(false));
        let done_srv = Arc::clone(&done_flag);
        let two_worker_hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&two_worker_hits);

        let srv = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(false);
            while !done_srv.load(Ordering::SeqCst) {
                let Ok((mut conn, _)) = listener.accept() else {
                    break;
                };
                let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                let req_lines: Vec<String> = BufReader::new(&conn)
                    .lines()
                    .map_while(std::result::Result::ok)
                    .take_while(|l| !l.is_empty())
                    .collect();
                if req_lines.is_empty() {
                    continue;
                }
                let first = req_lines[0].to_ascii_lowercase();
                if first.starts_with("head ") {
                    let _ = write!(
                        conn,
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    continue;
                }
                let range_hdr = req_lines
                    .iter()
                    .find_map(|l| {
                        let low = l.to_ascii_lowercase();
                        low.strip_prefix("range:").map(|v| v.trim().to_string())
                    })
                    .unwrap_or_default();
                if let Some(spec) = range_hdr.strip_prefix("bytes=")
                    && let Some((s_str, e_str)) = spec.split_once('-')
                    && let (Ok(s), Ok(e)) = (s_str.parse::<usize>(), e_str.parse::<usize>())
                {
                    let len = e.saturating_sub(s) + 1;
                    if len < two_worker_chunk {
                        // Simulate 8-worker burst rejection (429 Too Many Requests)
                        let _ = write!(
                            conn,
                            "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                    } else {
                        let prev = hits_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        let _ = write!(
                            conn,
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Range: bytes {s}-{e}/{total}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                        );
                        let _ = conn.write_all(&body_srv[s..=e]);
                        if prev >= ACCEL_FALLBACK_WORKERS {
                            done_srv.store(true, Ordering::SeqCst);
                        }
                    }
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("ow_stepdown_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let part = dir.join("stepdown.part");
        let url = format!("http://{addr}/video.mp4");
        let headers = browser_media_headers(&url, None);
        let opts = AccelDownloadOptions {
            wallpaper_id: "test_step",
            url: &url,
            dest_part: &part,
            headers: &headers,
            known_total_bytes: 0,
            max_bytes: None,
            speed_limit_kbps: 0,
            progress_prefix: Some("4K"),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let ok = download_url_accelerated_with_agent(
            &opts,
            &loopback_test_agent,
            false,
            &cancel,
            &mut |_| {},
        )
        .unwrap();
        done_flag.store(true, Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(addr);
        let _ = srv.join();
        assert!(ok);
        assert_eq!(two_worker_hits.load(Ordering::SeqCst), ACCEL_FALLBACK_WORKERS);
        assert_eq!(std::fs::read(&part).unwrap(), payload);

        // 2. Dead 404 link fails fast without retrying single-stream 3 times
        let l404 = TcpListener::bind("127.0.0.1:0").unwrap();
        let a404 = l404.local_addr().unwrap();
        let req_count = Arc::new(AtomicUsize::new(0));
        let rc_srv = Arc::clone(&req_count);
        let srv404 = std::thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut conn, _)) = l404.accept() else {
                    break;
                };
                let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
                let lines: Vec<String> = BufReader::new(&conn)
                    .lines()
                    .map_while(std::result::Result::ok)
                    .take_while(|l| !l.is_empty())
                    .collect();
                if lines.is_empty() {
                    break;
                }
                let n = rc_srv.fetch_add(1, Ordering::SeqCst) + 1;
                let _ = write!(
                    conn,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                if n >= 3 {
                    break;
                }
            }
        });

        let part404 = dir.join("dead.part");
        let url404 = format!("http://{a404}/missing.mp4");
        let opts404 = AccelDownloadOptions {
            wallpaper_id: "test_404",
            url: &url404,
            dest_part: &part404,
            headers: &headers,
            known_total_bytes: 0,
            max_bytes: None,
            speed_limit_kbps: 0,
            progress_prefix: None,
        };
        let err = download_url_accelerated_with_agent(
            &opts404,
            &loopback_test_agent,
            false,
            &cancel,
            &mut |_| {},
        )
        .unwrap_err();
        let _ = std::net::TcpStream::connect(a404);
        let _ = srv404.join();
        assert!(err.to_string().contains("404"), "Expected 404 message, got: {err}");
        // HEAD (1) + Range probe (1) + at most 1 non-Range GET (1) = 3 total (zero multi-second retry loop)
        assert!(req_count.load(Ordering::SeqCst) <= 3);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
