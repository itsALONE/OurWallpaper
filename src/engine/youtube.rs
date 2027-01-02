use crate::engine::egress::{HTML_ACCEPT, MediaRequest, VIDEO_ACCEPT};
use crate::config::{CustomWallpaperKind, bin_dir};
use crate::engine::net_accel::{
    AccelDownloadOptions, browser_media_headers, download_url_accelerated, format_bytes_human,
    format_mb_human, origin_referer_for_url,
};
use crate::engine::renderer::HeadlessVideoUploader;
use crate::engine::steam_workshop::{
    SteamWorkshopDetails, download_steam_workshop_wallpaper, extract_steam_workshop_id,
    fetch_workshop_details, is_steam_workshop_url,
};
use crate::engine::video::{
    HighResSleeper, VideoDecoder, VideoFrameBuffer, probe_video_specs, verify_video_decodes,
};
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock, RwLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

static BACKEND_PART_SEQ: AtomicU64 = AtomicU64::new(0);
static DETECTED_JS_RUNTIME_ARGS: OnceLock<Vec<String>> = OnceLock::new();
static ACTIVE_YT_COOKIES_BROWSER: OnceLock<RwLock<String>> = OnceLock::new();

/// Configure the optional browser profile for `--cookies-from-browser` across YouTube probes
/// and downloads (`""` disables cookies; allowed: `edge`, `chrome`, `brave`, `firefox`, `opera`).
pub fn set_active_youtube_cookies_browser(browser: &str) {
    let clean = crate::config::sanitize_cookies_browser(browser);
    let lock = ACTIVE_YT_COOKIES_BROWSER.get_or_init(|| RwLock::new(String::new()));
    if let Ok(mut guard) = lock.write() {
        *guard = clean;
    }
}

pub(crate) fn active_youtube_cookies_browser() -> Option<String> {
    let lock = ACTIVE_YT_COOKIES_BROWSER.get_or_init(|| RwLock::new(String::new()));
    lock.read()
        .ok()
        .map(|g| g.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Returns `true` strictly for YouTube domains (`youtube.com`, `youtu.be`, `youtube-nocookie.com`)
/// so optional `--cookies-from-browser` credentials are NEVER forwarded to arbitrary third-party hosts.
pub(crate) fn is_youtube_host(url: &str) -> bool {
    let Some(host) = extract_url_host(url) else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    ["youtube.com", "youtu.be", "youtube-nocookie.com"]
        .iter()
        .any(|d| h == *d || h.ends_with(&format!(".{d}")))
}

/// Shared CLI flags appended to every `yt-dlp` invocation:
/// - `--ignore-config` prevents local/user `yt-dlp.conf` files from injecting `--exec` or breaking `--print`/`-J` parsing.
/// - `--force-ipv4` avoids YouTube's aggressive residential IPv6 `/64` bot-check blocks
///   (callers fall back to `force_ipv4 = false` automatically on IPv6-only networks).
/// - Detected local JS runtimes (`deno`/`node`/`bun`/`quickjs`) unlock full 4K/2K formats.
/// - Optional `--cookies-from-browser <browser>` when explicitly enabled in Settings AND `allow_cookies == true`.
pub(crate) fn yt_dlp_common_args_for_url(force_ipv4: bool, allow_cookies: bool) -> Vec<String> {
    let mut args = vec!["--ignore-config".to_string()];
    if force_ipv4 {
        args.push("--force-ipv4".to_string());
    }
    args.extend(detect_js_runtime_args().iter().cloned());
    if allow_cookies
        && let Some(browser) = active_youtube_cookies_browser()
    {
        args.push("--cookies-from-browser".to_string());
        args.push(browser);
    }
    args
}

#[cfg(test)]
pub(crate) fn yt_dlp_common_args(force_ipv4: bool) -> Vec<String> {
    yt_dlp_common_args_for_url(force_ipv4, true)
}

/// Resolve an executable strictly inside `%SystemRoot%\System32` so PATH/CWD hijacking cannot
/// intercept built-in Windows tools such as `taskkill.exe`.
pub(crate) fn system32_exe(name: &str) -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join(name)
}

/// Generate an unpredictable per-invocation hex nonce for `yt-dlp --print` output markers so
/// untrusted video metadata or stderr cannot forge `OURWALLPAPER_FILE:` paths.
fn next_marker_nonce() -> String {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut std::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
    let mut bytes = [0u8; 8];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status == 0 {
        let mut out = String::with_capacity(16);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        return out;
    }
    let nanos = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("{:016x}", nanos ^ (u64::from(std::process::id()) << 32))
}

/// Read raw bytes from a child process pipe up to `max_bytes` and decode lossily as UTF-8.
/// Prevents Windows CP1252 bytes (e.g., curly apostrophe `0x92` in `"you’re not a bot"`) from
/// making `Read::read_to_string` fail with `InvalidData` and silently drop the entire stderr!
pub(crate) fn read_pipe_lossy_to_string<R: Read>(stream: R, max_bytes: usize) -> String {
    let mut buf = Vec::new();
    let mut limited = stream.take(max_bytes as u64);
    let _ = limited.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Stream lines from a child process pipe using raw byte splitting (`read_until(b'\n')`) +
/// lossy UTF-8 conversion so non-UTF8 Windows CP1252 bytes never terminate line reading early.
fn for_each_pipe_line_lossy<R: Read, F: FnMut(String)>(stream: R, mut on_line: F) {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::with_capacity(256);
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                on_line(String::from_utf8_lossy(&buf).into_owned());
            }
            Err(_) => break,
        }
    }
}
const APP_USER_AGENT: &str = concat!("OurWallpaper/", env!("CARGO_PKG_VERSION"), " (Windows)");
const MAX_ADVERTISED_BYTES: u64 = 100 * 1024 * 1024 * 1024; // 100 GB sanity ceiling

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MIN_LOCAL_BIN_BYTES: u64 = 1_000_000; // > 1 MB sanity check to reject corrupt/0-byte partials
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
// Update together after checking the exact yt-dlp.exe row of the tagged SHA2-256SUMS
// against GitHub's release asset digest. Never chase a mutable "latest" at runtime.
const YT_DLP_DOWNLOAD_URL: &str =
    "https://github.com/yt-dlp/yt-dlp/releases/download/2026.12.12/yt-dlp.exe";
const YT_DLP_SHA256: &str = "4ecf269cf8d492df9a1e5c8b52658a2b531bb18cb7739045229707fa3d8c76b6";
const MAX_BACKEND_BYTES: u64 = 128 * 1024 * 1024;
#[cfg(test)]
const FINAL_PATH_PREFIX: &str = "OURWALLPAPER_FILE:";
#[cfg(test)]
const FINAL_TITLE_PREFIX: &str = "OURWALLPAPER_TITLE:";
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QualityTier {
    P480,
    P720,
    P1080,
    P1440,
    P2160,
}

impl QualityTier {
    pub const ALL: [QualityTier; 5] = [
        QualityTier::P480,
        QualityTier::P720,
        QualityTier::P1080,
        QualityTier::P1440,
        QualityTier::P2160,
    ];

    pub fn height(self) -> u32 {
        match self {
            Self::P480 => 480,
            Self::P720 => 720,
            Self::P1080 => 1080,
            Self::P1440 => 1440,
            Self::P2160 => 2160,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::P480 => "480p",
            Self::P720 => "720p",
            Self::P1080 => "1080p",
            Self::P1440 => "2K",
            Self::P2160 => "4K",
        }
    }

    fn bucket_min_height(self) -> u32 {
        match self {
            Self::P480 => 360,
            Self::P720 => 600,
            Self::P1080 => 900,
            Self::P1440 => 1200,
            Self::P2160 => 1800,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierAvailability {
    pub tier: QualityTier,
    pub available: bool,
    pub has_60fps: bool,
    pub size_30fps_bytes: u64,
    pub size_30fps_estimated: bool,
    pub size_60fps_bytes: u64,
    pub size_60fps_estimated: bool,
}

impl TierAvailability {
    pub fn unavailable(tier: QualityTier) -> Self {
        Self {
            tier,
            available: false,
            has_60fps: false,
            size_30fps_bytes: 0,
            size_30fps_estimated: false,
            size_60fps_bytes: 0,
            size_60fps_estimated: false,
        }
    }

    /// Return `(bytes, is_estimated)` for the selected frame rate (`30` or `60`), falling back
    /// cleanly to whichever FPS tier has size data if only one is known.
    pub fn size_for_fps(self, fps: u32) -> Option<(u64, bool)> {
        if fps > 30 && self.has_60fps && self.size_60fps_bytes > 0 {
            Some((self.size_60fps_bytes, self.size_60fps_estimated))
        } else if self.size_30fps_bytes > 0 {
            Some((self.size_30fps_bytes, self.size_30fps_estimated))
        } else if self.size_60fps_bytes > 0 {
            Some((self.size_60fps_bytes, self.size_60fps_estimated))
        } else {
            None
        }
    }
}

/// Resolved direct video-only stream metadata parsed from `yt-dlp -J` JSON so full-video
/// imports can bypass single-stream YouTube throttling via our 8-connection Rust HTTP Range accelerator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedYtStream {
    pub format_id: String,
    pub url: String,
    pub extension: String,
    pub headers: Vec<(String, String)>,
    pub filesize: u64,
    pub is_estimated: bool,
    pub is_direct_range_eligible: bool,
    pub vcodec: String,
    pub bitrate_kbps: u32,
    pub fps: u32,
}

/// Optional pre-download clip segment (`[start_secs, end_secs]`) for long videos (`> 120s`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipRange {
    pub start_secs: u64,
    pub end_secs: u64,
}

impl ClipRange {
    pub fn duration_secs(self) -> u64 {
        self.end_secs.saturating_sub(self.start_secs)
    }
}

/// Parse `SS`, `MM:SS`, or `HH:MM:SS` into total seconds.
pub fn parse_timestamp_secs(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        1 => parts[0].parse::<u64>().ok(),
        2 => {
            let m: u64 = parts[0].parse().ok()?;
            let sec: u64 = parts[1].parse().ok()?;
            if sec >= 60 {
                return None;
            }
            m.checked_mul(60)?.checked_add(sec)
        }
        3 => {
            let h: u64 = parts[0].parse().ok()?;
            let m: u64 = parts[1].parse().ok()?;
            let sec: u64 = parts[2].parse().ok()?;
            if m >= 60 || sec >= 60 {
                return None;
            }
            h.checked_mul(3600)?
                .checked_add(m.checked_mul(60)?)?
                .checked_add(sec)
        }
        _ => None,
    }
}

/// Format seconds cleanly as `0:24`, `12:05`, or `12:00:00`.
pub fn format_duration_hms(total_secs: u64) -> String {
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Format seconds for editable clip inputs (`00:00`, `00:30`, `01:05:00`).
pub fn format_timestamp_input(total_secs: u64) -> String {
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Validate editable Start/End clip timestamp inputs against `duration_secs`.
pub fn validate_clip_range(
    start_raw: &str,
    end_raw: &str,
    duration_secs: f64,
) -> Result<ClipRange, String> {
    let start = parse_timestamp_secs(start_raw)
        .ok_or_else(|| "Start time must be MM:SS or HH:MM:SS (e.g. 00:00)".to_string())?;
    let end = parse_timestamp_secs(end_raw)
        .ok_or_else(|| "End time must be MM:SS or HH:MM:SS (e.g. 00:30)".to_string())?;
    if start >= end {
        return Err("End time must be greater than Start time.".to_string());
    }
    if end - start < 3 {
        return Err("Clip segment must be at least 3 seconds long.".to_string());
    }
    let max_dur = duration_secs.ceil().max(1.0) as u64;
    if end > max_dur {
        return Err(format!(
            "End time exceeds video duration ({}).",
            format_duration_hms(max_dur)
        ));
    }
    Ok(ClipRange {
        start_secs: start,
        end_secs: end,
    })
}

/// Proportionally scale a full-video byte size for a clipped download segment.
pub fn scale_size_for_clip(
    full_bytes: u64,
    full_estimated: bool,
    duration_secs: Option<f64>,
    clip: Option<ClipRange>,
) -> (u64, bool) {
    if full_bytes == 0 {
        return (0, full_estimated);
    }
    if let (Some(c), Some(dur)) = (clip, duration_secs)
        && dur > 0.0
    {
        let ratio = (c.duration_secs() as f64 / dur).clamp(0.0001, 1.0);
        let scaled = ((full_bytes as f64) * ratio).round().max(64.0 * 1024.0) as u64;
        return (scaled, true);
    }
    (full_bytes, full_estimated)
}

/// Format a `yt-dlp --download-sections` argument string (e.g. `*00:00-00:30`).
pub fn format_yt_dlp_download_section(clip: ClipRange) -> String {
    format!(
        "*{}-{}",
        format_timestamp_input(clip.start_secs),
        format_timestamp_input(clip.end_secs)
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectWebStream {
    pub url: String,
    pub referer: String,
    pub tier: QualityTier,
    pub content_length: u64,
    pub is_preview: bool,
    pub extension: String,
}

#[derive(Debug, Clone)]
pub struct VideoProbeInfo {
    pub url: String,
    pub title: String,
    pub tiers: [TierAvailability; 5],
    pub default_tier: QualityTier,
    pub default_fps: u32,
    pub duration_secs: Option<f64>,
    pub steam_workshop: Option<SteamWorkshopDetails>,
    pub direct_streams: HashMap<QualityTier, DirectWebStream>,
    pub yt_streams: HashMap<(QualityTier, u32), ResolvedYtStream>,
}

impl VideoProbeInfo {
    pub fn tier_info(&self, tier: QualityTier) -> TierAvailability {
        self.tiers
            .iter()
            .copied()
            .find(|t| t.tier == tier)
            .unwrap_or_else(|| TierAvailability::unavailable(tier))
    }

    /// Return the resolved direct HTTP video stream for `tier`, falling back to the highest
    /// discovered direct stream when present.
    pub fn direct_stream_for(&self, tier: QualityTier) -> Option<&DirectWebStream> {
        if let Some(exact) = self.direct_streams.get(&tier) {
            return Some(exact);
        }
        QualityTier::ALL
            .iter()
            .rev()
            .find_map(|t| self.direct_streams.get(t))
    }

    /// Return the resolved direct `yt-dlp` video-only stream matching `(tier, fps)`.
    pub fn resolved_yt_stream_for(&self, tier: QualityTier, fps: u32) -> Option<&ResolvedYtStream> {
        let want_fps = if fps > 30 { 60 } else { 30 };
        self.yt_streams
            .get(&(tier, want_fps))
            .or_else(|| self.yt_streams.get(&(tier, 30)))
            .or_else(|| self.yt_streams.get(&(tier, 60)))
    }

    /// Return `(bytes, is_estimated)` for `(tier, fps)`, optionally scaled to a pre-download clip.
    pub fn size_for_selection(
        &self,
        tier: QualityTier,
        fps: u32,
        clip: Option<ClipRange>,
    ) -> Option<(u64, bool)> {
        let (full_bytes, full_est) = self.tier_info(tier).size_for_fps(fps)?;
        let (scaled, est) = scale_size_for_clip(full_bytes, full_est, self.duration_secs, clip);
        if scaled > 0 { Some((scaled, est)) } else { None }
    }

    /// True when this inspected video is a long (`> 120s`) `yt-dlp` source that benefits from
    /// pre-download clip segment selection (`00:00 -> 00:30`).
    pub fn supports_clip_range(&self) -> bool {
        self.steam_workshop.is_none()
            && self.direct_streams.is_empty()
            && self.duration_secs.is_some_and(|d| d > 120.0)
    }
}

#[derive(Debug, Clone)]
pub struct DownloadedVideo {
    pub title: String,
    pub path: PathBuf,
    pub quality_label: String,
    pub source_label: String,
    pub kind: CustomWallpaperKind,
}

/// Return a clean user-facing source label based on the video URL host.
pub fn detect_source_platform(url: &str) -> &'static str {
    if is_steam_workshop_url(url) {
        return "Steam Workshop";
    }
    let lower = url.to_ascii_lowercase();
    if lower.contains("youtube.com") || lower.contains("youtu.be") {
        "YouTube"
    } else if lower.contains("twitter.com") || lower.contains("://x.com") || lower.contains(".x.com")
    {
        "X"
    } else if lower.contains("instagram.com") {
        "Instagram"
    } else if lower.contains("tiktok.com") {
        "TikTok"
    } else if lower.contains("reddit.com") || lower.contains("redd.it") {
        "Reddit"
    } else if lower.contains("vimeo.com") {
        "Vimeo"
    } else {
        "Video URL"
    }
}

#[derive(Debug, Clone)]
pub enum ProbeUpdate {
    Status(String),
    Progress { fraction: f32, message: String },
    Ready(Box<VideoProbeInfo>),
    Cancelled,
    Failed(String),
}

#[derive(Debug, Clone)]
pub enum DownloadUpdate {
    Status(String),
    Progress { fraction: f32, message: String },
    Completed(DownloadedVideo),
    Cancelled,
    Failed(String),
}

pub fn local_yt_dlp_path() -> PathBuf {
    bin_dir().join("yt-dlp.exe")
}

/// Validate that the user entered a plausible HTTP/HTTPS video URL
/// (supports YouTube, X/Twitter, Instagram, TikTok, Reddit, Vimeo, etc.).
pub fn validate_video_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Please paste a video link first.");
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        bail!(
            "URL must start with https:// or http:// (e.g. YouTube, X, Instagram, TikTok, or direct video URL)"
        );
    }
    if trimmed.chars().any(|c| c.is_whitespace()) {
        bail!("URL cannot contain spaces.");
    }
    if !crate::engine::egress::valid_link(trimmed) {
        bail!("Use a public HTTP or HTTPS link without embedded credentials.");
    }
    Ok(trimmed.to_string())
}

fn tier_min_height_for(max_height: u32) -> u32 {
    match max_height {
        0..=480 => 360,
        481..=720 => 600,
        721..=1080 => 900,
        1081..=1440 => 1200,
        _ => 1800,
    }
}

/// Build a smart multi-platform format selector for target short-side resolution (`480`..`2160`)
/// and FPS (`30` or `60`):
/// - Handles both landscape (`3840x2160`) and vertical Reels/TikToks (`1080x1920`).
/// - Uses tier lower bounds first so requesting e.g. `2K 30fps` on a `60fps`-only source stays at `2K`
///   instead of silently downgrading to `480p`.
/// - Falls back cleanly to combined `.mp4` streams for X/Twitter, Instagram, TikTok, and Reddit.
pub fn build_format_selector(max_height: u32, max_fps: u32) -> String {
    let min_h = tier_min_height_for(max_height);
    let min_w = match max_height {
        2000.. => 3600,
        1350..2000 => 2400,
        1000..1350 => 1800,
        680..1000 => 1200,
        _ => 800,
    };
    let fps_cap = max_fps.saturating_add(1);

    if max_height <= 1080 {
        // Unlock crisp high-bitrate VP9/AV1 alongside H.264/MP4 and support cinemascope widths
        // (e.g., 1920x800 -> 1080p) as well as vertical 9:16 Reels/Shorts (`1080x1920`).
        format!(
            "bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][fps<={fps_cap}][protocol=https]/\
             bestvideo[width>={min_h}][width<={max_height}][height>={min_h}][fps<={fps_cap}][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}]/\
             bestvideo[width>={min_w}][height<={max_height}][fps<={fps_cap}]/\
             best[height>={min_h}][height<={max_height}][fps<={fps_cap}][ext=mp4]/\
             best[width>={min_h}][width<={max_height}][height>={min_h}][fps<={fps_cap}][ext=mp4]/\
             bestvideo[height>={min_h}][height<={max_height}][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}]/\
             best[height>={min_h}][height<={max_height}][ext=mp4]/\
             bestvideo[height<={max_height}][fps<={fps_cap}]/\
             best[height<={max_height}][ext=mp4]/\
             best[width<={max_height}][ext=mp4]/\
             best[ext=mp4]/best"
        )
    } else {
        // 2K / 4K streams on YouTube are served in VP9 (`vp9`/`vp09`) and AV1 (`av01`) video-only.
        // Prefer direct `https` VP9 first (hardware NV12 decodable + 8x Range speed), then AV1/any codec,
        // supporting both standard 16:9 (`3840x2160`) and cinemascope (`3780x1574`, `3840x1608`, `2560x1066`).
        format!(
            "bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}][vcodec^=vp9][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][fps<={fps_cap}][vcodec^=vp9][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}][vcodec^=vp09][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][fps<={fps_cap}][vcodec^=vp09][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][fps<={fps_cap}][protocol=https]/\
             bestvideo[width>={min_h}][width<={max_height}][height>={min_h}][fps<={fps_cap}][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}][vcodec^=vp9]/\
             bestvideo[width>={min_w}][height<={max_height}][fps<={fps_cap}][vcodec^=vp9]/\
             bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}][vcodec^=vp09]/\
             bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}]/\
             bestvideo[width>={min_w}][height<={max_height}][fps<={fps_cap}]/\
             bestvideo[height>={min_h}][height<={max_height}][vcodec^=vp9][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][vcodec^=vp9][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}]/\
             bestvideo[width>={min_w}][height<={max_height}]/\
             best[height>={min_h}][height<={max_height}][ext=mp4]/\
             bestvideo[height<={max_height}][fps<={fps_cap}]/\
             best[height<={max_height}][ext=mp4]/\
             best[ext=mp4]/best"
        )
    }
}

/// Alternate fallback selectors used automatically if post-download decode verification fails:
/// tries hardware-friendly VP9 / H.264 MP4 at exact target resolution/FPS (including cinemascope widths).
fn build_fallback_format_selectors(max_height: u32, max_fps: u32) -> Vec<String> {
    let min_h = tier_min_height_for(max_height);
    let min_w = match max_height {
        2000.. => 3600,
        1350..2000 => 2400,
        1000..1350 => 1800,
        680..1000 => 1200,
        _ => 800,
    };
    let fps_cap = max_fps.saturating_add(1);
    let mut fallbacks = Vec::new();
    if max_height <= 1080 {
        fallbacks.push(format!(
            "bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}][vcodec^=avc1][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][fps<={fps_cap}][vcodec^=avc1][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][vcodec^=vp9][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][vcodec^=vp9]"
        ));
    } else {
        fallbacks.push(format!(
            "bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}][vcodec^=vp9][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][fps<={fps_cap}][vcodec^=vp9][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][ext=mp4][protocol=https]/\
             bestvideo[width>={min_w}][height<={max_height}][ext=mp4]"
        ));
        // Clean hardware-playable resolution step-down (`1440p` VP9 -> `1080p` H.264/VP9 MP4)
        // when strict 4K streams are missing or undecodable on the current PC.
        fallbacks.push(
            "bestvideo[height<=1440][vcodec^=vp9][protocol=https]/\
             bestvideo[height<=1080][vcodec^=avc1][protocol=https]/\
             bestvideo[height<=1080][vcodec^=vp9][protocol=https]/\
             bestvideo[height<=1080][ext=mp4]/\
             best[height<=1080][ext=mp4]/\
             best[ext=mp4]/best"
                .to_string(),
        );
    }
    fallbacks.push(format!(
        "best[height<={max_height}][ext=mp4]/best[width<={max_height}][ext=mp4]/best[ext=mp4]/best"
    ));
    fallbacks
}

/// Silently detect installed local JavaScript runtimes (`deno`, `node`, `bun`, `quickjs`) so
/// `yt-dlp` can solve YouTube web JS/n-challenges automatically whenever any runtime is available.
pub(crate) fn detect_js_runtime_args() -> &'static [String] {
    DETECTED_JS_RUNTIME_ARGS.get_or_init(|| {
        let mut args = Vec::new();
        let mut found_names: Vec<&'static str> = Vec::new();

        let search_dirs: Vec<PathBuf> = {
            let mut dirs = Vec::new();
            dirs.push(bin_dir());
            if let Some(p) = std::env::var_os("PATH") {
                dirs.extend(std::env::split_paths(&p));
            }
            if let Some(pf) = std::env::var_os("ProgramFiles") {
                dirs.push(PathBuf::from(pf).join("nodejs"));
            }
            if let Some(up) = std::env::var_os("USERPROFILE") {
                let home = PathBuf::from(up);
                dirs.push(home.join(".deno").join("bin"));
                dirs.push(home.join(".bun").join("bin"));
                dirs.push(home.join("scoop").join("shims"));
            }
            if let Some(la) = std::env::var_os("LOCALAPPDATA") {
                let local = PathBuf::from(la);
                dirs.push(local.join("Microsoft").join("WinGet").join("Links"));
            }
            dirs.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin"));
            dirs
        };

        let candidates: &[(&'static str, &[&'static str])] = &[
            ("deno", &["deno.exe"]),
            ("node", &["node.exe"]),
            ("bun", &["bun.exe"]),
            ("quickjs", &["qjs.exe", "quickjs.exe"]),
        ];

        for &(rt_name, bins) in candidates {
            if found_names.contains(&rt_name) {
                continue;
            }
            'dir_scan: for dir in &search_dirs {
                for bin in bins {
                    let p = dir.join(bin);
                    if is_valid_binary(&p, 1) {
                        args.push("--js-runtimes".to_string());
                        args.push(format!("{rt_name}:{}", p.to_string_lossy()));
                        found_names.push(rt_name);
                        break 'dir_scan;
                    }
                }
            }
        }
        args
    })
}

#[cfg(test)]
pub fn build_download_args_with_options(
    url: &str,
    out_dir: &Path,
    format_sel: &str,
    suffix: Option<&str>,
    speed_limit_kbps: u64,
    clip_range: Option<ClipRange>,
) -> Vec<String> {
    build_download_args_with_markers(
        url,
        out_dir,
        format_sel,
        suffix,
        speed_limit_kbps,
        clip_range,
        FINAL_PATH_PREFIX,
        FINAL_TITLE_PREFIX,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_download_args_with_markers(
    url: &str,
    out_dir: &Path,
    format_sel: &str,
    suffix: Option<&str>,
    speed_limit_kbps: u64,
    clip_range: Option<ClipRange>,
    path_prefix: &str,
    title_prefix: &str,
) -> Vec<String> {
    let file_tpl = match suffix {
        Some(tag) => format!("%(title).55s [{tag} %(id)s].%(ext)s"),
        None => "%(title).60s [%(id)s].%(ext)s".to_string(),
    };

    let mut args = vec![
        "-f".to_string(),
        format_sel.to_string(),
        "-S".to_string(),
        "vbr,tbr".to_string(),
        "--concurrent-fragments".to_string(),
        "8".to_string(),
        "--buffer-size".to_string(),
        "1M".to_string(),
        "--http-chunk-size".to_string(),
        "10M".to_string(),
        "--socket-timeout".to_string(),
        "15".to_string(),
        "--no-mtime".to_string(),
        "--no-playlist".to_string(),
        "--newline".to_string(),
        "--restrict-filenames".to_string(),
        "--no-warnings".to_string(),
        "--no-simulate".to_string(),
        "--progress".to_string(),
        "--print".to_string(),
        format!("after_move:{path_prefix}%(filepath)s"),
        "--print".to_string(),
        format!("after_move:{title_prefix}%(title)s"),
        "-P".to_string(),
        out_dir.to_string_lossy().to_string(),
        "-o".to_string(),
        file_tpl,
    ];
    args.extend(yt_dlp_common_args_for_url(true, is_youtube_host(url)));

    if is_generic_webpage_candidate(url) {
        args.push("--user-agent".to_string());
        args.push(BROWSER_USER_AGENT.to_string());
        if let Some(referer) = origin_referer_for_url(url) {
            args.push("--referer".to_string());
            args.push(referer);
        }
    }
    if speed_limit_kbps > 0 {
        args.push("--limit-rate".to_string());
        args.push(format!("{speed_limit_kbps}K"));
    }
    if let Some(clip) = clip_range {
        args.push("--download-sections".to_string());
        args.push(format_yt_dlp_download_section(clip));
    }

    args.push(url.to_string());
    args
}

fn parse_size_to_mb(token: &str) -> Option<f64> {
    let clean = token.trim().trim_start_matches('~').trim();
    let split = clean
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(clean.len());
    let num: f64 = clean[..split].parse().ok()?;
    let unit = clean[split..].trim().to_ascii_lowercase();
    let mb = match unit.as_str() {
        "gib" => num * 1024.0 * (1048576.0 / 1_000_000.0),
        "gb" => num * 1000.0,
        "mib" => num * (1048576.0 / 1_000_000.0),
        "mb" => num,
        "kib" => num * (1024.0 / 1_000_000.0),
        "kb" => num / 1000.0,
        "b" => num / 1_000_000.0,
        _ => return None,
    };
    if mb.is_finite() && mb >= 0.0 {
        Some(mb)
    } else {
        None
    }
}

fn parse_speed_label(rest: &str) -> Option<String> {
    let idx = rest.find(" at ")?;
    let after = rest[idx + 4..].trim_start();
    let tok = after.split_whitespace().next()?;
    let rate_part = tok.strip_suffix("/s")?;
    let mb_s = parse_size_to_mb(rate_part)?;
    if mb_s >= 0.1 {
        Some(format!("{mb_s:.1} MB/s"))
    } else if mb_s > 0.0 {
        Some(format!("{:.0} KB/s", mb_s * 1000.0))
    } else {
        None
    }
}

fn parse_eta_label(rest: &str) -> Option<String> {
    let idx = rest.find(" ETA ")?;
    let after = rest[idx + 5..].trim_start();
    let tok = after.split_whitespace().next()?;
    let parts: Vec<u64> = tok
        .split(':')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    match parts.as_slice() {
        [m, s] => {
            if *m == 0 && *s == 0 {
                None
            } else if *m == 0 {
                Some(format!("{s}s left"))
            } else {
                Some(format!("{m}m {s}s left"))
            }
        }
        [h, m, s] => {
            if *h == 0 && *m == 0 && *s == 0 {
                None
            } else if *h == 0 && *m == 0 {
                Some(format!("{s}s left"))
            } else if *h == 0 {
                Some(format!("{m}m {s}s left"))
            } else {
                Some(format!("{h}h {m}m left"))
            }
        }
        _ => None,
    }
}

/// Parse a download progress line into `(fraction 0..1, rich user-facing MB + % + MB/s + ETA message)`.
/// Example:
/// `[download]   8.0% of  102.90MiB at   14.20MiB/s ETA 00:06`
/// -> `Downloading: 8.6 MB / 107.9 MB (8%)  ·  14.9 MB/s  ·  6s left`
pub fn parse_download_progress(line: &str) -> Option<(f32, String)> {
    let trimmed = line.trim();
    if !trimmed.starts_with("[download]") {
        return None;
    }
    let rest = trimmed.strip_prefix("[download]")?.trim();
    let speed = parse_speed_label(rest);
    let eta = parse_eta_label(rest);

    let append_stats = |mut base: String| -> String {
        if let Some(ref sp) = speed {
            base.push_str("  ·  ");
            base.push_str(sp);
        }
        if let Some(ref e) = eta {
            base.push_str("  ·  ");
            base.push_str(e);
        }
        base
    };

    if let Some(pct_idx) = rest.find('%') {
        let num_str = rest[..pct_idx].trim();
        let pct: f32 = num_str.parse().ok()?;
        let fraction = (pct / 100.0).clamp(0.0, 1.0);
        let rounded = pct.round().clamp(0.0, 100.0) as u32;

        // Look for `of [~] <size>` after `%`
        let after_pct = rest[pct_idx + 1..].trim();
        if let Some(of_rest) = after_pct.strip_prefix("of") {
            let of_rest = of_rest.trim().trim_start_matches('~').trim();
            if let Some(size_tok) = of_rest.split_whitespace().next()
                && let Some(total_mb) = parse_size_to_mb(size_tok)
            {
                let done_mb = total_mb * fraction as f64;
                return Some((
                    fraction,
                    append_stats(format!(
                        "Downloading: {} / {} ({rounded}%)",
                        format_mb_human(done_mb),
                        format_mb_human(total_mb)
                    )),
                ));
            }
        }

        return Some((
            fraction,
            append_stats(format!("Downloading video ({rounded}%)")),
        ));
    }

    // Fallback: progress line without percentage (e.g. `[download]   10.42MiB at 4.20MiB/s`)
    if let Some(first_tok) = rest.split_whitespace().next()
        && let Some(done_mb) = parse_size_to_mb(first_tok)
    {
        return Some((
            0.0,
            append_stats(format!("Downloading: {}", format_mb_human(done_mb))),
        ));
    }

    None
}

/// Reject URL-like or generic placeholder strings (`https://...`, `www.`, `watch`, `NA`)
/// so the editable `Name:` field NEVER gets pre-filled with a raw URL.
pub fn is_url_or_placeholder_title(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("na")
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("watch")
        || trimmed.eq_ignore_ascii_case("video")
    {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("www.")
        || lower.contains("://")
        || lower.contains("youtube.com/watch")
        || lower.contains("youtu.be/")
        || lower.contains("steamcommunity.com/sharedfiles")
        || lower.contains("steamcommunity.com/workshop")
}

pub fn sanitize_video_title(candidate: &str) -> String {
    let trimmed = candidate.trim();
    if is_url_or_placeholder_title(trimmed) {
        "Imported Video".to_string()
    } else {
        trimmed.to_string()
    }
}

fn extract_clean_title(root: &serde_json::Value) -> String {
    for key in [
        "title",
        "fulltitle",
        "track",
        "alt_title",
        "webpage_url_basename",
    ] {
        if let Some(val) = root.get(key).and_then(|v| v.as_str()) {
            let trimmed = val.trim();
            if !is_url_or_placeholder_title(trimmed) {
                return trimmed.to_string();
            }
        }
    }
    "Imported Video".to_string()
}

fn extract_http_headers(obj: &serde_json::Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(map) = obj.get("http_headers").and_then(|v| v.as_object()) {
        for (k, v) in map {
            if let Some(val) = v.as_str() {
                out.push((k.clone(), val.to_string()));
            }
        }
    }
    out
}

fn estimate_format_bytes(fmt: &serde_json::Value, duration_secs: Option<f64>) -> (u64, bool) {
    if let Some(exact) = fmt.get("filesize").and_then(|v| v.as_u64()).filter(|&n| n > 0) {
        return (exact, false);
    }
    if let Some(approx) = fmt
        .get("filesize_approx")
        .and_then(|v| v.as_u64())
        .filter(|&n| n > 0)
    {
        return (approx, true);
    }
    if let Some(dur) = duration_secs.filter(|&d| d > 0.0) {
        // Prefer video-only `vbr` (kbps) over combined `tbr` (kbps) when present
        let kbps = fmt
            .get("vbr")
            .and_then(|v| v.as_f64())
            .filter(|&r| r.is_finite() && r > 0.0)
            .or_else(|| {
                fmt.get("tbr")
                    .and_then(|v| v.as_f64())
                    .filter(|&r| r.is_finite() && r > 0.0)
            });
        if let Some(r_kbps) = kbps {
            let est = ((r_kbps * 1000.0 / 8.0) * dur).round() as u64;
            if est > 0 {
                return (est, true);
            }
        }
    }
    (0, false)
}

/// Classify any video stream resolution into its true quality tier:
/// - Landscape & Cinemascope / Ultrawide (e.g., `3840x2160`, `3780x1574`, `3840x1608`, `2560x1066`,
///   `2560x1080`, `1920x800`): classifies by long-edge width OR standard height threshold so
///   2.39:1 / 21:9 4K and 2K cinema uploads never get misclassified down a tier.
/// - Vertical 9:16 Reels / Shorts / TikTok (`1080x1920`, `2160x3840`): classifies by short side (`width`).
/// - Missing-width JSON entries (`width == 0`): classifies directly by `height`.
pub fn classify_video_tier(width: u32, height: u32) -> Option<QualityTier> {
    match (width, height) {
        (0, 0) => None,
        (0, h) => {
            if h >= 2000 {
                Some(QualityTier::P2160)
            } else if h >= 1350 {
                Some(QualityTier::P1440)
            } else if h >= 1000 {
                Some(QualityTier::P1080)
            } else if h >= 680 {
                Some(QualityTier::P720)
            } else if h >= 440 {
                Some(QualityTier::P480)
            } else {
                None
            }
        }
        (w, 0) => {
            if w >= 3600 {
                Some(QualityTier::P2160)
            } else if w >= 2400 {
                Some(QualityTier::P1440)
            } else if w >= 1800 {
                Some(QualityTier::P1080)
            } else if w >= 1200 {
                Some(QualityTier::P720)
            } else if w >= 800 {
                Some(QualityTier::P480)
            } else {
                None
            }
        }
        (w, h) if w >= h => {
            if w >= 3600 || h >= 2000 {
                Some(QualityTier::P2160)
            } else if w >= 2400 || h >= 1350 {
                Some(QualityTier::P1440)
            } else if w >= 1800 || h >= 1000 {
                Some(QualityTier::P1080)
            } else if w >= 1200 || h >= 680 {
                Some(QualityTier::P720)
            } else if w >= 800 || h >= 440 {
                Some(QualityTier::P480)
            } else {
                None
            }
        }
        (w, _h) => {
            if w >= 2000 {
                Some(QualityTier::P2160)
            } else if w >= 1350 {
                Some(QualityTier::P1440)
            } else if w >= 1000 {
                Some(QualityTier::P1080)
            } else if w >= 680 {
                Some(QualityTier::P720)
            } else if w >= 440 {
                Some(QualityTier::P480)
            } else {
                None
            }
        }
    }
}

fn extract_format_bitrate_kbps(
    fmt: &serde_json::Value,
    bytes: u64,
    duration_secs: Option<f64>,
) -> f64 {
    if let Some(vbr) = fmt
        .get("vbr")
        .and_then(|v| v.as_f64())
        .filter(|&r| r.is_finite() && r > 0.0)
    {
        return vbr;
    }
    if let Some(tbr) = fmt
        .get("tbr")
        .and_then(|v| v.as_f64())
        .filter(|&r| r.is_finite() && r > 0.0)
    {
        return tbr;
    }
    if bytes > 0
        && let Some(dur) = duration_secs.filter(|&d| d > 0.5)
    {
        return (bytes as f64 * 8.0) / (dur * 1000.0);
    }
    0.0
}

#[allow(clippy::too_many_arguments)]
fn score_yt_format_for_tier(
    tier: QualityTier,
    vcodec: &str,
    acodec: &str,
    ext: &str,
    protocol: &str,
    bitrate_kbps: f64,
    has_size: bool,
    has_url: bool,
) -> i64 {
    let vc = vcodec.to_ascii_lowercase();
    let ac = acodec.to_ascii_lowercase();
    let ex = ext.to_ascii_lowercase();
    let pr = protocol.to_ascii_lowercase();
    let is_direct_https = pr == "https" || pr == "http" || pr.is_empty();
    let is_m3u8 = pr.contains("m3u8");
    let is_video_only = ac == "none" || ac.is_empty();

    let mut score = 0i64;
    // Direct HTTPS DASH streams carry exact filesize + true average VBR and support our 8-connection
    // Rust HTTP Range accelerator (20-30+ MB/s), whereas HLS m3u8 reports ~5x inflated peak BANDWIDTH.
    if is_direct_https {
        score += 1_000_000;
    } else if is_m3u8 {
        score += 100_000;
    } else {
        score += 200_000;
    }
    if is_video_only {
        score += 20_000;
    }

    // Rank strictly by highest real video bitrate within the same protocol tier so crisp high-bitrate
    // VP9 / AV1 / H.264 streams always beat low-bitrate ~760 kbps encodes across every resolution.
    let effective_kbps = if is_m3u8 {
        // Normalize inflated HLS peak BANDWIDTH to approximate average bitrate for fair comparison
        bitrate_kbps * 0.25
    } else {
        bitrate_kbps
    };
    score += (effective_kbps.clamp(0.0, 80_000.0) * 10.0).round() as i64;

    // Gentle codec tie-breaker favoring hardware NV12-decodable VP9 & H.264 when bitrates match,
    // while keeping AV1 (av01) fully unlocked whenever it offers the highest bitrate or sole 4K/2K stream.
    let is_vp9 = vc.starts_with("vp9") || vc.starts_with("vp09");
    let is_avc = vc.starts_with("avc1") || vc.starts_with("h264");
    let is_av1 = vc.starts_with("av01");
    if tier.height() > 1080 {
        if is_vp9 {
            score += 450;
        } else if is_avc {
            score += 350;
        } else if is_av1 {
            score += 150;
        }
    } else if is_avc && ex == "mp4" {
        score += 350;
    } else if is_vp9 {
        score += 300;
    } else if is_av1 {
        score += 150;
    }

    if has_size {
        score += 120;
    }
    if has_url {
        score += 60;
    }
    score
}

/// Parse video metadata JSON (`-J`) into available resolution tiers (`480p`..`4K`), FPS capabilities,
/// per-tier exact/estimated file sizes, duration, and direct range-eligible highest-bitrate stream URLs.
/// Unlocks VP9 & AV1 across all tiers and classifies cinemascope (`3780x1574`, `3840x1608`, `2560x1066`,
/// `2560x1080`, `1920x800`) and vertical 9:16 Reels/Shorts accurately.
pub fn parse_video_metadata_json(url: &str, json_str: &str) -> Result<VideoProbeInfo> {
    let root: serde_json::Value =
        serde_json::from_str(json_str).context("Failed to read video quality information")?;

    let title = extract_clean_title(&root);
    let duration_secs = root
        .get("duration")
        .and_then(|v| v.as_f64())
        .filter(|&d| d.is_finite() && d > 0.0);
    let root_headers = extract_http_headers(&root);

    let mut video_streams: Vec<(QualityTier, f64)> = Vec::new();
    let mut best_streams: HashMap<(QualityTier, u32), (i64, ResolvedYtStream)> = HashMap::new();

    let mut inspect_fmt = |fmt: &serde_json::Value| -> bool {
        let vcodec = fmt.get("vcodec").and_then(|v| v.as_str()).unwrap_or("");
        if vcodec.eq_ignore_ascii_case("none") {
            return false;
        }
        let width = fmt.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let height = fmt.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let Some(tier) = classify_video_tier(width, height) else {
            return false;
        };
        let fps = fmt.get("fps").and_then(|v| v.as_f64()).unwrap_or(30.0);
        video_streams.push((tier, fps));

        let fps_bucket = if fps > 30.5 { 60 } else { 30 };
        let (bytes, is_est) = estimate_format_bytes(fmt, duration_secs);
        let bitrate_kbps = extract_format_bitrate_kbps(fmt, bytes, duration_secs);
        let format_id = fmt
            .get("format_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let acodec = fmt.get("acodec").and_then(|v| v.as_str()).unwrap_or("");
        let ext = fmt
            .get("ext")
            .and_then(|v| v.as_str())
            .unwrap_or("mp4")
            .to_string();
        let protocol = fmt.get("protocol").and_then(|v| v.as_str()).unwrap_or("");
        let fmt_url = fmt
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let mut headers = extract_http_headers(fmt);
        if headers.is_empty() {
            headers = root_headers.clone();
        }
        let pr_low = protocol.to_ascii_lowercase();
        let is_range_eligible = fmt_url.starts_with("https://")
            && (pr_low == "https" || pr_low == "http" || pr_low.is_empty())
            && !fmt_url.contains(".m3u8")
            && !fmt_url.contains(".mpd");

        let score = score_yt_format_for_tier(
            tier,
            vcodec,
            acodec,
            &ext,
            protocol,
            bitrate_kbps,
            bytes > 0,
            !fmt_url.is_empty(),
        );
        let candidate = ResolvedYtStream {
            format_id,
            url: fmt_url,
            extension: ext,
            headers,
            filesize: bytes,
            is_estimated: is_est,
            is_direct_range_eligible: is_range_eligible,
            vcodec: vcodec.to_string(),
            bitrate_kbps: bitrate_kbps.round().clamp(0.0, u32::MAX as f64) as u32,
            fps: fps.round().clamp(1.0, 240.0) as u32,
        };

        let replace = match best_streams.get(&(tier, fps_bucket)) {
            None => true,
            Some((prev_score, prev)) => {
                score > *prev_score
                    || (score == *prev_score && candidate.filesize > prev.filesize)
            }
        };
        if replace {
            best_streams.insert((tier, fps_bucket), (score, candidate));
        }
        true
    };

    let mut found_in_formats = false;
    if let Some(formats) = root.get("formats").and_then(|v| v.as_array()) {
        for fmt in formats {
            if inspect_fmt(fmt) {
                found_in_formats = true;
            }
        }
    }

    // Fallback for single-stream platforms (Instagram/TikTok/X direct responses without `formats` array)
    if !found_in_formats {
        inspect_fmt(&root);
    }
    drop(inspect_fmt);

    let max_tier = video_streams.iter().map(|(t, _)| *t).max();
    let mut tiers = [TierAvailability::unavailable(QualityTier::P480); 5];
    let mut yt_streams = HashMap::new();
    for (k, (_, stream)) in best_streams {
        yt_streams.insert(k, stream);
    }

    for (idx, tier) in QualityTier::ALL.iter().copied().enumerate() {
        let available = max_tier.is_some_and(|m| tier <= m)
            || yt_streams.contains_key(&(tier, 30))
            || yt_streams.contains_key(&(tier, 60));
        let has_60fps = available
            && video_streams
                .iter()
                .any(|&(t, fps)| t == tier && fps > 30.5);
        let (s30, e30) = yt_streams
            .get(&(tier, 30))
            .map(|s| (s.filesize, s.is_estimated))
            .unwrap_or((0, false));
        let (s60, e60) = yt_streams
            .get(&(tier, 60))
            .map(|s| (s.filesize, s.is_estimated))
            .unwrap_or((0, false));
        tiers[idx] = TierAvailability {
            tier,
            available,
            has_60fps,
            size_30fps_bytes: s30,
            size_30fps_estimated: e30,
            size_60fps_bytes: s60,
            size_60fps_estimated: e60,
        };
    }

    if !tiers.iter().any(|t| t.available) {
        tiers[0].available = true;
        tiers[0].has_60fps = video_streams.iter().any(|&(_, fps)| fps > 30.5);
    }

    let default_tier = [QualityTier::P1080, QualityTier::P720, QualityTier::P480]
        .into_iter()
        .find(|&t| tiers.iter().any(|info| info.tier == t && info.available))
        .or_else(|| tiers.iter().rev().find(|info| info.available).map(|i| i.tier))
        .unwrap_or(QualityTier::P480);

    let default_fps = if tiers
        .iter()
        .find(|i| i.tier == default_tier)
        .is_some_and(|i| i.has_60fps)
    {
        60
    } else {
        30
    };

    Ok(VideoProbeInfo {
        url: url.to_string(),
        title,
        tiers,
        default_tier,
        default_fps,
        duration_secs,
        steam_workshop: None,
        direct_streams: HashMap::new(),
        yt_streams,
    })
}

/// Hold a read-only Windows share through process creation so the checked managed
/// executable cannot be overwritten or renamed between verification and launch.
/// Independently installed tools (WinGet, Scoop, PATH) retain their own update policy.
pub(crate) struct VideoBackend {
    path: PathBuf,
    _verified: Option<std::fs::File>,
}

impl std::ops::Deref for VideoBackend {
    type Target = Path;
    fn deref(&self) -> &Path { &self.path }
}

impl AsRef<std::ffi::OsStr> for VideoBackend {
    fn as_ref(&self) -> &std::ffi::OsStr { self.path.as_os_str() }
}

fn verified_backend(path: &Path) -> Result<VideoBackend> {
    use sha2::{Digest, Sha256};
    use std::os::windows::fs::OpenOptionsExt;
    if !crate::engine::local_files::ordinary(path) {
        bail!("Unsafe video engine path");
    }
    let mut file = std::fs::OpenOptions::new().read(true).share_mode(1).open(path)?;
    if !(MIN_LOCAL_BIN_BYTES..=MAX_BACKEND_BYTES).contains(&file.metadata()?.len()) {
        bail!("Invalid video engine size");
    }
    let mut hash = Sha256::new();
    let mut buf = [0; 32768];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 { break; }
        hash.update(&buf[..n]);
    }
    use std::fmt::Write as _;
    let mut actual = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(&mut actual, "{byte:02x}")?;
    }
    if actual != YT_DLP_SHA256 {
        bail!("Video engine SHA-256 mismatch. Refusing to run the unverified file.");
    }
    crate::engine::updater::validate_windows_pe_binary(path, MIN_LOCAL_BIN_BYTES)?;
    Ok(VideoBackend { path: path.to_owned(), _verified: Some(file) })
}

pub(crate) fn find_existing_yt_dlp() -> Option<VideoBackend> {
    let local = local_yt_dlp_path();
    if local.try_exists().unwrap_or(true) {
        // Never fall through to a PATH alias of an invalid managed copy.
        return verified_backend(&local).ok();
    }
    find_system_yt_dlp().map(|path| VideoBackend { path, _verified: None })
}

fn find_system_yt_dlp() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("yt-dlp.exe");
            if is_valid_binary(&candidate, 1) {
                return Some(candidate);
            }
        }
    }

    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let local_appdata = PathBuf::from(local_appdata);

        let winget_link = local_appdata
            .join("Microsoft")
            .join("WinGet")
            .join("Links")
            .join("yt-dlp.exe");
        if is_valid_binary(&winget_link, 1) {
            return Some(winget_link);
        }

        let winget_pkgs = local_appdata
            .join("Microsoft")
            .join("WinGet")
            .join("Packages");
        if let Some(found) = scan_for_file(&winget_pkgs, "yt-dlp.exe", 2) {
            return Some(found);
        }

        let local_python = local_appdata.join("Programs").join("Python");
        if let Some(found) = scan_for_python_scripts(&local_python, "yt-dlp.exe") {
            return Some(found);
        }
    }

    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let profile = PathBuf::from(profile);
        let scoop_app = profile
            .join("scoop")
            .join("apps")
            .join("yt-dlp")
            .join("current")
            .join("yt-dlp.exe");
        if is_valid_binary(&scoop_app, 1) {
            return Some(scoop_app);
        }
        let scoop_shim = profile.join("scoop").join("shims").join("yt-dlp.exe");
        if is_valid_binary(&scoop_shim, 1) {
            return Some(scoop_shim);
        }
    }

    let choco = PathBuf::from(r"C:\ProgramData\chocolatey\bin\yt-dlp.exe");
    if is_valid_binary(&choco, 1) {
        return Some(choco);
    }

    if let Some(appdata) = std::env::var_os("APPDATA") {
        let roaming_python = PathBuf::from(appdata).join("Python");
        if let Some(found) = scan_for_python_scripts(&roaming_python, "yt-dlp.exe") {
            return Some(found);
        }
    }

    None
}

pub(crate) fn find_ffmpeg_on_path() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("ffmpeg.exe");
            if is_valid_binary(&candidate, 1) {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_valid_binary(path: &Path, min_bytes: u64) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() >= min_bytes)
        .unwrap_or(false)
}

fn scan_for_file(root: &Path, filename: &str, max_depth: usize) -> Option<PathBuf> {
    if !root.is_dir() {
        return None;
    }
    let direct = root.join(filename);
    if is_valid_binary(&direct, 1) {
        return Some(direct);
    }
    if max_depth == 0 {
        return None;
    }
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir()
            && let Some(found) = scan_for_file(&p, filename, max_depth - 1)
        {
            return Some(found);
        }
    }
    None
}

fn scan_for_python_scripts(python_root: &Path, filename: &str) -> Option<PathBuf> {
    if !python_root.is_dir() {
        return None;
    }
    let direct = python_root.join("Scripts").join(filename);
    if is_valid_binary(&direct, 1) {
        return Some(direct);
    }
    let entries = std::fs::read_dir(python_root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let script_path = p.join("Scripts").join(filename);
            if is_valid_binary(&script_path, 1) {
                return Some(script_path);
            }
        }
    }
    None
}

enum BackendOutcome {
    Ready(VideoBackend),
    Cancelled,
}

struct BackendPartGuard(PathBuf);

impl Drop for BackendPartGuard {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_file(&self.0)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("Could not remove temporary engine file: {err}");
        }
    }
}

fn install_backend(part: BackendPartGuard, dest: &Path) -> Result<VideoBackend> {
    // Never publish unverified bytes, even if an older cache entry already exists.
    drop(verified_backend(&part.0)?);
    if let Err(err) = std::fs::rename(&part.0, dest) {
        // A concurrent installer may already hold the correct file open.
        return verified_backend(dest).with_context(|| format!("Could not install video engine: {err}"));
    }
    verified_backend(dest).inspect_err(|_| {
        let _ = std::fs::remove_file(dest);
    })
}

fn ensure_video_backend<F>(cancel: &AtomicBool, on_progress: &mut F) -> Result<BackendOutcome>
where
    F: FnMut(Option<f32>, String),
{
    if cancel.load(Ordering::Relaxed) {
        return Ok(BackendOutcome::Cancelled);
    }

    if let Some(existing) = find_existing_yt_dlp() {
        log::info!("Located existing video engine at {}", existing.display());
        return Ok(BackendOutcome::Ready(existing));
    }

    download_managed_yt_dlp(cancel, on_progress)
}

fn download_managed_yt_dlp<F>(cancel: &AtomicBool, on_progress: &mut F) -> Result<BackendOutcome>
where
    F: FnMut(Option<f32>, String),
{
    let dest_dir = bin_dir();
    std::fs::create_dir_all(&dest_dir)
        .with_context(|| format!("Failed to create {}", dest_dir.display()))?;

    let dest = local_yt_dlp_path();
    let seq = BACKEND_PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let part = dest_dir.join(format!("yt-dlp.{}.{seq}.part", std::process::id()));
    if !crate::engine::local_files::ordinary(&part) || !crate::engine::local_files::ordinary(&dest) {
        bail!("Unsafe video engine destination");
    }

    log::info!(
        "No local video engine found; downloading official binary to {}",
        dest.display()
    );
    on_progress(Some(0.0), "Preparing video engine...".to_string());

    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();

    let agent = crate::engine::egress::agent(ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(1)))
        .max_redirects(10)
        .proxy(None)
        .timeout_resolve(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(300)))
        .build(), false);

    let mut response = agent
        .get(YT_DLP_DOWNLOAD_URL)
        .header("User-Agent", APP_USER_AGENT)
        .call()
        .map_err(|err| {
            log::warn!("Video engine download request failed: {err}");
            anyhow::anyhow!(
                "Unable to prepare video engine. Please check your internet connection."
            )
        })?;

    let total_bytes: Option<u64> = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    let mut reader = response.body_mut().as_reader();
    let handle = std::fs::File::create_new(&part)
        .with_context(|| format!("Failed to create temporary file {}", part.display()))?;
    let guard = BackendPartGuard(part);
    let mut file = handle;

    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = 0u64;
    let mut last_pct = 0u32;
    let mut timeouts = 0u32;

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            return Ok(BackendOutcome::Cancelled);
        }

        let n = match reader.read(&mut buf) {
            Ok(n) => {
                timeouts = 0;
                n
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::Interrupted
                ) || crate::engine::net_accel::per_read_timeout(&err) =>
            {
                if cancel.load(Ordering::Relaxed) {
                    drop(file);
                    return Ok(BackendOutcome::Cancelled);
                }
                timeouts += 1;
                if timeouts >= 45 {
                    drop(file);
                    bail!("Timed out while preparing video engine. Please try again.");
                }
                continue;
            }
            Err(err) => {
                drop(file);
                log::warn!("Video engine read failed: {err}");
                bail!("Connection interrupted while preparing video engine.");
            }
        };
        if n == 0 {
            break;
        }
        if downloaded + n as u64 > MAX_BACKEND_BYTES {
            bail!("Video engine download exceeded the size limit");
        }
        file.write_all(&buf[..n])?;
        downloaded += n as u64;

        if let Some(total) = total_bytes
            && total > 0
        {
            let frac = (downloaded as f64 / total as f64).clamp(0.0, 1.0) as f32;
            let pct = (frac * 100.0).round() as u32;
            if pct >= last_pct + 3 || pct == 100 {
                last_pct = pct;
                on_progress(Some(frac), format!("Preparing video engine ({pct}%)..."));
            }
        }
    }

    file.flush()?;
    drop(file);

    let backend = install_backend(guard, &dest)?;

    log::info!(
        "Video engine installed successfully ({:.1} MB)",
        downloaded as f64 / (1024.0 * 1024.0)
    );

    Ok(BackendOutcome::Ready(backend))
}

/// Process-wide Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
/// Keeping this handle alive for the lifetime of the process ensures every spawned `yt-dlp`
/// (including PyInstaller's child Python process) and `ffmpeg` worker dies automatically if
/// Studio or the daemon crashes or exits abruptly.
struct KillOnCloseJob(windows::Win32::Foundation::HANDLE);

// SAFETY: A Windows Job Object handle can be shared across threads for `AssignProcessToJobObject`.
unsafe impl Send for KillOnCloseJob {}
unsafe impl Sync for KillOnCloseJob {}

static CHILD_PROCESS_JOB: OnceLock<Option<KillOnCloseJob>> = OnceLock::new();

fn init_kill_on_close_job() -> Option<KillOnCloseJob> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    let job = unsafe { CreateJobObjectW(None, windows::core::PCWSTR::null()) }.ok()?;
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let res = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const info).cast(),
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if let Err(err) = res {
        log::debug!("SetInformationJobObject(KILL_ON_JOB_CLOSE) unavailable: {err}");
        let _ = unsafe { CloseHandle(job) };
        return None;
    }
    Some(KillOnCloseJob(job))
}

/// Attach a spawned child process to our `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Windows Job Object.
/// Fails silently with a debug log if the OS/environment disallows job assignment so downloads
/// continue working seamlessly.
pub(crate) fn assign_child_to_kill_on_close_job(child: &std::process::Child) -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::AssignProcessToJobObject;
    let Some(job) = CHILD_PROCESS_JOB.get_or_init(init_kill_on_close_job) else {
        return false;
    };
    let proc_handle = HANDLE(child.as_raw_handle());
    match unsafe { AssignProcessToJobObject(job.0, proc_handle) } {
        Ok(()) => true,
        Err(err) => {
            log::debug!("AssignProcessToJobObject skipped for pid {}: {err}", child.id());
            false
        }
    }
}

/// RAII process-tree guard ensuring spawned child trees are always terminated on early return or panic.
struct ChildKillGuard {
    child: Option<std::process::Child>,
}

impl ChildKillGuard {
    fn new(child: std::process::Child) -> Self {
        let _ = assign_child_to_kill_on_close_job(&child);
        Self { child: Some(child) }
    }

    fn as_mut(&mut self) -> Option<&mut std::process::Child> {
        self.child.as_mut()
    }

    fn disarm(&mut self) {
        self.child = None;
    }

    fn kill_now(&mut self) {
        if let Some(mut c) = self.child.take() {
            kill_process_tree(&mut c);
        }
    }
}

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

pub(crate) fn is_rate_limit(raw: &str) -> bool {
    let low = raw.to_ascii_lowercase();
    ["http error 429", "http 429", "http status code 429", "http status 429",
     "http/1.1 429", "http/2 429", "rate limit exceeded", "too many requests",
     "rate-limited", "rate-limiting"].iter().any(|s| low.contains(s))
}

/// Returns true when raw yt-dlp stderr indicates a YouTube bot-check / IP sign-in gate.
pub(crate) fn is_bot_check_error(raw: &str) -> bool {
    let low = raw.to_ascii_lowercase();
    low.contains("sign in to confirm")
        || low.contains("not a bot")
        || low.contains("cookies-from-browser")
        || low.contains("exporting-youtube-cookies")
}

/// Returns true when raw `yt-dlp` stderr looks like an IPv4-only network/DNS reachability failure
/// (so we can automatically retry without `--force-ipv4` on IPv6-only networks).
fn is_ipv4_connectivity_error(raw: &str) -> bool {
    let low = raw.to_ascii_lowercase();
    (low.contains("errno 11001")
        || low.contains("getaddrinfo")
        || low.contains("network is unreachable")
        || low.contains("no route to host")
        || low.contains("10051")
        || low.contains("10065"))
        && !is_bot_check_error(raw)
        && !is_rate_limit(raw)
}

/// Returns true when raw `yt-dlp` stderr indicates an outdated extractor / player-response break.
fn is_extractor_outdated_error(raw: &str) -> bool {
    let low = raw.to_ascii_lowercase();
    low.contains("nsig extraction failed")
        || low.contains("signature extraction failed")
        || low.contains("unable to extract")
        || low.contains("failed to extract any player response")
}

/// Returns true when a user-facing error message is fatal regardless of video format selector
/// (retrying different format strings will only waste time and hammer the host).
pub(crate) fn is_fatal_non_format_error(msg: &str) -> bool {
    let low = msg.to_ascii_lowercase();
    is_rate_limit(msg)
        || low.contains("bot-check")
        || low.contains("browser cookies")
        || low.contains("sign-in")
        || low.contains("signing in")
        || low.contains("private")
        || low.contains("unavailable")
        || low.contains("has been removed")
        || low.contains("not a supported video")
        || low.contains("http 404")
        || low.contains("max download size limit")
}

// Subprocess stderr can include signed URLs and cookies. The engine only
// reports the source reliably, so never infer a final CDN host from stderr.
fn log_engine_failure(url: &str, stderr: &str) {
    let uri = url.parse::<ureq::http::Uri>().ok();
    let host = uri.as_ref().and_then(|u| u.host()).unwrap_or("unknown");
    let code = stderr.to_ascii_lowercase().split("http ").skip(1).find_map(|tail| {
        tail.strip_prefix("error ").unwrap_or(tail).get(..3)?.parse::<u16>().ok()
            .filter(|n| (400..600).contains(n))
    });
    log::warn!("Video engine failure: source_host={host} status={code:?}");
}

/// Sanitize raw video-engine stderr lines so end users see crisp, actionable reasons instead of
/// raw CLI flags, paths, stack traces, or generic masked errors.
fn friendly_video_engine_error(raw: &str, fallback: &str) -> String {
    let low = raw.to_ascii_lowercase();
    if (low.contains("could not copy") && low.contains("cookie"))
        || low.contains("dpapi")
        || low.contains("failed to decrypt")
        || (low.contains("permission denied") && low.contains("cookie"))
        || (low.contains("could not find") && low.contains("cookies"))
    {
        return "Browser cookies could not be read (browser database is locked or missing) — close that browser, try Firefox, or set Browser Cookies to Off in Settings."
            .to_string();
    }
    if is_rate_limit(raw) {
        return "The video host is temporarily rate-limiting requests (HTTP 429). Please wait a moment and retry."
            .to_string();
    }
    if is_bot_check_error(&low) {
        if active_youtube_cookies_browser().is_some() {
            return "YouTube still requires sign-in with the selected browser cookies — sign into YouTube in that browser or try Firefox in Settings → Downloads & Storage."
                .to_string();
        }
        return "YouTube bot-check / sign-in required on this network — enable Browser Cookies in Settings → Downloads & Storage."
            .to_string();
    }
    if low.contains("private video")
        || low.contains("login required")
        || low.contains("confirm your age")
        || low.contains("members-only")
        || low.contains("sign in")
    {
        return "This video is private, age-restricted, or requires signing in.".to_string();
    }
    if low.contains("video unavailable")
        || low.contains("has been removed")
        || low.contains("this video is not available")
        || low.contains("account associated with this video has been terminated")
    {
        return "This video is unavailable or has been removed.".to_string();
    }
    if low.contains("unsupported url") {
        return "This link is not a supported video or wallpaper page.".to_string();
    }
    if is_extractor_outdated_error(&low) {
        return "YouTube updated its stream extractor — video engine update required; please retry."
            .to_string();
    }
    if low.contains("http error 403") || low.contains("403 forbidden") {
        return "The video host denied or blocked direct access (HTTP 403). Try another quality, wait a moment, or enable Browser Cookies in Settings."
            .to_string();
    }
    if low.contains("http error 404")
        || low.contains("404 not found")
        || low.contains("http error 410")
        || low.contains("410 gone")
    {
        return "This video link is dead and no longer available on the server (HTTP 404)."
            .to_string();
    }
    if low.contains("http error 429") || low.contains("429 too many") {
        return "The video host is temporarily rate-limiting requests (HTTP 429). Wait a moment and retry."
            .to_string();
    }
    if low.contains("timed out") || low.contains("timeout") {
        return "The video host timed out. Check your internet connection and try again.".to_string();
    }
    if low.contains("getaddrinfo")
        || low.contains("failed to resolve")
        || low.contains("connection refused")
        || low.contains("network is unreachable")
        || low.contains("network")
    {
        return "Could not reach the video host. Check your internet connection and try again."
            .to_string();
    }
    if low.contains("requested format is not available") {
        return "The selected quality is not available for this video. Try another resolution."
            .to_string();
    }
    fallback.to_string()
}

/// Terminate a spawned Windows child process AND its entire child process tree (`/T /F`).
/// Critical for `yt-dlp.exe` (PyInstaller OneFile bootloader spawns a child Python `yt-dlp.exe`
/// that survives a plain `child.kill()`, holding stdout pipes open and finishing the download!).
pub(crate) fn kill_process_tree(child: &mut std::process::Child) {
    let pid = child.id();
    let _ = Command::new(system32_exe("taskkill.exe"))
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    let _ = child.kill();
    let _ = child.wait();
}

/// Step 1: Probe available resolutions (`480p`..`4K`) and FPS (`30`/`60`) for a video URL,
/// or fetch Steam Workshop item details directly via Steam's public Web API.
pub fn probe_video_qualities<F>(
    raw_url: &str,
    cancel: Arc<AtomicBool>,
    mut on_update: F,
) -> Result<()>
where
    F: FnMut(ProbeUpdate),
{
    let url = validate_video_url(raw_url)?;

    if let Some(workshop_id) = extract_steam_workshop_id(&url) {
        on_update(ProbeUpdate::Status(
            "Fetching Steam Workshop details...".to_string(),
        ));
        match fetch_workshop_details(&workshop_id, &cancel) {
            Ok(details) => {
                if cancel.load(Ordering::Relaxed) {
                    on_update(ProbeUpdate::Cancelled);
                    return Ok(());
                }
                let title = details.title.clone();
                let mut tiers = [TierAvailability::unavailable(QualityTier::P480); 5];
                for (idx, tier) in QualityTier::ALL.iter().copied().enumerate() {
                    let is_ws = tier == QualityTier::P1080;
                    tiers[idx] = TierAvailability {
                        tier,
                        available: is_ws,
                        has_60fps: is_ws,
                        size_30fps_bytes: if is_ws { details.file_size } else { 0 },
                        size_30fps_estimated: false,
                        size_60fps_bytes: if is_ws { details.file_size } else { 0 },
                        size_60fps_estimated: false,
                    };
                }
                on_update(ProbeUpdate::Ready(Box::new(VideoProbeInfo {
                    url,
                    title,
                    tiers,
                    default_tier: QualityTier::P1080,
                    default_fps: 60,
                    duration_secs: None,
                    steam_workshop: Some(details),
                    direct_streams: HashMap::new(),
                    yt_streams: HashMap::new(),
                })));
                return Ok(());
            }
            Err(err) => {
                if cancel.load(Ordering::Relaxed) {
                    on_update(ProbeUpdate::Cancelled);
                    return Ok(());
                }
                return Err(err);
            }
        }
    }

    // For generic webpage URLs (non-YouTube/X/TikTok/Instagram/etc.), scan the HTML first for
    // direct 4K / 2K / 1080p `.mp4`/`.webm` download links so full-res streams are exposed
    // instead of only a low-res `<video>` preview clip.
    if is_generic_webpage_candidate(&url) {
        on_update(ProbeUpdate::Status(
            "Scanning page for HD & 4K video links...".to_string(),
        ));
        match probe_html_webpage_videos(&url, &cancel) {
            Ok(Some(info)) => {
                if cancel.load(Ordering::Relaxed) {
                    on_update(ProbeUpdate::Cancelled);
                } else {
                    on_update(ProbeUpdate::Ready(Box::new(info)));
                }
                return Ok(());
            }
            Ok(None) => {
                if cancel.load(Ordering::Relaxed) {
                    on_update(ProbeUpdate::Cancelled);
                    return Ok(());
                }
                log::info!("No direct high-res stream found, trying the video engine");
            }
            Err(_) => {
                if cancel.load(Ordering::Relaxed) {
                    on_update(ProbeUpdate::Cancelled);
                    return Ok(());
                }
                log::info!("Direct HTML scan unavailable, trying the video engine");
            }
        }
    }

    let engine_path = match ensure_video_backend(&cancel, &mut |frac, msg| {
        if let Some(f) = frac {
            on_update(ProbeUpdate::Progress {
                fraction: f,
                message: msg,
            });
        } else {
            on_update(ProbeUpdate::Status(msg));
        }
    })? {
        BackendOutcome::Ready(p) => p,
        BackendOutcome::Cancelled => {
            on_update(ProbeUpdate::Cancelled);
            return Ok(());
        }
    };

    on_update(ProbeUpdate::Status(
        "Checking available qualities...".to_string(),
    ));

    let run_probe_once = |bin_path: &Path, force_ipv4: bool| -> Result<Result<String, String>> {
        let mut cmd_args: Vec<String> = vec![
            "-J".to_string(),
            "--no-playlist".to_string(),
            "--no-warnings".to_string(),
        ];
        cmd_args.extend(yt_dlp_common_args_for_url(force_ipv4, is_youtube_host(&url)));
        cmd_args.push(url.clone());

        let mut child_guard = ChildKillGuard::new(
            Command::new(bin_path)
                .args(&cmd_args)
                .env("PYTHONUTF8", "1")
                .env("PYTHONIOENCODING", "utf-8:replace")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .context("Failed to start video quality check")?,
        );

        let stdout = child_guard.as_mut().and_then(|c| c.stdout.take());
        let stderr = child_guard.as_mut().and_then(|c| c.stderr.take());

        let stdout_handle = std::thread::spawn(move || {
            stdout
                .map(|out| read_pipe_lossy_to_string(out, 16 * 1024 * 1024))
                .unwrap_or_default()
        });
        let stderr_handle = std::thread::spawn(move || {
            stderr
                .map(|err| read_pipe_lossy_to_string(err, 512 * 1024))
                .unwrap_or_default()
        });

        let start = Instant::now();
        let exit_status = loop {
            if cancel.load(Ordering::Relaxed) {
                child_guard.kill_now();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                return Ok(Err("__CANCELLED__".to_string()));
            }
            if start.elapsed() >= PROBE_TIMEOUT {
                child_guard.kill_now();
                let _ = stdout_handle.join();
                let _ = stderr_handle.join();
                bail!(
                    "Timed out while checking video qualities (20s). Check the link and try again."
                );
            }
            let Some(child) = child_guard.as_mut() else {
                bail!("Video quality check ended unexpectedly.");
            };
            match child.try_wait()? {
                Some(status) => {
                    child_guard.disarm();
                    break status;
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        };

        let json_text = stdout_handle.join().unwrap_or_default();
        let err_text = stderr_handle.join().unwrap_or_default();
        if exit_status.success() {
            Ok(Ok(json_text))
        } else {
            Ok(Err(err_text))
        }
    };

    let first_probe = match run_probe_once(&engine_path, true)? {
        Ok(text) => Ok(text),
        Err(ref e) if e == "__CANCELLED__" => Err(e.clone()),
        Err(err_text) if is_ipv4_connectivity_error(&err_text) && !cancel.load(Ordering::Relaxed) => {
            log::info!("IPv4 probe connectivity failure; retrying with dual-stack/IPv6");
            run_probe_once(&engine_path, false)?
        }
        Err(err_text) => Err(err_text),
    };

    let json_text = match first_probe {
        Ok(text) => text,
        Err(ref e) if e == "__CANCELLED__" => {
            on_update(ProbeUpdate::Cancelled);
            return Ok(());
        }
        Err(err_text) => {
            log_engine_failure(&url, &err_text);
            bail!(
                "{}",
                friendly_video_engine_error(
                    &err_text,
                    "Could not read video qualities. Verify the link is public and valid."
                )
            );
        }
    };

    let info = parse_video_metadata_json(&url, &json_text)?;
    on_update(ProbeUpdate::Ready(Box::new(info)));
    Ok(())
}

const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(90);
const FFMPEG_REMUX_TIMEOUT: Duration = Duration::from_secs(30);
const FFMPEG_REMUX_STALL_TIMEOUT: Duration = Duration::from_secs(20);
const FFMPEG_TRANSCODE_TIMEOUT: Duration = Duration::from_secs(600);
const FFMPEG_TRANSCODE_STALL_TIMEOUT: Duration = Duration::from_secs(60);

fn dir_total_file_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .fold(0u64, u64::saturating_add)
}

enum SingleDownloadOutcome {
    Downloaded { path: PathBuf, title: String },
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
fn parse_download_output_line(
    is_err: bool,
    line: &str,
    out_dir: &Path,
    path_prefix: &str,
    title_prefix: &str,
    final_path: &mut Option<PathBuf>,
    final_title: &mut Option<String>,
    saw_max_filesize_abort: &mut bool,
) -> Option<(f32, String)> {
    let trimmed = line.trim();
    if !is_err
        && final_path.is_none()
        && let Some(p) = trimmed.strip_prefix(path_prefix)
    {
        let p = p.trim();
        if !p.is_empty() {
            let cand = PathBuf::from(p);
            if crate::engine::local_files::inside(out_dir, &cand) {
                *final_path = Some(cand);
            } else {
                log::warn!("Ignored out-of-directory video engine filepath marker");
            }
        }
        return None;
    }
    if !is_err
        && final_title.is_none()
        && let Some(t) = trimmed.strip_prefix(title_prefix)
    {
        let t = t.trim();
        if !t.is_empty() {
            *final_title = Some(t.to_string());
        }
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.contains("max-filesize") || low.contains("file is larger than") {
        *saw_max_filesize_abort = true;
    }
    parse_download_progress(trimmed)
}

#[allow(clippy::too_many_arguments)]
fn execute_single_download<F>(
    engine_path: &Path,
    url: &str,
    out_dir: &Path,
    format_sel: &str,
    suffix: Option<&str>,
    max_download_size_mb: Option<u64>,
    speed_limit_kbps: u64,
    clip_range: Option<ClipRange>,
    force_ipv4: bool,
    cancel: &AtomicBool,
    on_update: &mut F,
) -> Result<SingleDownloadOutcome>
where
    F: FnMut(DownloadUpdate),
{
    let started_at = SystemTime::now();
    let nonce = next_marker_nonce();
    let path_prefix = format!("OURWALLPAPER_FILE_{nonce}:");
    let title_prefix = format!("OURWALLPAPER_TITLE_{nonce}:");
    let mut args = build_download_args_with_markers(
        url,
        out_dir,
        format_sel,
        suffix,
        speed_limit_kbps,
        clip_range,
        &path_prefix,
        &title_prefix,
    );
    if !force_ipv4 {
        args.retain(|a| a != "--force-ipv4");
    }
    if let Some(mb) = max_download_size_mb.filter(|&m| m > 0)
        && clip_range.is_none()
    {
        let insert_pos = args.len().saturating_sub(1);
        args.insert(insert_pos, "--max-filesize".to_string());
        args.insert(insert_pos + 1, format!("{mb}M"));
    }
    let mut child_guard = ChildKillGuard::new(
        Command::new(engine_path)
            .args(&args)
            .env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8:replace")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("Failed to start video download")?,
    );

    let stdout = child_guard.as_mut().and_then(|c| c.stdout.take());
    let stderr = child_guard.as_mut().and_then(|c| c.stderr.take());

    let (line_tx, line_rx) = std::sync::mpsc::channel::<(bool, String)>();

    let tx_out = line_tx.clone();
    let out_handle = std::thread::spawn(move || {
        if let Some(stream) = stdout {
            for_each_pipe_line_lossy(stream, |line| {
                let _ = tx_out.send((false, line));
            });
        }
    });

    let tx_err = line_tx;
    let err_handle = std::thread::spawn(move || {
        let mut errs = Vec::new();
        if let Some(stream) = stderr {
            for_each_pipe_line_lossy(stream, |line| {
                if !line.trim().is_empty() {
                    errs.push(line.clone());
                    let _ = tx_err.send((true, line));
                }
            });
        }
        errs
    });

    let mut final_path: Option<PathBuf> = None;
    let mut final_title: Option<String> = None;
    let mut saw_max_filesize_abort = false;
    let mut last_activity = Instant::now();
    let mut last_size_probe = Instant::now();
    let mut last_dir_bytes = dir_total_file_bytes(out_dir);

    let exit_status = loop {
        while let Ok((is_err, line)) = line_rx.try_recv() {
            last_activity = Instant::now();
            if let Some((fraction, message)) = parse_download_output_line(
                is_err,
                &line,
                out_dir,
                &path_prefix,
                &title_prefix,
                &mut final_path,
                &mut final_title,
                &mut saw_max_filesize_abort,
            ) {
                on_update(DownloadUpdate::Progress { fraction, message });
            }
        }

        if last_size_probe.elapsed() >= Duration::from_secs(2) {
            last_size_probe = Instant::now();
            let cur_bytes = dir_total_file_bytes(out_dir);
            if cur_bytes != last_dir_bytes {
                last_dir_bytes = cur_bytes;
                last_activity = Instant::now();
            }
        }

        if cancel.load(Ordering::Relaxed) {
            child_guard.kill_now();
            let _ = out_handle.join();
            let _ = err_handle.join();
            // Brief retry allows Windows to release handles from the terminated child tree.
            cleanup_partial_downloads(out_dir, started_at);
            std::thread::sleep(Duration::from_millis(60));
            cleanup_partial_downloads(out_dir, started_at);
            return Ok(SingleDownloadOutcome::Cancelled);
        }

        if last_activity.elapsed() >= DOWNLOAD_STALL_TIMEOUT {
            log::warn!(
                "yt-dlp download stalled with no output or disk growth for {}s; terminating",
                DOWNLOAD_STALL_TIMEOUT.as_secs()
            );
            child_guard.kill_now();
            let _ = out_handle.join();
            let _ = err_handle.join();
            cleanup_partial_downloads(out_dir, started_at);
            std::thread::sleep(Duration::from_millis(60));
            cleanup_partial_downloads(out_dir, started_at);
            bail!(
                "Download stalled with no progress for {}s. Check your connection and try again.",
                DOWNLOAD_STALL_TIMEOUT.as_secs()
            );
        }

        let Some(child) = child_guard.as_mut() else {
            bail!("Video quality check ended unexpectedly.");
        };
        match child.try_wait()? {
            Some(status) => {
                child_guard.disarm();
                break status;
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };

    let _ = out_handle.join();
    let stderr_lines = err_handle.join().unwrap_or_default();

    while let Ok((is_err, line)) = line_rx.try_recv() {
        let _ = parse_download_output_line(
            is_err,
            &line,
            out_dir,
            &path_prefix,
            &title_prefix,
            &mut final_path,
            &mut final_title,
            &mut saw_max_filesize_abort,
        );
    }

    if saw_max_filesize_abort
        && let Some(mb) = max_download_size_mb.filter(|&m| m > 0)
    {
        cleanup_partial_downloads(out_dir, started_at);
        bail!(
            "This video exceeds your Max Download Size limit ({mb} MB). Increase or remove the limit in Settings."
        );
    }

    if !exit_status.success() {
        cleanup_partial_downloads(out_dir, started_at);
        let full_err = stderr_lines.join("\n");
        log_engine_failure(url, &full_err);
        if force_ipv4 && is_ipv4_connectivity_error(&full_err) && !cancel.load(Ordering::Relaxed) {
            log::info!("IPv4 download connectivity failure; retrying dual-stack/IPv6");
            return execute_single_download(
                engine_path,
                url,
                out_dir,
                format_sel,
                suffix,
                max_download_size_mb,
                speed_limit_kbps,
                clip_range,
                false,
                cancel,
                on_update,
            );
        }
        if let Some(mb) = max_download_size_mb.filter(|&m| m > 0)
            && (full_err.to_ascii_lowercase().contains("max-filesize")
                || full_err.to_ascii_lowercase().contains("larger than"))
        {
            bail!(
                "This video exceeds your Max Download Size limit ({mb} MB). Increase or remove the limit in Settings."
            );
        }
        bail!(
            "{}",
            friendly_video_engine_error(
                &full_err,
                "Unable to download video. Please try another quality or link."
            )
        );
    }

    let resolved_path = final_path
        .filter(|p| p.is_file() && crate::engine::local_files::inside(out_dir, p))
        .or_else(|| find_newest_video(out_dir, started_at))
        .with_context(|| {
            if let Some(mb) = max_download_size_mb.filter(|&m| m > 0) {
                format!(
                    "This video exceeded your Max Download Size limit ({mb} MB) and was skipped. Increase or remove the limit in Settings."
                )
            } else {
                "Download finished, but the saved video file could not be located.".to_string()
            }
        })?;

    if let Some(mb) = max_download_size_mb.filter(|&m| m > 0)
        && let Ok(meta) = std::fs::metadata(&resolved_path)
        && meta.len() > mb.saturating_mul(1024 * 1024)
    {
        let actual_mb = meta.len() as f64 / (1024.0 * 1024.0);
        if crate::engine::local_files::inside(out_dir, &resolved_path) {
            let _ = std::fs::remove_file(&resolved_path);
        }
        bail!(
            "Downloaded video ({actual_mb:.1} MB) exceeds your Max Download Size limit ({mb} MB). Increase or remove the limit in Settings."
        );
    }

    let title = final_title
        .filter(|t| !is_url_or_placeholder_title(t))
        .unwrap_or_else(|| {
            let stem = resolved_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Imported Video")
                .replace('_', " ");
            sanitize_video_title(&stem)
        });

    Ok(SingleDownloadOutcome::Downloaded {
        path: resolved_path,
        title,
    })
}

/// Fast lossless remux (`-c:v copy -movflags +faststart`) for fragmented DASH MP4s (~50ms, zero re-encoding),
/// falling back to H.264 transcode only if the remuxed stream still cannot be decoded natively.
pub(crate) fn try_remux_or_transcode_with_ffmpeg(
    src_path: &Path,
    cancel: &AtomicBool,
) -> Option<PathBuf> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let ffmpeg = find_ffmpeg_on_path()?;
    let stem = src_path.file_stem()?.to_string_lossy();
    let remux_path = src_path.with_file_name(format!("{stem}_ready.mp4"));

    // Pass 1: Instant lossless stream copy (fixes YouTube fragmented mp4_dash moov/moof layout in ~50ms).
    let remux_ok = run_ffmpeg_job(
        &ffmpeg,
        &[
            "-nostdin",
            "-y",
            "-protocol_whitelist",
            "file",
            "-i",
            &src_path.to_string_lossy(),
            "-an",
            "-c:v",
            "copy",
            "-movflags",
            "+faststart",
            &remux_path.to_string_lossy(),
        ],
        &remux_path,
        FFMPEG_REMUX_TIMEOUT,
        FFMPEG_REMUX_STALL_TIMEOUT,
        cancel,
    );
    if remux_ok && remux_path.is_file() {
        let r_str = remux_path.to_string_lossy().to_string();
        if verify_video_decodes(&r_str).is_ok() {
            return Some(remux_path);
        }
    }
    let _ = std::fs::remove_file(&remux_path);

    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    // Pass 2: Full H.264 transcode fallback if codec itself is unsupported by Media Foundation.
    let dst_path = src_path.with_file_name(format!("{stem}_h264.mp4"));
    let transcode_ok = run_ffmpeg_job(
        &ffmpeg,
        &[
            "-nostdin",
            "-y",
            "-protocol_whitelist",
            "file",
            "-i",
            &src_path.to_string_lossy(),
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "18",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
            &dst_path.to_string_lossy(),
        ],
        &dst_path,
        FFMPEG_TRANSCODE_TIMEOUT,
        FFMPEG_TRANSCODE_STALL_TIMEOUT,
        cancel,
    );
    if transcode_ok && dst_path.is_file() {
        Some(dst_path)
    } else {
        let _ = std::fs::remove_file(&dst_path);
        None
    }
}

fn run_ffmpeg_job(
    ffmpeg: &Path,
    args: &[&str],
    output_path: &Path,
    max_duration: Duration,
    stall_timeout: Duration,
    cancel: &AtomicBool,
) -> bool {
    let Ok(child) = Command::new(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    else {
        return false;
    };
    let mut guard = ChildKillGuard::new(child);
    let started = Instant::now();
    let mut last_activity = Instant::now();
    let mut last_probe = Instant::now();
    let mut last_size = std::fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);

    loop {
        if cancel.load(Ordering::Relaxed) {
            guard.kill_now();
            return false;
        }
        if last_probe.elapsed() >= Duration::from_secs(1) {
            last_probe = Instant::now();
            let cur_size = std::fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
            if cur_size != last_size {
                last_size = cur_size;
                last_activity = Instant::now();
            }
        }
        if started.elapsed() >= max_duration || last_activity.elapsed() >= stall_timeout {
            log::warn!(
                "FFmpeg job exceeded timeout (elapsed={:.1}s, stall={:.1}s); terminating",
                started.elapsed().as_secs_f32(),
                last_activity.elapsed().as_secs_f32()
            );
            guard.kill_now();
            return false;
        }
        let Some(child) = guard.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(Some(st)) => {
                guard.disarm();
                return st.success();
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => {
                guard.kill_now();
                return false;
            }
        }
    }
}

/// Step 2: Download the video in the chosen resolution & FPS into `out_dir`, verify real Windows
/// Media Foundation decoding immediately, and fall back automatically to a compatible stream if needed.
#[allow(clippy::too_many_arguments)]
pub fn download_youtube_wallpaper<F>(
    raw_url: &str,
    out_dir: &Path,
    custom_name: Option<&str>,
    tier: QualityTier,
    max_fps: u32,
    max_download_size_mb: Option<u64>,
    cancel: Arc<AtomicBool>,
    on_update: F,
) -> Result<()>
where
    F: FnMut(DownloadUpdate),
{
    download_youtube_wallpaper_with_options(
        raw_url,
        out_dir,
        custom_name,
        tier,
        max_fps,
        max_download_size_mb,
        0,
        None,
        None,
        cancel,
        on_update,
    )
}

/// Fast-path direct 8-connection Range download for a resolved YouTube / video-only stream URL.
#[allow(clippy::too_many_arguments)]
fn try_direct_accelerated_yt_stream<F>(
    stream: &ResolvedYtStream,
    out_dir: &Path,
    title: &str,
    source_label: &str,
    tier: QualityTier,
    max_download_size_mb: Option<u64>,
    speed_limit_kbps: u64,
    cancel: &Arc<AtomicBool>,
    on_update: &mut F,
) -> Result<Option<bool>>
where
    F: FnMut(DownloadUpdate),
{
    if !stream.is_direct_range_eligible || !stream.url.starts_with("https://") {
        return Ok(None);
    }
    let max_bytes = max_download_size_mb
        .filter(|&m| m > 0)
        .map(|m| m.saturating_mul(1024 * 1024));
    if let Some(limit_bytes) = max_bytes
        && stream.filesize > limit_bytes
    {
        let limit_mb = limit_bytes / (1024 * 1024);
        bail!(
            "This video ({}) exceeds your Max Download Size limit ({limit_mb} MB). Increase or remove the limit in Settings.",
            format_bytes_human(stream.filesize)
        );
    }

    let staging = new_download_folder(out_dir)?;
    let (part_path, final_path) = staging.stream_paths(title, &stream.extension);

    let opts = AccelDownloadOptions {
        wallpaper_id: "youtube",
        url: &stream.url,
        dest_part: &part_path,
        headers: &stream.headers,
        known_total_bytes: stream.filesize,
        max_bytes,
        speed_limit_kbps,
        progress_prefix: Some(tier.label()),
    };

    match download_url_accelerated(&opts, cancel, on_update) {
        Ok(false) => {
            on_update(DownloadUpdate::Cancelled);
            return Ok(Some(false));
        }
        Ok(true) => {}
        Err(err) => {
            if err.to_string().contains("Max Download Size limit") {
                return Err(err);
            }
            log::info!(
                "Direct 8x Range YouTube fast-path declined ({err}); falling back to video engine"
            );
            return Ok(None);
        }
    }

    std::fs::rename(&part_path, &final_path)?;
    on_update(DownloadUpdate::Status(
        "Verifying video playback...".to_string(),
    ));
    let mut path = final_path;
    let specs = match probe_video_specs(&path.to_string_lossy()) {
        Ok(s) => s,
        Err(dec_err) => {
            log::warn!(
                "Accelerated YouTube stream '{}' failed initial decode: {dec_err}",
                path.display()
            );
            if cancel.load(Ordering::Relaxed) {
                let _ = std::fs::remove_file(&path);
                on_update(DownloadUpdate::Cancelled);
                return Ok(Some(false));
            }
            if find_ffmpeg_on_path().is_some()
                && let Some(fixed) = try_remux_or_transcode_with_ffmpeg(&path, cancel)
            {
                let _ = std::fs::remove_file(&path);
                if cancel.load(Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&fixed);
                    on_update(DownloadUpdate::Cancelled);
                    return Ok(Some(false));
                }
                if let Ok(s) = probe_video_specs(&fixed.to_string_lossy()) {
                    path = fixed;
                    s
                } else {
                    let _ = std::fs::remove_file(&fixed);
                    return Ok(None);
                }
            } else {
                let _ = std::fs::remove_file(&path);
                return Ok(None);
            }
        }
    };

    if cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(&path);
        on_update(DownloadUpdate::Cancelled);
        return Ok(Some(false));
    }

    log::info!(
        "Verified 8x-accelerated video '{}': {} via {}",
        path.display(),
        specs.formatted_badge_with_size(),
        specs.decoder_desc
    );
    on_update(DownloadUpdate::Status("Applying wallpaper...".to_string()));
    on_update(DownloadUpdate::Completed(DownloadedVideo {
        title: title.to_string(),
        path: publish_video(&path, out_dir)?,
        quality_label: specs.formatted_badge(),
        source_label: source_label.to_string(),
        kind: CustomWallpaperKind::YouTubeVideo,
    }));
    Ok(Some(true))
}

/// Step 2 (Full Options): Supports native 8-connection Range acceleration for resolved direct
/// YouTube video-only streams, shared `speed_limit_kbps` cap, and `--download-sections` clip cuts.
#[allow(clippy::too_many_arguments)]
pub fn download_youtube_wallpaper_with_options<F>(
    raw_url: &str,
    out_dir: &Path,
    custom_name: Option<&str>,
    tier: QualityTier,
    max_fps: u32,
    max_download_size_mb: Option<u64>,
    speed_limit_kbps: u64,
    clip_range: Option<ClipRange>,
    resolved_stream: Option<&ResolvedYtStream>,
    cancel: Arc<AtomicBool>,
    mut on_update: F,
) -> Result<()>
where
    F: FnMut(DownloadUpdate),
{
    let url = validate_video_url(raw_url)?;

    if let Some(workshop_id) = extract_steam_workshop_id(&url) {
        on_update(DownloadUpdate::Status(
            "Fetching Steam Workshop details...".to_string(),
        ));
        let details = fetch_workshop_details(&workshop_id, &cancel)?;
        if let Some(mb) = max_download_size_mb.filter(|&m| m > 0)
            && details.file_size > mb.saturating_mul(1024 * 1024)
        {
            let actual_mb = details.file_size as f64 / (1024.0 * 1024.0);
            bail!(
                "This Steam Workshop item ({actual_mb:.1} MB) exceeds your Max Download Size limit ({mb} MB). Increase or remove the limit in Settings."
            );
        }
        return download_steam_workshop_wallpaper(
            &details,
            out_dir,
            custom_name,
            max_download_size_mb,
            cancel,
            on_update,
        );
    }

    crate::config::check_destination_writable_and_space(out_dir, 64 * 1024 * 1024)?;
    let source_label = format!("Imported from {}", detect_source_platform(&url));

    // Fast-path: for full-video imports with a range-eligible direct video-only stream URL,
    // download through our 8-connection Rust HTTP Range accelerator first (bypasses single-stream throttling).
    if clip_range.is_none()
        && let Some(stream) = resolved_stream
    {
        let title_hint = custom_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(sanitize_video_title)
            .unwrap_or_else(|| "Imported Video".to_string());
        on_update(DownloadUpdate::Progress {
            fraction: 0.0,
            message: format!("Downloading video ({} · {} FPS)...", tier.label(), max_fps),
        });
        if let Some(_done) = try_direct_accelerated_yt_stream(
            stream,
            out_dir,
            &title_hint,
            &source_label,
            tier,
            max_download_size_mb,
            speed_limit_kbps,
            &cancel,
            &mut on_update,
        )? {
            return Ok(());
        }
    }

    let engine_path = match ensure_video_backend(&cancel, &mut |frac, msg| {
        if let Some(f) = frac {
            on_update(DownloadUpdate::Progress {
                fraction: f,
                message: msg,
            });
        } else {
            on_update(DownloadUpdate::Status(msg));
        }
    })? {
        BackendOutcome::Ready(p) => p,
        BackendOutcome::Cancelled => {
            on_update(DownloadUpdate::Cancelled);
            return Ok(());
        }
    };

    let primary_sel = build_format_selector(tier.height(), max_fps);
    let mut selectors: Vec<(String, Option<String>)> = Vec::new();
    // If Inspect Link already resolved the exact highest-bitrate format ID (e.g. `313` 4K VP9),
    // target that exact stream first (critical for `--download-sections` clips & WYSIWYG size match).
    if let Some(stream) = resolved_stream
        && !stream.format_id.is_empty()
    {
        selectors.push((stream.format_id.clone(), None));
        selectors.push((primary_sel, Some("hq".to_string())));
    } else {
        selectors.push((primary_sel, None));
    }
    for (idx, fb) in build_fallback_format_selectors(tier.height(), max_fps)
        .into_iter()
        .enumerate()
    {
        selectors.push((fb, Some(format!("compat{}", idx + 1))));
    }

    let mut last_download_err: Option<String> = None;
    let mut saw_decode_failure = false;

    for (attempt_idx, (format_sel, suffix)) in selectors.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            on_update(DownloadUpdate::Cancelled);
            return Ok(());
        }
        if attempt_idx == 0 {
            let msg = if let Some(clip) = clip_range {
                format!(
                    "Downloading clip {}–{} ({} · {} FPS)...",
                    format_timestamp_input(clip.start_secs),
                    format_timestamp_input(clip.end_secs),
                    tier.label(),
                    max_fps
                )
            } else {
                format!("Downloading video ({} · {} FPS)...", tier.label(), max_fps)
            };
            on_update(DownloadUpdate::Progress {
                fraction: 0.0,
                message: msg,
            });
        } else {
            let retry_msg = if tier.height() > 1080 && format_sel.contains("height<=1080") {
                format!("{} stream unavailable, retrying 1080p...", tier.label())
            } else {
                "Fetching compatible hardware-playable stream...".to_string()
            };
            on_update(DownloadUpdate::Progress {
                fraction: 0.0,
                message: retry_msg,
            });
        }

        // Limit fallback file discovery, cancellation and decode cleanup to this attempt.
        let staging = new_download_folder(out_dir)?;
        let dl_res = execute_single_download(
            &engine_path,
            &url,
            &staging.0,
            format_sel,
            suffix.as_deref(),
            max_download_size_mb,
            speed_limit_kbps,
            clip_range,
            true,
            &cancel,
            &mut on_update,
        );

        let (mut path, raw_title) = match dl_res {
            Ok(SingleDownloadOutcome::Cancelled) => {
                on_update(DownloadUpdate::Cancelled);
                return Ok(());
            }
            Ok(SingleDownloadOutcome::Downloaded { path, title }) => (path, title),
            Err(err) => {
                let msg = err.to_string();
                if is_fatal_non_format_error(&msg) {
                    return Err(err);
                }
                log::warn!("Download attempt {} failed: {err}", attempt_idx + 1);
                last_download_err = Some(msg);
                continue;
            }
        };

        // Post-download decode verification: guarantee Windows Media Foundation decodes frame 0
        // and read honest ground-truth pixel dimensions + real FPS!
        on_update(DownloadUpdate::Status("Verifying video playback...".to_string()));
        let path_str = path.to_string_lossy().to_string();
        match probe_video_specs(&path_str) {
            Ok(specs) => {
                if cancel.load(Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&path);
                    on_update(DownloadUpdate::Cancelled);
                    return Ok(());
                }
                log::info!(
                    "Verified downloaded video '{}': {} via {}",
                    path.display(),
                    specs.formatted_badge_with_size(),
                    specs.decoder_desc
                );
                let final_name = custom_name
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or(raw_title);

                on_update(DownloadUpdate::Status("Applying wallpaper...".to_string()));
                on_update(DownloadUpdate::Completed(DownloadedVideo {
                    title: final_name,
                    path: publish_video(&path, out_dir)?,
                    quality_label: specs.formatted_badge(),
                    source_label: source_label.clone(),
                    kind: CustomWallpaperKind::YouTubeVideo,
                }));
                return Ok(());
            }
            Err(dec_err) => {
                log::warn!(
                    "Downloaded stream '{}' failed Media Foundation verification: {dec_err}",
                    path.display()
                );
                saw_decode_failure = true;

                // If ffmpeg is available on system PATH, try instant lossless remux first (~50ms), then H.264 transcode.
                if attempt_idx == 0 && !cancel.load(Ordering::Relaxed) && find_ffmpeg_on_path().is_some() {
                    on_update(DownloadUpdate::Status(
                        "Preparing video for native hardware playback...".to_string(),
                    ));
                    if let Some(fixed_path) = try_remux_or_transcode_with_ffmpeg(&path, &cancel) {
                        let _ = std::fs::remove_file(&path);
                        if cancel.load(Ordering::Relaxed) {
                            let _ = std::fs::remove_file(&fixed_path);
                            on_update(DownloadUpdate::Cancelled);
                            return Ok(());
                        }
                        let t_str = fixed_path.to_string_lossy().to_string();
                        if let Ok(specs) = probe_video_specs(&t_str) {
                            path = fixed_path;
                            let final_name = custom_name
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .unwrap_or(raw_title);
                            on_update(DownloadUpdate::Status("Applying wallpaper...".to_string()));
                            on_update(DownloadUpdate::Completed(DownloadedVideo {
                                title: final_name,
                                path: publish_video(&path, out_dir)?,
                                quality_label: specs.formatted_badge(),
                                source_label: source_label.clone(),
                                kind: CustomWallpaperKind::YouTubeVideo,
                            }));
                            return Ok(());
                        }
                        let _ = std::fs::remove_file(&fixed_path);
                    }
                    if cancel.load(Ordering::Relaxed) {
                        let _ = std::fs::remove_file(&path);
                        on_update(DownloadUpdate::Cancelled);
                        return Ok(());
                    }
                }

                // Remove unplayable stream before trying the next compatible fallback selector.
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    if saw_decode_failure {
        bail!(
            "This video stream could not be decoded on this PC. Try 1080p quality or install the VP9/AV1 Video Extensions from Microsoft Store."
        );
    }
    bail!(
        "{}",
        last_download_err.unwrap_or_else(|| {
            "Unable to download this video. Check your connection or try another quality."
                .to_string()
        })
    )
}

pub(crate) fn new_download_folder(parent: &Path) -> Result<TempDirGuard> {
    loop {
        let seq = BACKEND_PART_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".ourwallpaper-{}-{seq}", std::process::id()));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(TempDirGuard(path)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err).context("creating download staging folder"),
        }
    }
}

/// Remove orphaned `.ourwallpaper-<dead_pid>-<seq>` download staging folders left behind by a
/// crashed or force-terminated process, leaving live-PID folders and non-staging entries intact.
pub fn cleanup_stale_download_staging_dirs(wallpapers_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(wallpapers_dir) else {
        return 0;
    };
    let my_pid = std::process::id();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_dir() || !crate::engine::local_files::ordinary(&p) {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(rest) = name.strip_prefix(".ourwallpaper-")
            && let Some(pid_s) = rest.split('-').next()
            && let Ok(pid) = pid_s.parse::<u32>()
            && pid != my_pid
            && !crate::platform::win32_desktop::is_process_alive(pid)
            && std::fs::remove_dir_all(&p).is_ok()
        {
            removed += 1;
        }
    }
    if removed > 0 {
        log::info!(
            "Cleaned up {removed} orphaned download staging folder(s) in {}",
            wallpapers_dir.display()
        );
    }
    removed
}

// Reserve a destination before renaming so simultaneous imports of the same
// video cannot overwrite one another. Both paths are on the library volume.
fn publish_video(path: &Path, library: &Path) -> Result<PathBuf> {
    publish_video_as(path, library, path)
}

/// Reserve a name before rename, which may otherwise replace an existing library file.
pub(crate) fn publish_video_as(path: &Path, library: &Path, desired: &Path) -> Result<PathBuf> {
    let stem = desired
        .file_stem()
        .context("missing video filename")?
        .to_string_lossy();
    let ext = desired
        .extension()
        .context("missing video extension")?
        .to_string_lossy();
    for n in 0..10_000 {
        let name = if n == 0 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let dest = library.join(name);
        match std::fs::File::create_new(&dest) {
            Ok(file) => drop(file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err).context("reserving library filename"),
        }
        if let Err(err) = std::fs::rename(path, &dest) {
            let _ = std::fs::remove_file(&dest);
            return Err(err).context("moving verified video into library");
        }
        return Ok(dest);
    }
    bail!("No unused filename available for {stem}")
}

pub(crate) struct TempDirGuard(pub(crate) PathBuf);

impl TempDirGuard {
    // Keep both download and decoder repair outputs private until verification succeeds.
    fn stream_paths(&self, title: &str, extension: &str) -> (PathBuf, PathBuf) {
        let stem = crate::config::sanitize_windows_filename(title, "Imported_Video", 56);
        let ext = match extension.trim().to_ascii_lowercase().as_str() {
            "mp4" => "mp4",
            "webm" => "webm",
            "mkv" => "mkv",
            "mov" => "mov",
            _ => "mp4",
        };
        (self.0.join("stream.part"), self.0.join(format!("{stem}.{ext}")))
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Automated CLI verification (`ourwallpaper.exe --test-youtube-qualities <URL>`):
/// Sequentially tests ALL 9 quality & framerate tiers (`480p 30fps`, `720p 30fps`, `720p 60fps`,
/// `1080p 30fps`, `1080p 60fps`, `2K 30fps`, `2K 60fps`, `4K 30fps`, `4K 60fps`):
/// - Downloads into a temporary folder.
/// - Runs `VideoDecoder` + real `wgpu` GPU texture uploads (`NV12` R8+RG8 or `BGRA`) for 120 frames.
/// - Measures exact wall-clock playback speed ratio (`expected_pts_elapsed / wall_clock_elapsed`)
///   and achieved FPS, asserting `0.92x <= speed_ratio <= 1.08x` (zero slow-motion).
/// - Immediately deletes every downloaded file before moving to the next tier and removes the temp folder.
pub fn run_all_qualities_decode_test(url: &str) -> Result<()> {
    println!("==========================================================================");
    println!("  OurWallpaper 9-Tier Multi-Quality GPU Upload & Real-Time Speed Matrix");
    println!("  URL: {url}");
    println!("==========================================================================");

    let temp_dir = std::env::temp_dir().join(format!(
        "ourwallpaper_quality_test_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&temp_dir)?;
    let _cleanup = TempDirGuard(temp_dir.clone());

    let mut gpu_uploader = HeadlessVideoUploader::new()
        .context("Failed to initialize headless wgpu device for GPU video upload benchmark")?;
    let sleeper = HighResSleeper::new();

    let cases: &[(QualityTier, u32)] = &[
        (QualityTier::P480, 30),
        (QualityTier::P720, 30),
        (QualityTier::P720, 60),
        (QualityTier::P1080, 30),
        (QualityTier::P1080, 60),
        (QualityTier::P1440, 30),
        (QualityTier::P1440, 60),
        (QualityTier::P2160, 30),
        (QualityTier::P2160, 60),
    ];

    let total_cases = cases.len();
    let target_frames: u32 = 120;
    let cancel = Arc::new(AtomicBool::new(false));

    for (idx, &(tier, fps)) in cases.iter().enumerate() {
        let mut downloaded: Option<DownloadedVideo> = None;
        let mut last_status = String::new();

        download_youtube_wallpaper(
            url,
            &temp_dir,
            Some(&format!("Test {} {}fps", tier.label(), fps)),
            tier,
            fps,
            None,
            Arc::clone(&cancel),
            |upd| match upd {
                DownloadUpdate::Progress { message, .. } => last_status = message,
                DownloadUpdate::Status(s) => last_status = s,
                DownloadUpdate::Completed(v) => downloaded = Some(v),
                _ => {}
            },
        )
        .with_context(|| format!("Failed tier {} {}fps", tier.label(), fps))?;

        let vid = downloaded.with_context(|| {
            format!(
                "Tier {} {}fps returned no video (last status: {last_status})",
                tier.label(),
                fps
            )
        })?;

        let file_mb = std::fs::metadata(&vid.path)
            .map(|m| m.len() as f64 / (1024.0 * 1024.0))
            .unwrap_or(0.0);
        let path_str = vid.path.to_string_lossy().to_string();

        // Run real Media Foundation threaded VideoDecoder + real wgpu GPU texture uploads for 120 frames
        let decoder = VideoDecoder::start(path_str.clone());
        let mut seq = 0u64;
        let mut frame_buf = VideoFrameBuffer::default();
        let bench_deadline = Instant::now() + Duration::from_secs(14);

        let mut frames_uploaded: u32 = 0;
        let mut first_wall: Option<Instant> = None;
        let mut last_wall = Instant::now();
        let mut prev_pts: i64 = 0;
        let mut accum_pts_100ns: i64 = 0;
        let mut dw = 0u32;
        let mut dh = 0u32;

        while frames_uploaded < target_frames && Instant::now() < bench_deadline {
            if decoder.take_if_newer(&mut seq, &mut frame_buf) {
                gpu_uploader.upload(&frame_buf);
                let now = Instant::now();
                dw = frame_buf.width;
                dh = frame_buf.height;

                if frames_uploaded == 0 {
                    first_wall = Some(now);
                    prev_pts = frame_buf.pts_100ns;
                } else {
                    if frame_buf.pts_100ns > prev_pts {
                        accum_pts_100ns += frame_buf.pts_100ns - prev_pts;
                    }
                    prev_pts = frame_buf.pts_100ns;
                    last_wall = now;
                }
                frames_uploaded += 1;
            } else {
                if let Some(err) = decoder.last_error() {
                    drop(decoder);
                    gpu_uploader.clear_textures();
                    let _ = std::fs::remove_file(&vid.path);
                    bail!(
                        "VideoDecoder worker failed on {} {}fps: {err}",
                        tier.label(),
                        fps
                    );
                }
                sleeper.sleep(Duration::from_millis(1));
            }
        }

        let dec_desc = decoder.decoder_label();
        let dropped = decoder.dropped_frames();
        drop(decoder);
        gpu_uploader.clear_textures();

        // Immediately delete test video file before moving to the next tier
        let _ = std::fs::remove_file(&vid.path);

        if frames_uploaded < target_frames {
            bail!(
                "Tier {} {}fps only decoded/uploaded {frames_uploaded}/{target_frames} frames within timeout",
                tier.label(),
                fps
            );
        }

        let wall_elapsed = last_wall
            .duration_since(first_wall.unwrap_or(last_wall))
            .as_secs_f64()
            .max(0.001);
        let expected_pts_elapsed = accum_pts_100ns as f64 / 10_000_000.0;
        let speed_ratio = expected_pts_elapsed / wall_elapsed;
        let achieved_fps = (frames_uploaded - 1) as f64 / wall_elapsed;

        let short_side = dw.min(dh);
        if short_side < tier.bucket_min_height() {
            bail!(
                "Expected decoded short side >= {} for {}, got {}x{}",
                tier.bucket_min_height(),
                tier.label(),
                dw,
                dh
            );
        }

        if !(0.92..=1.08).contains(&speed_ratio) {
            bail!(
                "Tier {} {}fps failed real-time speed check: speed_ratio={speed_ratio:.3}x (expected 0.92x..1.08x; pts={expected_pts_elapsed:.3}s, wall={wall_elapsed:.3}s, fps={achieved_fps:.1}, dropped={dropped})",
                tier.label(),
                fps
            );
        }

        let ext = vid
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("?");
        println!(
            "[{}/{}] {:<5} {:>2}fps : PASS | {}x{} (.{}, {:>4.1} MB) | {:>5.1} FPS | speed={:.3}x (drop={}) | {} [cleaned]",
            idx + 1,
            total_cases,
            tier.label(),
            fps,
            dw,
            dh,
            ext,
            file_mb,
            achieved_fps,
            speed_ratio,
            dropped,
            dec_desc
        );
    }

    println!("==========================================================================");
    println!("  ALL {total_cases} TIERS (480p30 -> 4K60) PASSED AT ~1.00x SPEED & CLEANED UP");
    println!("==========================================================================");
    Ok(())
}

// =============================================================================
// SMART GENERIC HTML DIRECT-VIDEO LINK EXTRACTOR & STREAM DOWNLOADER
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlVideoCandidate {
    pub url: String,
    pub tier: QualityTier,
    pub is_preview: bool,
    pub is_primary: bool,
    pub tier_explicit: bool,
    pub is_over_4k: bool,
    pub advertised_bytes: u64,
    pub content_length: u64,
    pub extension: String,
}

/// Returns `true` for generic `http(s)` webpage URLs or direct video URLs where scanning the
/// page directly can uncover full 4K/2K/1080p `.mp4`/`.webm` download links missed by `yt-dlp`.
pub fn is_generic_webpage_candidate(url: &str) -> bool {
    if is_steam_workshop_url(url) {
        return false;
    }
    let Some(host) = extract_url_host(url) else {
        return false;
    };
    let h = host.to_ascii_lowercase();
    let skip_hosts = [
        "youtube.com",
        "youtu.be",
        "twitter.com",
        "x.com",
        "instagram.com",
        "tiktok.com",
        "reddit.com",
        "redd.it",
        "vimeo.com",
        "twitch.tv",
        "facebook.com",
        "fb.watch",
        "bilibili.com",
        "dailymotion.com",
    ];
    !skip_hosts
        .iter()
        .any(|d| h == *d || h.ends_with(&format!(".{d}")))
}

fn extract_url_host(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port.split(':').next()?;
    if host.is_empty() { None } else { Some(host) }
}

fn extract_url_origin(url: &str) -> Option<String> {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("https://") {
        ("https", r)
    } else {
        ("http", url.strip_prefix("http://")?)
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

/// Resolve a relative or protocol-relative URL from an HTML attribute against `base_url`.
pub fn resolve_relative_url(base_url: &str, raw_href: &str) -> Option<String> {
    let decoded = raw_href
        .trim()
        .replace("&amp;", "&")
        .replace("&#x2F;", "/")
        .replace("&#47;", "/");
    let href = decoded.trim();
    if href.is_empty()
        || href.starts_with('#')
        || href.starts_with("javascript:")
        || href.starts_with("mailto:")
        || href.starts_with("data:")
    {
        return None;
    }
    let resolved = if href.starts_with("https://") || href.starts_with("http://") {
        href.to_string()
    } else {
        let origin = extract_url_origin(base_url)?;
        if let Some(rest) = href.strip_prefix("//") {
            let scheme = if base_url.starts_with("http://") {
                "http"
            } else {
                "https"
            };
            format!("{scheme}://{rest}")
        } else if href.starts_with('/') {
            format!("{origin}{href}")
        } else {
            // Path-relative against base directory
            let clean_base = base_url.split(['?', '#']).next().unwrap_or(base_url);
            match clean_base.rfind('/') {
                Some(pos) if pos >= origin.len() => format!("{}{href}", &clean_base[..=pos]),
                _ => format!("{origin}/{href}"),
            }
        }
    };
    Some(resolved.replace(' ', "%20"))
}

fn direct_video_extension(url: &str) -> Option<&'static str> {
    let clean = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    if clean.ends_with(".mp4") {
        Some("mp4")
    } else if clean.ends_with(".webm") {
        Some("webm")
    } else if clean.ends_with(".mov") {
        Some("mov")
    } else if clean.ends_with(".mkv") {
        Some("mkv")
    } else {
        None
    }
}

fn is_non_video_asset_url(url: &str) -> bool {
    let clean = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    for ext in [
        ".jpg", ".jpeg", ".png", ".webp", ".gif", ".svg", ".ico", ".css", ".js", ".json", ".xml",
        ".pdf", ".zip", ".rar", ".7z", ".woff", ".woff2", ".ttf",
    ] {
        if clean.ends_with(ext) {
            return true;
        }
    }
    false
}

/// Parse advertised size text like `(5.0Mb)`, `42.5 MB`, `1.2 GB`, `850 KB` into approximate bytes.
fn parse_advertised_size_bytes(text: &str) -> u64 {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut best = 0u64;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            let mut has_dot = false;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || (bytes[i] == b'.' && !has_dot))
            {
                if bytes[i] == b'.' {
                    has_dot = true;
                }
                i += 1;
            }
            let num_s = &lower[start..i];
            let mut u_start = i;
            while u_start < bytes.len() && bytes[u_start].is_ascii_whitespace() {
                u_start += 1;
            }
            let rest = &lower[u_start..];
            let mult: f64 = if rest.starts_with("gb") || rest.starts_with("gib") {
                1024.0 * 1024.0 * 1024.0
            } else if rest.starts_with("mb") || rest.starts_with("mib") {
                1024.0 * 1024.0
            } else if rest.starts_with("kb") || rest.starts_with("kib") {
                1024.0
            } else {
                0.0
            };
            if mult > 0.0
                && let Ok(val) = num_s.parse::<f64>()
                && val.is_finite()
                && val > 0.0
            {
                let bytes_f = val * mult;
                if bytes_f.is_finite() && bytes_f <= MAX_ADVERTISED_BYTES as f64 {
                    best = best.max(bytes_f.round() as u64);
                }
            }
        } else {
            i += 1;
        }
    }
    best
}

fn contains_token(hay: &str, needle: &str) -> bool {
    let hb = hay.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    let mut pos = 0;
    while let Some(rel) = hay[pos..].find(needle) {
        let start = pos + rel;
        let end = start + nb.len();
        let left_ok = start == 0 || !hb[start - 1].is_ascii_alphanumeric();
        let right_ok = end == hb.len() || !hb[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        pos = start + 1;
    }
    false
}

/// Classify a candidate video URL + anchor/attribute context into
/// `(QualityTier, is_preview, advertised_bytes, tier_explicit, is_over_4k)`.
fn classify_video_candidate(
    url: &str,
    context_text: &str,
    from_video_tag: bool,
) -> (QualityTier, bool, u64, bool, bool) {
    let url_l = url.to_ascii_lowercase();
    let combined = format!("{url_l} {}", context_text.to_ascii_lowercase());
    let adv_bytes = parse_advertised_size_bytes(context_text);

    let is_low_preview = url_l.contains("/previews/")
        || url_l.contains("/preview/")
        || url_l.contains("-player.")
        || url_l.contains("_player.")
        || url_l.contains("-preview.")
        || url_l.contains("_preview.")
        || combined.contains("960x540")
        || combined.contains("720x405")
        || combined.contains("640x360")
        || combined.contains("854x480")
        || combined.contains("540p")
        || combined.contains("360p")
        || combined.contains("240p")
        || combined.contains("preview")
        || combined.contains("thumb");

    if !is_low_preview
        && (combined.contains("7680x4320")
            || combined.contains("7680_4320")
            || combined.contains("4320p")
            || contains_token(&combined, "8k"))
    {
        return (QualityTier::P2160, false, adv_bytes, true, true);
    }
    if !is_low_preview
        && (combined.contains("3840x2160")
            || combined.contains("3840_2160")
            || combined.contains("2160p")
            || contains_token(&combined, "2160")
            || contains_token(&combined, "4k")
            || contains_token(&combined, "uhd"))
    {
        return (QualityTier::P2160, false, adv_bytes, true, false);
    }
    if !is_low_preview
        && (combined.contains("2560x1440")
            || combined.contains("2560_1440")
            || combined.contains("1440p")
            || contains_token(&combined, "1440")
            || contains_token(&combined, "2k")
            || contains_token(&combined, "qhd"))
    {
        return (QualityTier::P1440, false, adv_bytes, true, false);
    }
    if !is_low_preview
        && (combined.contains("1920x1080")
            || combined.contains("1920_1080")
            || combined.contains("1080p")
            || contains_token(&combined, "1080")
            || contains_token(&combined, "fhd")
            || combined.contains("/dl/hd/")
            || combined.contains("hd wallpaper")
            || combined.contains("full hd")
            || contains_token(&combined, "hd"))
    {
        return (QualityTier::P1080, false, adv_bytes, true, false);
    }
    if combined.contains("1280x720")
        || combined.contains("1280_720")
        || combined.contains("720p")
        || contains_token(&combined, "720")
    {
        return (QualityTier::P720, is_low_preview, adv_bytes, true, false);
    }
    if is_low_preview
        || contains_token(&combined, "480p")
        || contains_token(&combined, "480")
        || contains_token(&combined, "sd")
    {
        return (QualityTier::P480, true, adv_bytes, is_low_preview, false);
    }
    if from_video_tag {
        (QualityTier::P480, true, adv_bytes, false, false)
    } else {
        (QualityTier::P1080, false, adv_bytes, false, false)
    }
}

/// Parse HTML tag attributes safely, supporting `"double"`, `'single'`, and unquoted HTML5 values.
fn parse_html_attributes(tag_inner: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let bytes = tag_inner.as_bytes();
    let mut i = 0;

    // Skip tag name
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'/' && bytes[i] != b'>'
    {
        i += 1;
    }

    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'>'
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = tag_inner[name_start..i].to_ascii_lowercase();
        if name.is_empty() {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            attrs.push((name, String::new()));
            continue;
        }
        i += 1; // skip '='
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let v_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let v = tag_inner[v_start..i].to_string();
            if i < bytes.len() {
                i += 1;
            }
            v
        } else {
            let v_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            tag_inner[v_start..i].to_string()
        };
        attrs.push((name, val));
    }

    attrs
}

fn strip_html_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    decode_basic_html_entities(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn decode_basic_html_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
        .replace("&ndash;", "-")
        .replace("&mdash;", "-")
}

/// Find the closing `>` of an HTML tag starting at `start` (`html.as_bytes()[start] == b'<'`),
/// respecting `"double"` and `'single'` quoted attribute values.
fn find_html_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start.saturating_add(1);
    let mut quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn extract_html_page_title(html: &str, page_url: &str) -> String {
    let lower = html.to_ascii_lowercase();

    // 1. Check `<meta property="og:title" content="...">`
    let mut scan = 0;
    while let Some(rel) = lower[scan..].find("<meta") {
        let start = scan + rel;
        let after_name = start + 5;
        if after_name < lower.len()
            && !matches!(lower.as_bytes()[after_name], b' ' | b'\t' | b'\r' | b'\n' | b'/' | b'>')
        {
            scan = after_name;
            continue;
        }
        let Some(end) = find_html_tag_end(html, start) else {
            break;
        };
        let tag_inner = &html[start + 1..end];
        let attrs = parse_html_attributes(tag_inner);
        let is_og_title = attrs
            .iter()
            .any(|(k, v)| (k == "property" || k == "name") && v.eq_ignore_ascii_case("og:title"));
        if is_og_title
            && let Some((_, content)) = attrs.iter().find(|(k, _)| k == "content")
        {
            let cleaned = clean_extracted_webpage_title(&decode_basic_html_entities(content));
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
        scan = end + 1;
    }

    // 2. `<title>...</title>` or `<h1>...</h1>` (requiring tag-name delimiter after tag name)
    for tag in ["title", "h1"] {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        let mut pos = 0;
        while let Some(rel) = lower[pos..].find(&open) {
            let s = pos + rel;
            let after_name = s + open.len();
            if after_name < lower.len()
                && !matches!(
                    lower.as_bytes()[after_name],
                    b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/'
                )
            {
                pos = after_name;
                continue;
            }
            let Some(gt) = find_html_tag_end(html, s) else {
                break;
            };
            let body_start = gt + 1;
            if let Some(e_rel) = lower[body_start..].find(&close) {
                let raw = strip_html_tags(&html[body_start..body_start + e_rel]);
                let cleaned = clean_extracted_webpage_title(&raw);
                if !cleaned.is_empty() {
                    return cleaned;
                }
                pos = body_start + e_rel + close.len();
            } else {
                break;
            }
        }
    }

    // 3. Fallback to URL path slug
    let slug = page_url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("Imported Video")
        .replace(['-', '_'], " ");
    let cleaned = sanitize_video_title(&slug);
    if cleaned.is_empty() || is_url_or_placeholder_title(&cleaned) {
        "Imported Video".to_string()
    } else {
        cleaned
    }
}

fn clean_extracted_webpage_title(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    for sep in [" | ", " — ", " - "] {
        if let Some((head, _)) = s.split_once(sep)
            && head.trim().chars().count() >= 3
        {
            s = head.trim().to_string();
        }
    }
    for suffix in [
        " Live Wallpaper 4K",
        " 4K Live Wallpaper",
        " Free Live Wallpaper",
        " Live Wallpaper",
        " Wallpaper",
    ] {
        if let Some(stripped) = s
            .to_ascii_lowercase()
            .strip_suffix(&suffix.to_ascii_lowercase())
            .map(|prefix| s[..prefix.len()].trim().to_string())
            && stripped.chars().count() >= 3
        {
            s = stripped;
        }
    }
    let final_t = sanitize_video_title(&s);
    if is_url_or_placeholder_title(&final_t) {
        String::new()
    } else {
        final_t
    }
}

fn is_social_share_url(url: &str) -> bool {
    let l = url.to_ascii_lowercase();
    l.contains("facebook.com/sharer")
        || l.contains("twitter.com/intent")
        || l.contains("x.com/intent")
        || l.contains("pinterest.com/pin")
        || l.contains("reddit.com/submit")
        || l.contains("linkedin.com/cws")
        || l.contains("vk.com/share")
        || l.contains("vkontakte.ru/share")
}

fn looks_like_video_download_anchor(resolved_url: &str, anchor_text: &str) -> bool {
    if is_non_video_asset_url(resolved_url) || is_social_share_url(resolved_url) {
        return false;
    }
    if direct_video_extension(resolved_url).is_some() {
        return true;
    }
    let url_l = resolved_url.to_ascii_lowercase();
    let txt_l = anchor_text.to_ascii_lowercase();
    let url_hint = url_l.contains("/dl/")
        || url_l.contains("/download/")
        || url_l.contains("download.php")
        || url_l.contains("download=")
        || url_l.contains("file=")
        || url_l.contains("video");
    let txt_hint = txt_l.contains("mp4")
        || txt_l.contains("webm")
        || txt_l.contains("3840x2160")
        || txt_l.contains("2560x1440")
        || txt_l.contains("1920x1080")
        || (txt_l.contains("download")
            && (contains_token(&txt_l, "8k")
                || contains_token(&txt_l, "4k")
                || contains_token(&txt_l, "2k")
                || contains_token(&txt_l, "1080p")
                || contains_token(&txt_l, "hd")
                || txt_l.contains("video")
                || txt_l.contains("wallpaper")));
    url_hint
        && (txt_hint
            || contains_token(&url_l, "8k")
            || contains_token(&url_l, "4k")
            || contains_token(&url_l, "hd")
            || contains_token(&url_l, "1080")
            || contains_token(&url_l, "2160"))
}

fn collect_json_ld_videos(val: &serde_json::Value, out: &mut Vec<(String, String)>) {
    match val {
        serde_json::Value::Array(items) => {
            for item in items {
                collect_json_ld_videos(item, out);
            }
        }
        serde_json::Value::Object(map) => {
            let is_video_obj = map.get("@type").is_some_and(|t| match t {
                serde_json::Value::String(s) => s.eq_ignore_ascii_case("VideoObject"),
                serde_json::Value::Array(arr) => arr
                    .iter()
                    .any(|v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("VideoObject"))),
                _ => false,
            });
            if is_video_obj {
                let mut ctx_parts: Vec<String> = Vec::new();
                if let Some(name) = map.get("name").and_then(|v| v.as_str()) {
                    ctx_parts.push(name.to_string());
                }
                if let Some(q) = map.get("videoQuality") {
                    match q {
                        serde_json::Value::String(s) => ctx_parts.push(s.clone()),
                        serde_json::Value::Array(arr) => {
                            for x in arr {
                                if let Some(s) = x.as_str() {
                                    ctx_parts.push(s.to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let w = map
                    .get("width")
                    .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
                let h = map
                    .get("height")
                    .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())));
                if let (Some(w), Some(h)) = (w, h)
                    && w > 0
                    && h > 0
                {
                    ctx_parts.push(format!("{w}x{h}"));
                }
                let ctx = ctx_parts.join(" ");
                for key in ["contentUrl", "downloadUrl", "encodingUrl"] {
                    if let Some(u) = map.get(key).and_then(|v| v.as_str()) {
                        out.push((u.to_string(), ctx.clone()));
                    }
                }
                if let Some(u) = map.get("embedUrl").and_then(|v| v.as_str())
                    && direct_video_extension(u).is_some()
                {
                    out.push((u.to_string(), ctx));
                }
            }
            for child in map.values() {
                collect_json_ld_videos(child, out);
            }
        }
        _ => {}
    }
}

/// Extract quoted direct `.mp4` / `.webm` URLs from inline `<script>` blocks (including JSON-escaped `\/`).
fn extract_inline_script_video_urls(script_body: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let bytes = script_body.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let q = bytes[i];
        if q == b'"' || q == b'\'' {
            let start = i + 1;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == q {
                    break;
                }
                i += 1;
            }
            if i > start
                && i - start <= 512
                && script_body.is_char_boundary(start)
                && script_body.is_char_boundary(i)
            {
                let raw = &script_body[start..i];
                let unescaped = raw.replace("\\/", "/");
                let l = unescaped.to_ascii_lowercase();
                if (l.contains(".mp4") || l.contains(".webm"))
                    && (l.starts_with("https://")
                        || l.starts_with("http://")
                        || l.starts_with("//")
                        || l.starts_with('/'))
                    && !l.contains("paywall")
                    && !l.contains("subscription-modal")
                    && !l.contains("studio-banner")
                    && !unescaped.contains([' ', '\n', '\r', '\t', '<', '>', '{', '}'])
                {
                    urls.push(unescaped);
                }
            }
        }
        i += 1;
    }
    urls
}

/// Pure HTML scanner extracting direct `.mp4`/`.webm` links and download links from `<a href>`,
/// `<source src>`, `<video src>`, `<form action>`, all `data-*` attributes, JSON-LD `VideoObject`,
/// and inline `<script>` configs, resolving relative URLs cleanly.
pub fn extract_html_video_candidates(
    html: &str,
    page_url: &str,
) -> (String, Vec<HtmlVideoCandidate>) {
    let title = extract_html_page_title(html, page_url);
    let lower = html.to_ascii_lowercase();
    let page_host = extract_url_host(page_url)
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut out: Vec<HtmlVideoCandidate> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();

    let mut push_cand =
        |raw_href: &str, context: &str, from_video_tag: bool, allow_indirect: bool, is_primary: bool| {
            let Some(resolved) = resolve_relative_url(page_url, raw_href) else {
                return;
            };
            if is_non_video_asset_url(&resolved) || is_social_share_url(&resolved) {
                return;
            }
            let ext_opt = direct_video_extension(&resolved);
            if ext_opt.is_none()
                && (!allow_indirect || !looks_like_video_download_anchor(&resolved, context))
            {
                return;
            }
            let (tier, is_preview, adv_bytes, tier_explicit, is_over_4k) =
                classify_video_candidate(&resolved, context, from_video_tag);
            let ext = ext_opt.unwrap_or("mp4").to_string();

            if let Some(&idx) = seen.get(&resolved) {
                let existing = &mut out[idx];
                if existing.is_preview && !is_preview {
                    existing.is_preview = false;
                }
                if is_primary {
                    existing.is_primary = true;
                }
                if (tier_explicit && !existing.tier_explicit)
                    || (tier.height() > existing.tier.height() && (tier_explicit || !existing.tier_explicit))
                {
                    existing.tier = tier;
                    existing.tier_explicit = existing.tier_explicit || tier_explicit;
                    existing.is_over_4k = is_over_4k;
                }
                if adv_bytes > existing.advertised_bytes {
                    existing.advertised_bytes = adv_bytes;
                }
                return;
            }
            seen.insert(resolved.clone(), out.len());
            out.push(HtmlVideoCandidate {
                url: resolved,
                tier,
                is_preview,
                is_primary,
                tier_explicit,
                is_over_4k,
                advertised_bytes: adv_bytes,
                content_length: 0,
                extension: ext,
            });
        };

    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while let Some(rel) = lower[i..].find('<') {
        let start = i + rel;
        // Skip HTML comments (`<!-- ... -->`) so commented-out links or `>` inside comments don't confuse scanning.
        if lower[start..].starts_with("<!--") {
            if let Some(c_end) = lower[start + 4..].find("-->") {
                i = start + 4 + c_end + 3;
                continue;
            } else {
                break;
            }
        }
        let Some(end) = find_html_tag_end(html, start) else {
            break;
        };
        let tag_inner = &html[start + 1..end];
        let tag_l = tag_inner.trim_start();
        let tag_name: String = tag_l
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect::<String>()
            .to_ascii_lowercase();

        if tag_name == "script" {
            let attrs = parse_html_attributes(tag_l);
            let is_ld_json = attrs
                .iter()
                .any(|(k, v)| k == "type" && v.to_ascii_lowercase().contains("ld+json"));
            let body_start = end + 1;
            let body_end = lower[body_start..]
                .find("</script")
                .map(|r| body_start + r)
                .unwrap_or(bytes.len());
            let script_body = &html[body_start..body_end];
            if is_ld_json {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(script_body.trim()) {
                    let mut ld_urls = Vec::new();
                    collect_json_ld_videos(&parsed, &mut ld_urls);
                    for (u, ctx) in ld_urls {
                        push_cand(&u, &ctx, false, false, true);
                    }
                }
            } else if !attrs.iter().any(|(k, _)| k == "src") {
                for u in extract_inline_script_video_urls(script_body) {
                    push_cand(&u, "", false, false, false);
                }
            }
            i = body_end;
            continue;
        } else if tag_name == "a" {
            let attrs = parse_html_attributes(tag_l);
            // Capture anchor inner text up to `</a>` (bounded to 1500 bytes, snapped cleanly
            // to a UTF-8 char boundary so multi-byte Arabic/CJK/emoji HTML never panics).
            let mut search_end = (end + 1 + 1500).min(bytes.len());
            while search_end > end + 1 && !lower.is_char_boundary(search_end) {
                search_end -= 1;
            }
            let inner_text = lower[end + 1..search_end]
                .find("</a>")
                .map(|close_rel| strip_html_tags(&html[end + 1..end + 1 + close_rel]))
                .unwrap_or_default();
            let attr_ctx = attrs
                .iter()
                .filter(|(k, v)| {
                    !v.is_empty()
                        && matches!(
                            k.as_str(),
                            "title" | "aria-label" | "download" | "id" | "data-quality" | "data-res"
                        )
                })
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let ctx = format!("{inner_text} {attr_ctx}");

            // Handle moewalls `#moe-download` token attribute cleanly
            let is_moe_dl = (page_host == "moewalls.com" || page_host.ends_with(".moewalls.com"))
                && attrs.iter().any(|(k, v)| k == "id" && v == "moe-download");
            if is_moe_dl
                && let Some((_, token)) = attrs
                    .iter()
                    .find(|(k, v)| k == "data-url" && !v.trim().is_empty())
            {
                let dl_url = format!("https://go.moewalls.com/download.php?video={}", token.trim());
                push_cand(&dl_url, &format!("download wallpaper {ctx}"), false, true, true);
            }

            for (k, v) in &attrs {
                if k == "href" || k.starts_with("data-") {
                    push_cand(v, &ctx, false, true, true);
                }
            }
        } else if tag_name == "source" || tag_name == "video" {
            let attrs = parse_html_attributes(tag_l);
            let is_image_source = attrs.iter().any(|(k, v)| {
                k == "srcset" || (k == "type" && v.to_ascii_lowercase().starts_with("image/"))
            });
            if !is_image_source {
                let ctx = attrs
                    .iter()
                    .filter(|(k, _)| matches!(k.as_str(), "label" | "title" | "data-quality" | "res"))
                    .map(|(_, v)| v.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                for (k, v) in &attrs {
                    if k == "src" || k.starts_with("data-") {
                        push_cand(v, &ctx, true, false, false);
                    }
                }
            }
        } else if tag_name == "form" {
            let attrs = parse_html_attributes(tag_l);
            let is_post = attrs
                .iter()
                .any(|(k, v)| k == "method" && v.eq_ignore_ascii_case("post"));
            if !is_post
                && let Some((_, action)) = attrs.iter().find(|(k, _)| k == "action")
            {
                let ctx = attrs
                    .iter()
                    .filter(|(k, _)| matches!(k.as_str(), "title" | "aria-label" | "id" | "class"))
                    .map(|(_, v)| v.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                push_cand(action, &ctx, false, true, true);
            }
        } else if !tag_name.is_empty() && !tag_name.starts_with('/') {
            let attrs = parse_html_attributes(tag_l);
            let ctx = attrs
                .iter()
                .filter(|(k, v)| {
                    !v.is_empty()
                        && matches!(
                            k.as_str(),
                            "title" | "aria-label" | "data-quality" | "data-res" | "data-wallpaper-title"
                        )
                })
                .map(|(_, v)| v.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            for (k, v) in &attrs {
                if k.starts_with("data-") {
                    push_cand(v, &ctx, false, false, true);
                }
            }
        }

        i = end + 1;
    }

    // Sort non-previews first, primary anchors/JSON-LD before inline scripts, highest res first
    out.sort_by(|a, b| {
        a.is_preview
            .cmp(&b.is_preview)
            .then_with(|| b.is_primary.cmp(&a.is_primary))
            .then_with(|| b.tier.height().cmp(&a.tier.height()))
            .then_with(|| a.is_over_4k.cmp(&b.is_over_4k))
            .then_with(|| {
                b.content_length
                    .max(b.advertised_bytes)
                    .cmp(&a.content_length.max(a.advertised_bytes))
            })
    });

    (title, out)
}

/// Collapse verified candidates into one best `DirectWebStream` per `QualityTier`, preferring
/// full HD/2K/4K downloads over low-res `<video>` previews, preferring true 4K over 8K for
/// reliable hardware decoding, and picking the highest-bitrate master per tier.
pub fn rank_html_video_candidates(
    candidates: Vec<HtmlVideoCandidate>,
    page_url: &str,
) -> HashMap<QualityTier, DirectWebStream> {
    let has_non_preview_hd = candidates
        .iter()
        .any(|c| !c.is_preview && c.tier.height() >= 720);

    let mut by_tier: HashMap<QualityTier, (DirectWebStream, bool, bool)> = HashMap::new();
    for cand in candidates {
        if has_non_preview_hd && cand.is_preview && cand.tier == QualityTier::P480 {
            continue;
        }
        let cand_size = if cand.content_length > 0 {
            cand.content_length
        } else {
            cand.advertised_bytes
        };
        let replace = match by_tier.get(&cand.tier) {
            None => true,
            Some((cur, cur_over_4k, cur_primary)) => {
                if cur.is_preview != cand.is_preview {
                    cur.is_preview && !cand.is_preview
                } else if *cur_primary != cand.is_primary {
                    // Explicit download anchors & JSON-LD VideoObject always beat incidental inline-script URLs
                    cand.is_primary && !*cur_primary
                } else if *cur_over_4k != cand.is_over_4k {
                    // Prefer genuine 4K (3840x2160) over 8K inside the 4K tier for 100% HW decode compatibility
                    *cur_over_4k && !cand.is_over_4k
                } else {
                    cand_size > cur.content_length
                }
            }
        };
        if replace {
            by_tier.insert(
                cand.tier,
                (
                    DirectWebStream {
                        url: cand.url,
                        referer: page_url.to_string(),
                        tier: cand.tier,
                        content_length: cand_size,
                        is_preview: cand.is_preview,
                        extension: cand.extension,
                    },
                    cand.is_over_4k,
                    cand.is_primary,
                ),
            );
        }
    }
    by_tier.into_iter().map(|(k, (v, _, _))| (k, v)).collect()
}

/// Parse exact video track pixel dimensions `(width, height)` from an MP4 ISO BMFF byte slice
/// by walking `moov -> trak -> tkhd` boxes safely (supporting both v0 and v1 `tkhd` headers and
/// truncated Range chunks).
pub fn parse_mp4_dimensions_from_bytes(data: &[u8]) -> Option<(u32, u32)> {
    fn walk_boxes(slice: &[u8], depth: u8, best: &mut Option<(u32, u32)>) {
        if depth > 6 {
            return;
        }
        let mut pos = 0usize;
        while pos + 8 <= slice.len() {
            let size32 = u32::from_be_bytes([
                slice[pos],
                slice[pos + 1],
                slice[pos + 2],
                slice[pos + 3],
            ]);
            let fourcc = &slice[pos + 4..pos + 8];
            let (header_len, box_len) = if size32 == 1 {
                if pos + 16 > slice.len() {
                    break;
                }
                let size64 = u64::from_be_bytes([
                    slice[pos + 8],
                    slice[pos + 9],
                    slice[pos + 10],
                    slice[pos + 11],
                    slice[pos + 12],
                    slice[pos + 13],
                    slice[pos + 14],
                    slice[pos + 15],
                ]);
                let bl = usize::try_from(size64).unwrap_or(slice.len().saturating_sub(pos));
                (16usize, bl)
            } else if size32 == 0 {
                (8usize, slice.len() - pos)
            } else {
                (8usize, size32 as usize)
            };
            if box_len < header_len {
                break;
            }
            let end = pos.saturating_add(box_len).min(slice.len());
            let payload = &slice[pos + header_len..end];

            if fourcc == b"moov" || fourcc == b"trak" {
                walk_boxes(payload, depth + 1, best);
            } else if fourcc == b"tkhd" && !payload.is_empty() {
                let version = payload[0];
                let w_off = if version == 1 { 88 } else { 76 };
                if payload.len() >= w_off + 8 {
                    let w_fp = u32::from_be_bytes([
                        payload[w_off],
                        payload[w_off + 1],
                        payload[w_off + 2],
                        payload[w_off + 3],
                    ]);
                    let h_fp = u32::from_be_bytes([
                        payload[w_off + 4],
                        payload[w_off + 5],
                        payload[w_off + 6],
                        payload[w_off + 7],
                    ]);
                    let w = w_fp >> 16;
                    let h = h_fp >> 16;
                    if (160..=16384).contains(&w) && (120..=16384).contains(&h) {
                        let area = u64::from(w) * u64::from(h);
                        let cur_area = best.map_or(0, |(bw, bh)| u64::from(bw) * u64::from(bh));
                        if area > cur_area {
                            *best = Some((w, h));
                        }
                    }
                }
            }

            if pos.saturating_add(box_len) <= pos || pos.saturating_add(box_len) > slice.len() {
                break;
            }
            pos += box_len;
        }
    }

    let mut best = None;
    walk_boxes(data, 0, &mut best);
    if best.is_some() {
        return best;
    }

    // Fallback for tail Range slices starting mid-`mdat`: scan for a `moov` box header directly.
    for idx in 4..data.len().saturating_sub(4) {
        if &data[idx..idx + 4] == b"moov" {
            let declared = u32::from_be_bytes([
                data[idx - 4],
                data[idx - 3],
                data[idx - 2],
                data[idx - 1],
            ]);
            if (32..=64 * 1024 * 1024).contains(&declared) {
                walk_boxes(&data[idx - 4..], 0, &mut best);
                if best.is_some() {
                    return best;
                }
            }
        }
    }
    None
}

fn sniff_remote_mp4_dimensions(
    agent: &ureq::Agent,
    url: &str,
    referer: &str,
    content_length: u64,
) -> Option<(u32, u32)> {
    let fetch_range = |range_header: &str| -> Option<Vec<u8>> {
        let mut resp = agent
            .get(url)
            .header("User-Agent", BROWSER_USER_AGENT)
            .header("Referer", referer)
            .header("Range", range_header)
            .media_call("url-import", VIDEO_ACCEPT)
            .ok()?;
        let mut buf = Vec::with_capacity(65_536);
        let _ = resp
            .body_mut()
            .as_reader()
            .take(131_072)
            .read_to_end(&mut buf);
        if buf.len() >= 32 { Some(buf) } else { None }
    };

    if let Some(head_bytes) = fetch_range("bytes=0-65535")
        && let Some(dims) = parse_mp4_dimensions_from_bytes(&head_bytes)
    {
        return Some(dims);
    }

    if content_length > 65_536 {
        let tail_start = content_length.saturating_sub(131_072);
        let tail_end = content_length - 1;
        if let Some(tail_bytes) = fetch_range(&format!("bytes={tail_start}-{tail_end}"))
            && let Some(dims) = parse_mp4_dimensions_from_bytes(&tail_bytes)
        {
            return Some(dims);
        }
    }
    None
}

fn tier_from_pixel_dimensions(w: u32, h: u32) -> (QualityTier, bool, bool) {
    let short_side = w.min(h);
    if short_side >= 4000 {
        (QualityTier::P2160, false, true)
    } else if short_side >= 2000 {
        (QualityTier::P2160, false, false)
    } else if short_side >= 1350 {
        (QualityTier::P1440, false, false)
    } else if short_side >= 1000 {
        (QualityTier::P1080, false, false)
    } else if short_side >= 700 {
        (QualityTier::P720, false, false)
    } else {
        (QualityTier::P480, true, false)
    }
}

fn build_web_probe_agent(timeout_secs: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    crate::engine::egress::agent(ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(timeout_secs.min(8))))
        .timeout_recv_response(Some(Duration::from_secs(timeout_secs)))
        .timeout_recv_body(Some(Duration::from_secs(timeout_secs)))
        .proxy(None)
        .timeout_resolve(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(300)))
        .build(), false)
}

fn extract_stream_response_headers(resp: &ureq::http::Response<ureq::Body>) -> (String, String, u64, bool) {
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let cd = resp
        .headers()
        .get("content-disposition")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut cl = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    if let Some(cr) = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        && let Some((_, total_s)) = cr.rsplit_once('/')
        && let Ok(total_n) = total_s.trim().parse::<u64>()
        && total_n > cl
    {
        cl = total_n;
    }
    let is_video = ct.starts_with("video/")
        || ct.contains("octet-stream")
        || cd.contains(".mp4")
        || cd.contains(".webm")
        || cd.contains(".mov")
        || cd.contains(".mkv");
    (ct, cd, cl, is_video)
}

fn verify_candidate_stream_head(
    agent: &ureq::Agent,
    cand: &mut HtmlVideoCandidate,
    referer: &str,
) -> bool {
    let range_fallback = || {
        agent
            .get(&cand.url)
            .header("User-Agent", BROWSER_USER_AGENT)
            .header("Referer", referer)
            .header("Range", "bytes=0-0")
            .media_call("url-import", VIDEO_ACCEPT)
            .ok()
    };

    let (ct, cd, cl, is_video) = match agent
        .head(&cand.url)
        .header("User-Agent", BROWSER_USER_AGENT)
        .header("Referer", referer)
        .media_call("url-import", VIDEO_ACCEPT)
    {
        Ok(r) => {
            let parsed = extract_stream_response_headers(&r);
            if parsed.3 {
                parsed
            } else {
                // Download handlers (e.g. WordPress Download Monitor `/download/<id>/`) often
                // reply `200 OK text/html` to HEAD while serving `206 video/mp4` to Range GET!
                match range_fallback() {
                    Some(r2) => extract_stream_response_headers(&r2),
                    None => return false,
                }
            }
        }
        Err(ureq::Error::StatusCode(400 | 403 | 404 | 405 | 501)) => match range_fallback() {
            Some(r2) => extract_stream_response_headers(&r2),
            None => return false,
        },
        Err(_) => return false,
    };

    if !is_video {
        return false;
    }
    if cl > 0 && cl < 32 * 1024 {
        return false;
    }
    if cl > 0 {
        cand.content_length = cl;
    }
    // Upgrade tier classification if Content-Disposition reveals explicit dimensions/tags.
    if !cd.is_empty() {
        let (cd_tier, cd_preview, _, cd_explicit, cd_over_4k) =
            classify_video_candidate(&cand.url, &cd, false);
        if cd_explicit && (!cand.tier_explicit || cd_tier.height() > cand.tier.height()) {
            cand.tier = cd_tier;
            cand.tier_explicit = true;
            cand.is_over_4k = cd_over_4k;
        }
        if !cd_preview && cd_tier.height() >= 720 {
            cand.is_preview = false;
        }
    }
    if ct.contains("webm") || cd.contains(".webm") {
        cand.extension = "webm".to_string();
    } else if ct.contains("quicktime") || cd.contains(".mov") {
        cand.extension = "mov".to_string();
    } else if ct.contains("matroska") || cd.contains(".mkv") {
        cand.extension = "mkv".to_string();
    }

    // For verified MP4 files whose tier was not explicitly stated in URL/HTML/Content-Disposition
    // (e.g. numeric IDs like `/files/1769503652.mp4` or download.php masters), sniff exact pixel
    // dimensions from the MP4 `moov -> tkhd` box via a tiny 64 KB Range request.
    if cand.extension == "mp4"
        && !cand.tier_explicit
        && !cand.is_preview
        && let Some((w, h)) = sniff_remote_mp4_dimensions(agent, &cand.url, referer, cand.content_length)
    {
        let (real_tier, real_preview, real_over_4k) = tier_from_pixel_dimensions(w, h);
        cand.tier = real_tier;
        cand.is_preview = real_preview;
        cand.tier_explicit = true;
        cand.is_over_4k = real_over_4k;
    }

    true
}

fn build_probe_info_from_direct_streams(
    page_url: &str,
    title: String,
    streams: HashMap<QualityTier, DirectWebStream>,
) -> Option<VideoProbeInfo> {
    if streams.is_empty() {
        return None;
    }
    let mut tiers = [TierAvailability::unavailable(QualityTier::P480); 5];
    for (idx, tier) in QualityTier::ALL.iter().copied().enumerate() {
        let len = streams.get(&tier).map(|s| s.content_length).unwrap_or(0);
        let avail = streams.contains_key(&tier);
        tiers[idx] = TierAvailability {
            tier,
            available: avail,
            has_60fps: avail,
            size_30fps_bytes: len,
            size_30fps_estimated: false,
            size_60fps_bytes: len,
            size_60fps_estimated: false,
        };
    }
    // Default to the highest discovered resolution (4K > 2K > 1080p > 720p > 480p)
    let default_tier = QualityTier::ALL
        .iter()
        .rev()
        .copied()
        .find(|t| streams.contains_key(t))?;

    Some(VideoProbeInfo {
        url: page_url.to_string(),
        title,
        tiers,
        default_tier,
        default_fps: 60,
        duration_secs: None,
        steam_workshop: None,
        direct_streams: streams,
        yt_streams: HashMap::new(),
    })
}

/// Fetch a generic webpage URL and extract verified direct 4K / 2K / 1080p video streams.
pub fn probe_html_webpage_videos(
    page_url: &str,
    cancel: &AtomicBool,
) -> Result<Option<VideoProbeInfo>> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

    // Case A: URL directly ends with `.mp4`/`.webm`/`.mov`/`.mkv` — verify via fast HEAD
    if let Some(ext) = direct_video_extension(page_url) {
        let agent = build_web_probe_agent(8);
        let origin_ref = origin_referer_for_url(page_url).unwrap_or_else(|| page_url.to_string());
        let (tier, is_preview, adv, tier_explicit, is_over_4k) =
            classify_video_candidate(page_url, "", false);
        let mut cand = HtmlVideoCandidate {
            url: page_url.to_string(),
            tier,
            is_preview,
            is_primary: true,
            tier_explicit,
            is_over_4k,
            advertised_bytes: adv,
            content_length: 0,
            extension: ext.to_string(),
        };
        if verify_candidate_stream_head(&agent, &mut cand, &origin_ref) {
            let title = extract_html_page_title("", page_url);
            let ranked = rank_html_video_candidates(vec![cand], &origin_ref);
            return Ok(build_probe_info_from_direct_streams(page_url, title, ranked));
        }
        return Ok(None);
    }

    // Case B: Fetch HTML webpage (capped to 2 MB read)
    let agent = build_web_probe_agent(10);
    let mut page_req = agent
        .get(page_url)
        .header("User-Agent", BROWSER_USER_AGENT)
        .header("Accept-Language", "en-US,en;q=0.9");
    if let Some(origin_ref) = origin_referer_for_url(page_url) {
        page_req = page_req.header("Referer", &origin_ref);
    }
    let mut resp = page_req.media_call("url-import", HTML_ACCEPT)?;

    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    // Direct video response even without `.mp4` extension in URL
    if ct.starts_with("video/") {
        let cl = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let ext = if ct.contains("webm") { "webm" } else { "mp4" };
        let (tier, is_preview, adv, tier_explicit, is_over_4k) =
            classify_video_candidate(page_url, "", false);
        let mut cand = HtmlVideoCandidate {
            url: page_url.to_string(),
            tier,
            is_preview,
            is_primary: true,
            tier_explicit,
            is_over_4k,
            advertised_bytes: adv,
            content_length: cl,
            extension: ext.to_string(),
        };
        drop(resp);
        if cand.extension == "mp4"
            && !cand.tier_explicit
            && let Some((w, h)) = sniff_remote_mp4_dimensions(&agent, page_url, page_url, cand.content_length)
        {
            let (real_tier, real_preview, real_over_4k) = tier_from_pixel_dimensions(w, h);
            cand.tier = real_tier;
            cand.is_preview = real_preview;
            cand.tier_explicit = true;
            cand.is_over_4k = real_over_4k;
        }
        let title = extract_html_page_title("", page_url);
        let ranked = rank_html_video_candidates(vec![cand], page_url);
        return Ok(build_probe_info_from_direct_streams(page_url, title, ranked));
    }

    if !ct.contains("text/html") && !ct.contains("xhtml") {
        return Ok(None);
    }

    let mut html_buf = Vec::new();
    resp.body_mut()
        .as_reader()
        .take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut html_buf)?;
    if html_buf.len() > 2 * 1024 * 1024 {
        bail!("Wallpaper page exceeded 2 MB");
    }
    let html = String::from_utf8_lossy(&html_buf);

    let (title, candidates) = extract_html_video_candidates(&html, page_url);
    if candidates.is_empty() {
        return Ok(None);
    }

    // Run fast parallel HEAD Content-Length probes (5s timeout) so every discovered tier
    // reports its exact byte size immediately during `Inspect Link`.
    let candidates_batch: Vec<HtmlVideoCandidate> = candidates.into_iter().take(10).collect();
    let verified: Vec<HtmlVideoCandidate> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(candidates_batch.len());
        for mut cand in candidates_batch {
            handles.push(scope.spawn(move || -> Option<HtmlVideoCandidate> {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let head_agent = build_web_probe_agent(5);
                if verify_candidate_stream_head(&head_agent, &mut cand, page_url) {
                    Some(cand)
                } else {
                    None
                }
            }));
        }
        handles
            .into_iter()
            .filter_map(|h| h.join().ok().flatten())
            .collect()
    });
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

    if verified.is_empty() {
        return Ok(None);
    }

    let ranked = rank_html_video_candidates(verified, page_url);
    log::info!("Extracted {} verified direct video tiers", ranked.len());
    Ok(build_probe_info_from_direct_streams(page_url, title, ranked))
}

/// Download a verified direct HTTP `.mp4`/`.webm` stream extracted from a webpage URL using
/// our 8-connection Range accelerator, optional `speed_limit_kbps` cap, `< 1s` cancel latency,
/// and Media Foundation ground-truth verification.
#[allow(clippy::too_many_arguments)]
pub fn download_direct_web_stream<F>(
    stream: &DirectWebStream,
    out_dir: &Path,
    custom_name: Option<&str>,
    selected_tier: QualityTier,
    max_download_size_mb: Option<u64>,
    speed_limit_kbps: u64,
    cancel: Arc<AtomicBool>,
    mut on_update: F,
) -> Result<()>
where
    F: FnMut(DownloadUpdate),
{
    let max_bytes = max_download_size_mb
        .filter(|&m| m > 0)
        .map(|m| m.saturating_mul(1024 * 1024));
    if let Some(limit_bytes) = max_bytes
        && stream.content_length > limit_bytes
    {
        let limit_mb = limit_bytes / (1024 * 1024);
        bail!(
            "This video ({}) exceeds your Max Download Size limit ({limit_mb} MB). Increase or remove the limit in Settings.",
            format_bytes_human(stream.content_length)
        );
    }

    std::fs::create_dir_all(out_dir)?;
    crate::config::check_destination_writable_and_space(out_dir, 64 * 1024 * 1024)?;

    let title = custom_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize_video_title)
        .unwrap_or_else(|| "Imported Video".to_string());
    let staging = new_download_folder(out_dir)?;
    let (part_path, final_path) = staging.stream_paths(&title, &stream.extension);

    on_update(DownloadUpdate::Progress {
        fraction: 0.0,
        message: format!("Downloading {} stream...", selected_tier.label()),
    });

    let headers = browser_media_headers(&stream.url, Some(&stream.referer));
    let opts = AccelDownloadOptions {
        wallpaper_id: "url-import",
        url: &stream.url,
        dest_part: &part_path,
        headers: &headers,
        known_total_bytes: stream.content_length,
        max_bytes,
        speed_limit_kbps,
        progress_prefix: Some(selected_tier.label()),
    };
    if !download_url_accelerated(&opts, &cancel, &mut on_update)? {
        on_update(DownloadUpdate::Cancelled);
        return Ok(());
    }

    std::fs::rename(&part_path, &final_path)?;

    on_update(DownloadUpdate::Status(
        "Verifying video playback...".to_string(),
    ));
    let mut path = final_path;
    let specs = match probe_video_specs(&path.to_string_lossy()) {
        Ok(s) => s,
        Err(dec_err) => {
            log::warn!(
                "Direct webpage video '{}' failed initial decode: {dec_err}",
                path.display()
            );
            if cancel.load(Ordering::Relaxed) {
                let _ = std::fs::remove_file(&path);
                on_update(DownloadUpdate::Cancelled);
                return Ok(());
            }
            if find_ffmpeg_on_path().is_some()
                && let Some(fixed) = try_remux_or_transcode_with_ffmpeg(&path, &cancel)
            {
                if let Ok(s) = probe_video_specs(&fixed.to_string_lossy()) {
                    let _ = std::fs::remove_file(&path);
                    path = fixed;
                    s
                } else {
                    let _ = std::fs::remove_file(&fixed);
                    let _ = std::fs::remove_file(&path);
                    bail!(
                        "This video could not be played on this PC. Try a different quality or video."
                    );
                }
            } else {
                let _ = std::fs::remove_file(&path);
                if cancel.load(Ordering::Relaxed) {
                    on_update(DownloadUpdate::Cancelled);
                    return Ok(());
                }
                bail!(
                    "This video could not be played on this PC. Try a different quality or video."
                );
            }
        }
    };
    if cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(&path);
        on_update(DownloadUpdate::Cancelled);
        return Ok(());
    }

    log::info!(
        "Verified direct webpage video '{}': {} via {}",
        path.display(),
        specs.formatted_badge_with_size(),
        specs.decoder_desc
    );

    on_update(DownloadUpdate::Status("Applying wallpaper...".to_string()));
    on_update(DownloadUpdate::Completed(DownloadedVideo {
        title,
        path: publish_video(&path, out_dir)?,
        quality_label: specs.formatted_badge(),
        source_label: "Imported from Video URL".to_string(),
        kind: CustomWallpaperKind::YouTubeVideo,
    }));
    Ok(())
}

fn is_partial_download_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".part")
        || lower.ends_with(".ytdl")
        || lower.ends_with(".tmp")
        || lower.contains(".part-frag")
        || lower.contains(".part.")
    {
        return true;
    }
    // Catch intermediate yt-dlp format temp files like `clip.f315.webm` / `clip.f299.mp4`
    for ext in [".mp4", ".webm", ".mkv", ".m4a"] {
        if let Some(stem) = lower.strip_suffix(ext)
            && let Some((_, tail)) = stem.rsplit_once(".f")
            && !tail.is_empty()
            && tail.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn cleanup_partial_downloads(dir: &Path, since: SystemTime) {
    let cutoff = since
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(since);
    let mut targets = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let is_partial = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_partial_download_filename);
            if is_partial
                && let Ok(meta) = entry.metadata()
                && meta.is_file()
                && let Ok(modified) = meta.modified()
                && modified >= cutoff
            {
                targets.push(path);
            }
        }
    }
    for path in targets {
        for attempt in 0..4u32 {
            if std::fs::remove_file(&path).is_ok() || !path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(40 * (attempt as u64 + 1)));
        }
    }
}

fn find_newest_video(dir: &Path, since: SystemTime) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_video = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                e.eq_ignore_ascii_case("mp4")
                    || e.eq_ignore_ascii_case("webm")
                    || e.eq_ignore_ascii_case("mkv")
            });
        if is_video
            && let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
            && modified
                >= since
                    .checked_sub(Duration::from_secs(5))
                    .unwrap_or(since)
            && best.as_ref().is_none_or(|(t, _)| modified > *t)
        {
            best = Some((modified, path));
        }
    }
    best.map(|(_, p)| p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_mismatch_never_returns_a_runnable_backend() {
        // This fixture passes the existing size and PE checks, but differs from the pin.
        let dir = std::env::temp_dir().join(format!("ow-pin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("download.part");
        let dest = dir.join("yt-dlp.exe");
        let mut bytes = vec![0_u8; MIN_LOCAL_BIN_BYTES as usize + 1];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60..64].copy_from_slice(&128_u32.to_le_bytes());
        bytes[128..132].copy_from_slice(b"PE\0\0");
        std::fs::write(&part, bytes).unwrap();
        crate::engine::updater::validate_windows_pe_binary(&part, MIN_LOCAL_BIN_BYTES).unwrap();
        std::fs::write(&dest, b"previous cache").unwrap();
        let err = install_backend(BackendPartGuard(part.clone()), &dest).err().unwrap();
        assert!(err.to_string().contains("SHA-256 mismatch"));
        assert!(!part.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"previous cache");
        std::fs::remove_file(&dest).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn managed_engine_pin_accepts_official_fixture_when_supplied() {
        if let Some(path) = std::env::var_os("OURWALLPAPER_PIN_FIXTURE") {
            let backend = verified_backend(Path::new(&path)).unwrap();
            assert!(backend._verified.is_some());
            assert!(std::fs::OpenOptions::new().write(true).open(&*backend).is_err());
        }
    }

    #[test]
    fn validates_video_urls_cleanly() {
        assert!(validate_video_url("https://www.youtube.com/watch?v=7fmW9faGDDI").is_ok());
        assert!(validate_video_url("https://youtu.be/7fmW9faGDDI").is_ok());
        assert!(validate_video_url("https://x.com/user/status/123456789").is_ok());
        assert!(validate_video_url("https://www.instagram.com/reel/CxYZ123/").is_ok());
        assert!(validate_video_url("https://www.tiktok.com/@creator/video/987654321").is_ok());
        assert!(validate_video_url("https://www.reddit.com/r/wallpaper/comments/abc/title").is_ok());
        assert_eq!(detect_source_platform("https://x.com/foo/status/1"), "X");
        assert_eq!(
            detect_source_platform("https://www.instagram.com/reel/abc"),
            "Instagram"
        );
        assert_eq!(
            detect_source_platform("https://www.tiktok.com/@a/video/1"),
            "TikTok"
        );
        assert!(validate_video_url("").is_err());
        assert!(validate_video_url("not-a-url").is_err());
        assert!(validate_video_url("https://youtube.com/watch?v=abc def").is_err());
    }

    #[test]
    fn builds_dynamic_format_selectors_for_hd_vertical_and_4k() {
        let f1080 = build_format_selector(1080, 60);
        assert!(f1080.contains("bestvideo[height>=900][height<=1080][fps<=61][protocol=https]"));
        assert!(f1080.contains("bestvideo[width>=1800][height<=1080][fps<=61][protocol=https]"));
        assert!(f1080.contains("best[ext=mp4]/best"));

        let f4k = build_format_selector(2160, 60);
        assert!(f4k.contains("bestvideo[height>=1800][height<=2160][fps<=61][vcodec^=vp9][protocol=https]"));
        assert!(f4k.contains("bestvideo[width>=3600][height<=2160][fps<=61][vcodec^=vp9][protocol=https]"));
        assert!(f4k.contains("bestvideo[width>=3600][height<=2160][fps<=61][protocol=https]"));
    }

    #[test]
    fn classifies_cinemascope_ultrawide_and_vertical_4k_2k_tiers_accurately() {
        // Real YouTube 4K & 2K cinemascope / ultrawide uploads (e.g. Thv-D1eMBsI 3780x1574, 2.39:1 3840x1608)
        assert_eq!(classify_video_tier(3840, 2160), Some(QualityTier::P2160));
        assert_eq!(classify_video_tier(3780, 1574), Some(QualityTier::P2160));
        assert_eq!(classify_video_tier(3840, 1608), Some(QualityTier::P2160));
        assert_eq!(classify_video_tier(2560, 1440), Some(QualityTier::P1440));
        assert_eq!(classify_video_tier(2560, 1066), Some(QualityTier::P1440));
        assert_eq!(classify_video_tier(2560, 1080), Some(QualityTier::P1440));
        assert_eq!(classify_video_tier(1920, 1080), Some(QualityTier::P1080));
        assert_eq!(classify_video_tier(1920, 800), Some(QualityTier::P1080));
        assert_eq!(classify_video_tier(1280, 720), Some(QualityTier::P720));
        assert_eq!(classify_video_tier(854, 480), Some(QualityTier::P480));
        // Vertical 9:16 Reels / Shorts / TikTok
        assert_eq!(classify_video_tier(1080, 1920), Some(QualityTier::P1080));
        assert_eq!(classify_video_tier(2160, 3840), Some(QualityTier::P2160));
    }

    #[test]
    fn ranks_highest_real_bitrate_vp9_and_av1_across_all_tiers_and_avoids_inflated_m3u8() {
        // Real-world wODFuP0rx-U + cinemascope matrix: VP9/AV1 4K & 2K must unlock, direct HTTPS
        // highest real VBR must defeat inflated HLS m3u8 & blurry low-bitrate streams, and
        // high-bitrate 1080p VP9 must beat low-bitrate 760 kbps H.264!
        let sample = r#"{
            "id": "wODFuP0rx-U",
            "title": "Amazing Shots of MINDHUNTER",
            "duration": 224,
            "formats": [
                {"format_id": "137", "vcodec": "avc1.640028", "acodec": "none", "ext": "mp4", "protocol": "https", "width": 1920, "height": 1080, "fps": 24, "vbr": 761.8, "filesize": 21301855, "url": "https://rr1.googlevideo.com/137"},
                {"format_id": "248", "vcodec": "vp9", "acodec": "none", "ext": "webm", "protocol": "https", "width": 1920, "height": 1080, "fps": 24, "vbr": 4200.0, "filesize": 117600000, "url": "https://rr1.googlevideo.com/248"},
                {"format_id": "271", "vcodec": "vp9", "acodec": "none", "ext": "webm", "protocol": "https", "width": 2560, "height": 1080, "fps": 24, "vbr": 2983.0, "filesize": 37397867, "url": "https://rr1.googlevideo.com/271"},
                {"format_id": "400", "vcodec": "av01.0.12M.08", "acodec": "none", "ext": "mp4", "protocol": "https", "width": 2560, "height": 1080, "fps": 24, "vbr": 640.0, "filesize": 17884857, "url": "https://rr1.googlevideo.com/400"},
                {"format_id": "625", "vcodec": "vp09.00.50.08", "acodec": "none", "ext": "mp4", "protocol": "m3u8_native", "width": 3840, "height": 1608, "fps": 24, "vbr": 22566.0, "url": "https://manifest.googlevideo.com/625.m3u8"},
                {"format_id": "313", "vcodec": "vp9", "acodec": "none", "ext": "webm", "protocol": "https", "width": 3840, "height": 1608, "fps": 24, "vbr": 4273.9, "filesize": 119499185, "url": "https://rr1.googlevideo.com/313"},
                {"format_id": "401", "vcodec": "av01.0.12M.08", "acodec": "none", "ext": "mp4", "protocol": "https", "width": 3840, "height": 1608, "fps": 24, "vbr": 1243.5, "filesize": 34768252, "url": "https://rr1.googlevideo.com/401"}
            ]
        }"#;
        let info = parse_video_metadata_json("https://www.youtube.com/watch?v=wODFuP0rx-U", sample)
            .expect("parse real YouTube JSON");
        assert!(info.tier_info(QualityTier::P2160).available, "4K cinemascope must unlock");
        assert!(info.tier_info(QualityTier::P1440).available, "2K ultrawide must unlock");

        // 4K must pick direct HTTPS VP9 `313` (119.5 MB, 4274k) over AV1 `401` (34.8 MB) and HLS `625`
        let st4k = info
            .resolved_yt_stream_for(QualityTier::P2160, 30)
            .expect("resolved 4K stream");
        assert_eq!(st4k.format_id, "313");
        assert_eq!(st4k.filesize, 119_499_185);
        assert!(st4k.is_direct_range_eligible);
        assert!(st4k.bitrate_kbps >= 4200);

        // 2K must pick VP9 `271` (2983k) over lower-bitrate AV1 `400` (640k)
        let st2k = info
            .resolved_yt_stream_for(QualityTier::P1440, 30)
            .expect("resolved 2K stream");
        assert_eq!(st2k.format_id, "271");

        // 1080p must pick crisp 4200k VP9 `248` over blurry 762k H.264 `137`!
        let st1080 = info
            .resolved_yt_stream_for(QualityTier::P1080, 30)
            .expect("resolved 1080p stream");
        assert_eq!(st1080.format_id, "248");
        assert_eq!(st1080.filesize, 117_600_000);

        // AV1-only 4K video must still unlock 4K cleanly
        let av1_only = r#"{
            "id": "av1only4k",
            "title": "AV1 Only 4K Cinema",
            "duration": 60,
            "formats": [
                {"format_id": "401", "vcodec": "av01.0.12M.08", "acodec": "none", "ext": "mp4", "protocol": "https", "width": 3780, "height": 1574, "fps": 60, "vbr": 8500.0, "filesize": 63750000, "url": "https://rr1.googlevideo.com/av1_4k"}
            ]
        }"#;
        let info_av1 = parse_video_metadata_json("https://www.youtube.com/watch?v=av1only4k", av1_only)
            .expect("parse AV1-only 4K");
        assert!(info_av1.tier_info(QualityTier::P2160).available);
        assert!(info_av1.tier_info(QualityTier::P2160).has_60fps);
        assert_eq!(
            info_av1
                .resolved_yt_stream_for(QualityTier::P2160, 60)
                .unwrap()
                .format_id,
            "401"
        );
    }

    #[test]
    fn simultaneous_direct_streams_publish_distinct_verified_files() {
        let library = new_download_folder(&std::env::temp_dir()).unwrap();
        let workers: Vec<_> = (1..=4u8).map(|id| {
            let root = library.0.clone();
            std::thread::spawn(move || {
                let staging = new_download_folder(&root).unwrap();
                let (part, file) = staging.stream_paths("نجم 🌌", "");
                std::fs::write(&part, [id]).unwrap();
                std::fs::rename(part, &file).unwrap();
                publish_video(&file, &root).unwrap()
            })
        }).collect();
        let paths: Vec<_> = workers.into_iter().map(|t| t.join().unwrap()).collect();
        for (id, path) in (1..=4u8).zip(paths) {
            assert_eq!(std::fs::read(path).unwrap(), [id]);
        }
    }

    #[test]
    fn parallel_downloads_cannot_clean_or_replace_each_other() {
        let library = new_download_folder(&std::env::temp_dir()).unwrap();
        let first = new_download_folder(&library.0).unwrap();
        let second = new_download_folder(&library.0).unwrap();
        let pending = second.0.join("video.mp4.part");
        std::fs::write(&pending, b"pending").unwrap();
        cleanup_partial_downloads(&first.0, SystemTime::now());
        assert!(pending.exists());
        let original = library.0.join("video.mp4");
        let incoming = first.0.join("video.mp4");
        std::fs::write(&original, b"old").unwrap();
        std::fs::write(&incoming, b"new").unwrap();
        let saved = publish_video(&incoming, &library.0).unwrap();
        assert_eq!(std::fs::read(original).unwrap(), b"old");
        assert_eq!(std::fs::read(saved).unwrap(), b"new");
    }

    #[test]
    fn parses_download_progress_with_mb_speed_eta_and_no_jargon() {
        let line = "[download]   8.0% of  102.90MiB at   14.20MiB/s ETA 00:06";
        let (frac, msg) = parse_download_progress(line).expect("should parse progress");
        assert!((frac - 0.08).abs() < 0.001);
        assert!(msg.starts_with("Downloading: "));
        assert!(msg.contains("MB / "));
        assert!(msg.contains("(8%)"));
        assert!(msg.contains("MB/s"));
        assert!(msg.contains("6s left"));
        assert!(!msg.to_lowercase().contains("yt-dlp"));

        let approx = "[download]  50.0% of ~ 60.00MB at 5.00MB/s ETA 01:25";
        let (frac2, msg2) = parse_download_progress(approx).expect("should parse approx size");
        assert!((frac2 - 0.5).abs() < 0.001);
        assert_eq!(
            msg2,
            "Downloading: 30.0 MB / 60.0 MB (50%)  ·  5.0 MB/s  ·  1m 25s left"
        );

        let args = build_download_args_with_options(
            "https://www.youtube.com/watch?v=k0VArOdAFOs",
            Path::new("."),
            "best",
            None,
            25_600,
            Some(ClipRange {
                start_secs: 0,
                end_secs: 30,
            }),
        );
        assert!(args.windows(2).any(|w| w == ["--concurrent-fragments", "8"]));
        assert!(args.windows(2).any(|w| w == ["--buffer-size", "1M"]));
        assert!(args.windows(2).any(|w| w == ["--http-chunk-size", "10M"]));
        assert!(args.windows(2).any(|w| w == ["--limit-rate", "25600K"]));
        assert!(args.windows(2).any(|w| w == ["--download-sections", "*00:00-00:30"]));

        // Multi-GB progress lines must render cleanly in GB (never `89990.3 MB`)
        let big_line = "[download]  10.0% of  87.90GiB at  28.00MiB/s ETA 45:00";
        let (_, big_msg) = parse_download_progress(big_line).expect("should parse GiB progress");
        assert!(big_msg.contains("GB"), "Expected GB formatting: '{big_msg}'");
    }

    #[test]
    fn parses_per_quality_exact_vs_estimated_sizes_fps_and_clip_scaling() {
        let sample = r#"{
            "id": "long12hr4k",
            "title": "12 Hour Rainy Cyberpunk City 4K 60fps",
            "duration": 43200,
            "http_headers": {"User-Agent": "TestUA/1.0"},
            "formats": [
                {"vcodec": "avc1.4d401e", "acodec": "none", "ext": "mp4", "protocol": "https", "height": 480, "fps": 30, "filesize": 44040192, "url": "https://cdn.example/480.mp4"},
                {"vcodec": "avc1.64002a", "acodec": "none", "ext": "mp4", "protocol": "https", "height": 1080, "fps": 30, "filesize": 188743680, "url": "https://cdn.example/1080_30.mp4"},
                {"vcodec": "avc1.64002a", "acodec": "none", "ext": "mp4", "protocol": "https", "height": 1080, "fps": 60, "filesize_approx": 377487360, "url": "https://cdn.example/1080_60.mp4"},
                {"vcodec": "vp9", "acodec": "none", "ext": "webm", "protocol": "https", "height": 2160, "fps": 60, "vbr": 16000.0, "url": "https://cdn.example/4k_60.webm"}
            ]
        }"#;
        let info = parse_video_metadata_json("https://www.youtube.com/watch?v=long12hr4k", sample)
            .expect("should parse metadata");
        assert_eq!(info.duration_secs, Some(43200.0));
        assert!(info.supports_clip_range());

        // Exact filesize (480p & 1080p 30fps)
        assert_eq!(
            info.tier_info(QualityTier::P480).size_for_fps(30),
            Some((44_040_192, false))
        );
        assert_eq!(
            info.tier_info(QualityTier::P1080).size_for_fps(30),
            Some((188_743_680, false))
        );
        // FPS-dependent lookup (1080p 60fps uses filesize_approx marked estimated)
        assert_eq!(
            info.tier_info(QualityTier::P1080).size_for_fps(60),
            Some((377_487_360, true))
        );
        // Bitrate-estimated 4K 60fps: 16000 kbps * 43200s / 8 = 86,400,000,000 bytes (~80.5 GiB)
        let (full_4k, est_4k) = info
            .tier_info(QualityTier::P2160)
            .size_for_fps(60)
            .expect("4K bitrate estimate");
        assert!(est_4k);
        assert_eq!(full_4k, 86_400_000_000);

        // Direct range-eligible resolved stream preserved with headers
        let st = info
            .resolved_yt_stream_for(QualityTier::P2160, 60)
            .expect("resolved 4K stream");
        assert!(st.is_direct_range_eligible);
        assert_eq!(st.url, "https://cdn.example/4k_60.webm");
        assert!(!st.headers.is_empty());

        // Clip range validation (Start < End, >= 3s, <= duration)
        assert!(validate_clip_range("00:30", "00:10", 43200.0).is_err());
        assert!(validate_clip_range("00:00", "00:02", 43200.0).is_err());
        assert!(validate_clip_range("00:00", "13:00:00", 43200.0).is_err());
        let clip = validate_clip_range("00:00", "00:30", 43200.0).expect("valid 30s clip");
        assert_eq!(clip.duration_secs(), 30);
        assert_eq!(format_yt_dlp_download_section(clip), "*00:00-00:30");

        // Clip proportional size scaling: 30s of 43200s = 60,000,000 bytes (~57.2 MiB)
        let (clip_bytes, clip_est) = info
            .size_for_selection(QualityTier::P2160, 60, Some(clip))
            .expect("clipped 4K estimate");
        assert!(clip_est);
        assert_eq!(clip_bytes, 60_000_000);
    }

    #[test]
    fn web_title_removes_the_complete_free_wallpaper_suffix() {
        assert_eq!(clean_extracted_webpage_title("星空 🌃 Free Live Wallpaper"), "星空 🌃");
        assert_eq!(clean_extracted_webpage_title("Free Fall Live Wallpaper"), "Free Fall");
    }

    #[test]
    fn rejects_raw_urls_as_video_title_and_falls_back_cleanly() {
        let url_as_title = r#"{
            "id": "k0VArOdAFOs",
            "title": "https://www.youtube.com/watch?v=k0VArOdAFOs",
            "fulltitle": "Fight Club x F1 - Powerhouse EDIT",
            "formats": [{"vcodec": "avc1", "width": 1920, "height": 1080, "fps": 60}]
        }"#;
        let info =
            parse_video_metadata_json("https://www.youtube.com/watch?v=k0VArOdAFOs", url_as_title)
                .expect("should parse metadata");
        assert_eq!(info.title, "Fight Club x F1 - Powerhouse EDIT");

        let only_url = r#"{
            "id": "k0VArOdAFOs",
            "title": "https://www.youtube.com/watch?v=k0VArOdAFOs",
            "webpage_url_basename": "watch",
            "formats": [{"vcodec": "avc1", "width": 1920, "height": 1080, "fps": 60}]
        }"#;
        let info2 =
            parse_video_metadata_json("https://www.youtube.com/watch?v=k0VArOdAFOs", only_url)
                .expect("should fallback to Imported Video");
        assert_eq!(info2.title, "Imported Video");
    }

    #[test]
    fn parses_video_metadata_json_resolutions_and_fps() {
        let sample = r#"{
            "id": "7fmW9faGDDI",
            "title": "4K 60FPS Neon Skyline Loop",
            "formats": [
                {"vcodec": "none", "acodec": "opus", "height": null, "fps": null},
                {"vcodec": "avc1.4d401e", "height": 480, "fps": 30},
                {"vcodec": "avc1.4d401f", "height": 720, "fps": 60},
                {"vcodec": "avc1.64002a", "height": 1080, "fps": 60},
                {"vcodec": "vp9", "height": 1440, "fps": 60},
                {"vcodec": "av01.0.12M.08", "height": 2160, "fps": 60}
            ]
        }"#;

        let info = parse_video_metadata_json("https://www.youtube.com/watch?v=7fmW9faGDDI", sample)
            .expect("should parse metadata JSON");
        assert_eq!(info.title, "4K 60FPS Neon Skyline Loop");
        assert!(info.tier_info(QualityTier::P480).available);
        assert!(!info.tier_info(QualityTier::P480).has_60fps);
        assert!(info.tier_info(QualityTier::P1080).available);
        assert!(info.tier_info(QualityTier::P1080).has_60fps);
        assert!(info.tier_info(QualityTier::P1440).available);
        assert!(info.tier_info(QualityTier::P2160).available);
        assert!(info.tier_info(QualityTier::P2160).has_60fps);
        assert_eq!(info.default_tier, QualityTier::P1080);
        assert_eq!(info.default_fps, 60);
    }

    #[test]
    fn maps_vertical_reels_and_tiktok_using_short_side() {
        let vertical_reel = r#"{
            "id": "reel_1080x1920",
            "title": "Vertical Neon Reel",
            "formats": [
                {"vcodec": "avc1.64002a", "width": 720, "height": 1280, "fps": 30},
                {"vcodec": "avc1.64002a", "width": 1080, "height": 1920, "fps": 60}
            ]
        }"#;

        let info = parse_video_metadata_json("https://www.instagram.com/reel/abc", vertical_reel)
            .expect("should parse vertical Reel metadata");
        assert!(info.tier_info(QualityTier::P480).available);
        assert!(info.tier_info(QualityTier::P720).available);
        assert!(info.tier_info(QualityTier::P1080).available);
        assert!(info.tier_info(QualityTier::P1080).has_60fps);
        // Must NOT erroneously claim 2K or 4K just because vertical height is 1920!
        assert!(!info.tier_info(QualityTier::P1440).available);
        assert!(!info.tier_info(QualityTier::P2160).available);
        assert_eq!(info.default_tier, QualityTier::P1080);
        assert_eq!(info.default_fps, 60);
    }

    #[test]
    fn cleans_up_concurrent_fragment_part_files_on_cancel() {
        assert!(is_partial_download_filename("Neon_Loop [abc].mp4.part"));
        assert!(is_partial_download_filename("Neon_Loop [abc].mp4.part-Frag1"));
        assert!(is_partial_download_filename("Neon_Loop [abc].mp4.part-Frag8"));
        assert!(is_partial_download_filename("Neon_Loop [abc].mp4.ytdl"));
        assert!(!is_partial_download_filename("Neon_Loop [abc].mp4"));
    }

    #[test]
    fn extracts_and_ranks_4k_and_1080p_links_from_wallpaper_html_over_540p_preview() {
        assert!(!is_generic_webpage_candidate("https://www.youtube.com/watch?v=abc"));
        assert!(!is_generic_webpage_candidate("https://x.com/user/status/123"));
        assert!(!is_generic_webpage_candidate("https://www.tiktok.com/@a/video/1"));
        assert!(!is_generic_webpage_candidate("https://www.instagram.com/reel/abc"));
        assert!(is_generic_webpage_candidate("https://example-wallpapers.test/full-moon-samurai"));

        // Simulates a real HTML wallpaper page with a 960x540 <video><source> preview AND
        // unquoted 4K / 1080p download anchors + data-video attribute.
        let html = r#"
        <html>
          <head><title>Full Moon Samurai Live Wallpaper</title></head>
          <body>
            <video autoplay height=540 loop muted>
              <source src=/media/4121/full-moon-samurai.960x540.mp4 type=video/mp4>
            </video>
            <div class=download>
              <a href=/dl/4k/4121-lite>4K Compressed (12.0Mb) 3840x2160 mp4 file</a>
              <a href=/dl/4k/4121 rel=nofollow><span>4K</span> Wallpaper (48.5Mb) <div>3840x2160 mp4 file</div></a>
              <a href=/dl/hd/4121 rel=nofollow><span>HD</span> Wallpaper (18.2Mb) <div>1920x1080 mp4 file</div></a>
            </div>
            <button data-download="https://cdn.example-wallpapers.test/loops/samurai_1440p.mp4">2K</button>
          </body>
        </html>
        "#;

        let page_url = "https://example-wallpapers.test/full-moon-samurai";
        let (title, candidates) = extract_html_video_candidates(html, page_url);
        assert_eq!(title, "Full Moon Samurai");
        assert!(candidates.len() >= 4);

        let ranked = rank_html_video_candidates(candidates, page_url);
        // Must expose 4K, 2K, and 1080p while excluding the 960x540 preview clip!
        assert!(!ranked.contains_key(&QualityTier::P480));
        assert_eq!(
            ranked.get(&QualityTier::P2160).map(|s| s.url.as_str()),
            Some("https://example-wallpapers.test/dl/4k/4121"),
            "Must pick highest-bitrate 48.5Mb 4K master over 12.0Mb 4K lite"
        );
        assert_eq!(
            ranked.get(&QualityTier::P1440).map(|s| s.url.as_str()),
            Some("https://cdn.example-wallpapers.test/loops/samurai_1440p.mp4")
        );
        assert_eq!(
            ranked.get(&QualityTier::P1080).map(|s| s.url.as_str()),
            Some("https://example-wallpapers.test/dl/hd/4121")
        );

        let info = build_probe_info_from_direct_streams(page_url, title, ranked).unwrap();
        assert_eq!(info.default_tier, QualityTier::P2160);
        assert!(info.tier_info(QualityTier::P2160).available);
        assert!(info.tier_info(QualityTier::P1080).available);
        assert!(!info.tier_info(QualityTier::P480).available);
    }

    #[test]
    fn resolves_relative_and_protocol_relative_video_urls_cleanly() {
        let base = "https://wallpapers.example.com/gallery/night-sky";
        assert_eq!(
            resolve_relative_url(base, "/dl/4k/99?a=1&amp;b=2").as_deref(),
            Some("https://wallpapers.example.com/dl/4k/99?a=1&b=2")
        );
        assert_eq!(
            resolve_relative_url(base, "//cdn.example.com/v/loop_4k.mp4").as_deref(),
            Some("https://cdn.example.com/v/loop_4k.mp4")
        );
        assert_eq!(
            resolve_relative_url(base, "clips/horizon_1080p.mp4").as_deref(),
            Some("https://wallpapers.example.com/gallery/clips/horizon_1080p.mp4")
        );
        assert!(resolve_relative_url(base, "javascript:void(0)").is_none());
        assert!(resolve_relative_url(base, "#top").is_none());
    }

    #[test]
    fn extracts_json_ld_custom_data_attrs_inline_scripts_and_prefers_4k_over_8k() {
        let html = r#"
        <html>
          <head>
            <title>Cosmic Space Horizon Live Wallpaper</title>
            <script type="application/ld+json">
              {
                "@context": "https://schema.org",
                "@graph": [
                  {
                    "@type": "VideoObject",
                    "name": "Cosmic Space Horizon 4K",
                    "width": 3840,
                    "height": 2160,
                    "contentUrl": "https://media.site-a.test/files/998877.mp4"
                  }
                ]
              }
            </script>
          </head>
          <body>
            <video><source src="https://media.site-a.test/previews/cosmic-player.mp4" type="video/mp4"></video>
            <a title="" download="cosmic-space-4k-live.mp4" href="https://site-b.test/download/45303/">cosmic-4k-live.mp4</a>
            <a title="" href="https://site-b.test/download/45300/">cosmic-8k-live.mp4 (66.0 MB)</a>
            <a title="" href="https://site-b.test/download/45306/">cosmic-HD-live.mp4</a>
            <button data-wallpaper-url="https://cdn.site-a.test/files/2k_master_2560x1440.mp4">Ext</button>
            <script>
              const fullSrc = "https:\/\/cdn.site-a.test\/files\/backup_1080p.mp4";
            </script>
          </body>
        </html>
        "#;

        let page_url = "https://site-b.test/cosmic-space-horizon/";
        let (title, cands) = extract_html_video_candidates(html, page_url);
        assert_eq!(title, "Cosmic Space Horizon");

        // Preview `-player.mp4` must be classified as preview
        assert!(
            cands
                .iter()
                .any(|c| c.url.contains("-player.mp4") && c.is_preview)
        );
        // JSON-LD VideoObject `contentUrl` must be extracted as 4K non-preview
        assert!(cands.iter().any(|c| {
            c.url == "https://media.site-a.test/files/998877.mp4"
                && c.tier == QualityTier::P2160
                && !c.is_preview
        }));
        // Custom `data-wallpaper-url` must be extracted as 2K
        assert!(cands.iter().any(|c| {
            c.url == "https://cdn.site-a.test/files/2k_master_2560x1440.mp4"
                && c.tier == QualityTier::P1440
        }));
        // Inline escaped JS URL must be extracted cleanly
        assert!(
            cands
                .iter()
                .any(|c| c.url == "https://cdn.site-a.test/files/backup_1080p.mp4")
        );

        let ranked = rank_html_video_candidates(cands, page_url);
        // Genuine 4K must beat 8K (even when 8K advertises larger size) for HW decode reliability!
        assert_ne!(
            ranked.get(&QualityTier::P2160).map(|s| s.url.as_str()),
            Some("https://site-b.test/download/45300/"),
            "Must prefer true 4K over 8K inside 4K tier when both exist"
        );
        assert!(ranked.contains_key(&QualityTier::P1440));
        assert!(ranked.contains_key(&QualityTier::P1080));
        assert!(!ranked.contains_key(&QualityTier::P480));
    }

    #[test]
    fn parses_exact_pixel_dimensions_from_mp4_moov_tkhd_box() {
        // Synthesize minimal valid ISO BMFF `ftyp` + `moov` -> `trak` -> `tkhd` (v0) with 3840x2160
        let mut tkhd = Vec::new();
        tkhd.extend_from_slice(&92u32.to_be_bytes());
        tkhd.extend_from_slice(b"tkhd");
        tkhd.extend_from_slice(&[0u8; 76]); // v0 header + matrix
        tkhd.extend_from_slice(&(3840u32 << 16).to_be_bytes());
        tkhd.extend_from_slice(&(2160u32 << 16).to_be_bytes());
        assert_eq!(tkhd.len(), 92);

        let mut trak = Vec::new();
        trak.extend_from_slice(&((8 + tkhd.len()) as u32).to_be_bytes());
        trak.extend_from_slice(b"trak");
        trak.extend_from_slice(&tkhd);

        let mut moov = Vec::new();
        moov.extend_from_slice(&((8 + trak.len()) as u32).to_be_bytes());
        moov.extend_from_slice(b"moov");
        moov.extend_from_slice(&trak);

        let mut mp4 = Vec::new();
        mp4.extend_from_slice(&16u32.to_be_bytes());
        mp4.extend_from_slice(b"ftypisom\0\0\0\0");
        mp4.extend_from_slice(&moov);

        assert_eq!(parse_mp4_dimensions_from_bytes(&mp4), Some((3840, 2160)));
        assert_eq!(
            tier_from_pixel_dimensions(3840, 2160),
            (QualityTier::P2160, false, false)
        );
        assert_eq!(
            tier_from_pixel_dimensions(1920, 1080),
            (QualityTier::P1080, false, false)
        );
        // Must also work if sliced mid-`mdat` before trailing `moov`
        let mut tail = vec![0xAA; 40];
        tail.extend_from_slice(&moov);
        assert_eq!(parse_mp4_dimensions_from_bytes(&tail), Some((3840, 2160)));
    }

    /// Live multi-site end-to-end verification (run explicitly via
    /// `cargo test live_multi_site_webpage_url_4k_probe_and_download -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn live_multi_site_webpage_url_4k_probe_and_download() {
        let cancel = Arc::new(AtomicBool::new(false));
        let sites: &[(&str, &str, u32, bool)] = &[
            (
                "motionbgs.com",
                "https://motionbgs.com/snowfall-in-forest",
                2160,
                true,
            ),
            (
                "livewallpapers4free.com",
                "https://livewallpapers4free.com/space-mountains-of-the-silent-universe/",
                2160,
                true,
            ),
            (
                "desktophut.com",
                "https://www.desktophut.com/silver-surfer-black-hole-space",
                1080,
                true,
            ),
            (
                "moewalls.com",
                "https://moewalls.com/abstract/the-great-ocean-waves-live-wallpaper/",
                1080,
                false,
            ),
            (
                "coverr.co",
                "https://coverr.co/videos/walking-through-a-cave-spe5orwzbf",
                1080,
                false,
            ),
        ];

        let tmp_dir = std::env::temp_dir().join(format!(
            "ourwallpaper_multisite_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).expect("create temp test dir");

        let mut downloads_verified = 0usize;
        for &(site, page_url, min_expected_h, do_download) in sites {
            let probe = probe_html_webpage_videos(page_url, &cancel)
                .unwrap_or_else(|e| panic!("[{site}] probe error for {page_url}: {e}"))
                .unwrap_or_else(|| panic!("[{site}] returned None for {page_url}"));

            let top_stream = probe
                .direct_streams
                .get(&probe.default_tier)
                .unwrap_or_else(|| panic!("[{site}] missing default tier stream"));
            let avail_tiers: Vec<&str> = QualityTier::ALL
                .iter()
                .filter(|t| probe.direct_streams.contains_key(t))
                .map(|t| t.label())
                .collect();

            println!(
                "[PROBE PASS] {site:24} | title='{}' | default={} | tiers={:?} | size={:.2} MB | url={}",
                probe.title,
                probe.default_tier.label(),
                avail_tiers,
                top_stream.content_length as f64 / (1024.0 * 1024.0),
                top_stream.url
            );

            assert!(
                probe.default_tier.height() >= min_expected_h,
                "[{site}] expected >= {min_expected_h}p, got {}",
                probe.default_tier.label()
            );
            assert!(
                !top_stream.is_preview,
                "[{site}] selected stream was unexpectedly marked preview!"
            );
            if site == "coverr.co" {
                assert!(
                    top_stream.url.contains("walking-through-a-cave"),
                    "[coverr.co] must select the page's JSON-LD hero video, got {}",
                    top_stream.url
                );
            }

            if do_download {
                let mut completed: Option<DownloadedVideo> = None;
                download_direct_web_stream(
                    top_stream,
                    &tmp_dir,
                    Some(&probe.title),
                    probe.default_tier,
                    None,
                    0,
                    Arc::clone(&cancel),
                    |upd| {
                        if let DownloadUpdate::Completed(dv) = upd {
                            completed = Some(dv);
                        }
                    },
                )
                .unwrap_or_else(|e| panic!("[{site}] download failed: {e}"));

                let dv = completed.unwrap_or_else(|| panic!("[{site}] no Completed event"));
                let specs = probe_video_specs(&dv.path.to_string_lossy())
                    .unwrap_or_else(|e| panic!("[{site}] Media Foundation probe failed: {e}"));
                let short_side = specs.width.min(specs.height);
                println!(
                    "[E2E DOWNLOAD PASS] {site:20} | {}x{} @ {:.1} FPS | {:.2} MB | decoder={} | file={}",
                    specs.width,
                    specs.height,
                    specs.fps,
                    specs.file_size_bytes as f64 / (1024.0 * 1024.0),
                    specs.decoder_desc,
                    dv.path.display()
                );
                assert!(
                    short_side >= min_expected_h,
                    "[{site}] downloaded file was only {}x{}, expected >= {min_expected_h}p!",
                    specs.width,
                    specs.height
                );
                downloads_verified += 1;
            }
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
        assert!(downloads_verified >= 3);
        println!(
            "=== ALL {} LIVE WALLPAPER WEBSITES PROBED & {} HIGH-RES E2E DOWNLOADS VERIFIED ===",
            sites.len(),
            downloads_verified
        );
    }

    #[test]
    fn extract_html_video_candidates_handles_multibyte_utf8_beyond_1500_bytes_without_panicking() {
        // Place multi-byte Arabic, CJK, and emoji text right across the 1500-byte anchor scan boundary.
        let unicode_pad = "خلفيات متحركة 4K 🌌 日本語壁紙 ".repeat(70);
        let html = format!(
            r#"<!doctype html><html><head><title>خلفية فضاء 4K</title></head><body>
            <a href="/dl/4k/9999/">{unicode_pad}Download 3840x2160 4K MP4</a>
            <script>var bad = "المسار\\"; var clip = "https://cdn.example.com/hero_4k.mp4";</script>
            </body></html>"#
        );
        let (title, cands) = extract_html_video_candidates(&html, "https://motionbgs.com/test");
        assert!(!title.is_empty());
        assert!(cands.iter().any(|c| c.url.contains("/dl/4k/9999/")));
        assert!(cands.iter().any(|c| c.url == "https://cdn.example.com/hero_4k.mp4"));
    }

    /// Live YouTube 4K/2K probe, 8x Range download, and Media Foundation NV12 + ffprobe verification
    /// against `wODFuP0rx-U` (standard 4K 3840x2160) & `Thv-D1eMBsI` (cinemascope 4K 3780x1574).
    /// Run explicitly via: `cargo test live_youtube_mindhunter_4k_probe_and_download -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_youtube_mindhunter_4k_probe_and_download() {
        let cancel = Arc::new(AtomicBool::new(false));
        let url_mh = "https://www.youtube.com/watch?v=wODFuP0rx-U";
        let mut probed_mh: Option<VideoProbeInfo> = None;
        probe_video_qualities(url_mh, Arc::clone(&cancel), |upd| {
            if let ProbeUpdate::Ready(info) = upd {
                probed_mh = Some(*info);
            }
        })
        .expect("probe wODFuP0rx-U");
        let info_mh = probed_mh.expect("VideoProbeInfo for wODFuP0rx-U");
        println!(
            "[PROBE wODFuP0rx-U] title='{}' | dur={:?}s",
            info_mh.title, info_mh.duration_secs
        );
        for t in info_mh.tiers {
            let st = info_mh.resolved_yt_stream_for(t.tier, 30);
            println!(
                "  tier={:<5} avail={} 60fps={} sz30={:.1}MB fmt={:?} vcodec={:?} vbr={}k",
                t.tier.label(),
                t.available,
                t.has_60fps,
                t.size_30fps_bytes as f64 / (1024.0 * 1024.0),
                st.map(|s| s.format_id.as_str()),
                st.map(|s| s.vcodec.as_str()),
                st.map(|s| s.bitrate_kbps).unwrap_or(0)
            );
        }
        assert!(info_mh.tier_info(QualityTier::P2160).available, "4K must be unlocked on wODFuP0rx-U");
        assert!(info_mh.tier_info(QualityTier::P1440).available, "2K must be unlocked on wODFuP0rx-U");
        let st4k = info_mh
            .resolved_yt_stream_for(QualityTier::P2160, 30)
            .expect("4K resolved stream on wODFuP0rx-U");
        assert!(
            st4k.filesize > 50 * 1024 * 1024,
            "Expected high-bitrate 4K > 50 MB, got {} bytes",
            st4k.filesize
        );

        // Also verify cinemascope 4K (3780x1574) on Thv-D1eMBsI unlocks 4K & 2K
        let url_gz = "https://www.youtube.com/watch?v=Thv-D1eMBsI";
        let mut probed_gz: Option<VideoProbeInfo> = None;
        probe_video_qualities(url_gz, Arc::clone(&cancel), |upd| {
            if let ProbeUpdate::Ready(info) = upd {
                probed_gz = Some(*info);
            }
        })
        .expect("probe Thv-D1eMBsI");
        let info_gz = probed_gz.expect("VideoProbeInfo for Thv-D1eMBsI");
        let gz4k = info_gz
            .resolved_yt_stream_for(QualityTier::P2160, 30)
            .expect("4K stream on Thv-D1eMBsI");
        println!(
            "[PROBE Thv-D1eMBsI] title='{}' | 4K avail={} ({:.1} MB, fmt={}, {}k) | 2K avail={}",
            info_gz.title,
            info_gz.tier_info(QualityTier::P2160).available,
            gz4k.filesize as f64 / (1024.0 * 1024.0),
            gz4k.format_id,
            gz4k.bitrate_kbps,
            info_gz.tier_info(QualityTier::P1440).available,
        );
        assert!(info_gz.tier_info(QualityTier::P2160).available);
        assert!(info_gz.tier_info(QualityTier::P1440).available);

        // Download full 4K wODFuP0rx-U via our 8x Range accelerator & verify Media Foundation + ffprobe
        let tmp_dir = std::env::temp_dir().join(format!(
            "ourwallpaper_yt_wODFuP0rx_live_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Cleanup(tmp_dir.clone());

        let t0 = Instant::now();
        let mut completed: Option<DownloadedVideo> = None;
        download_youtube_wallpaper_with_options(
            url_mh,
            &tmp_dir,
            Some(&info_mh.title),
            QualityTier::P2160,
            30,
            None,
            0,
            None,
            Some(st4k),
            Arc::clone(&cancel),
            |upd| {
                if let DownloadUpdate::Completed(dv) = upd {
                    completed = Some(dv);
                }
            },
        )
        .expect("4K download wODFuP0rx-U");
        let elapsed = t0.elapsed().as_secs_f64().max(0.05);
        let dv = completed.expect("Completed event for wODFuP0rx-U 4K");
        let specs = probe_video_specs(&dv.path.to_string_lossy()).expect("MF probe 4K");
        let mb = specs.file_size_bytes as f64 / (1024.0 * 1024.0);
        let speed_mbs = mb / elapsed;
        println!(
            "[LIVE 4K DOWNLOAD] file='{}' | {:.2} MB in {:.2}s ({:.1} MB/s) | {}x{} @ {} FPS | {:.2} Mbps | decoder={}",
            dv.path.display(),
            mb,
            elapsed,
            speed_mbs,
            specs.width,
            specs.height,
            specs.fps,
            specs.bitrate_mbps,
            specs.decoder_desc
        );
        if let Ok(out) = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=codec_name,width,height,r_frame_rate",
                "-show_entries",
                "format=duration,bit_rate,size",
                "-of",
                "compact=p=0:nk=0",
                &dv.path.to_string_lossy(),
            ])
            .output()
        {
            println!("[FFPROBE] {}", String::from_utf8_lossy(&out.stdout).trim());
        }
        assert!(specs.width >= 3840, "expected 3840w 4K, got {}x{}", specs.width, specs.height);
        assert!(mb > 80.0, "expected high-bitrate 4K > 80 MB, got {mb:.1} MB");
        assert!(speed_mbs > 2.0, "expected fast accelerated speed > 2 MB/s (not 0.4 MB/s), got {speed_mbs:.2} MB/s");
    }

    #[test]
    fn throttling_precedes_extractor_and_connectivity_retries() {
        for status in ["HTTP/2 429", "HTTP status 429", "HTTP Error 429", "rate-limited"] {
            let raw = format!("{status}: unable to extract. getaddrinfo failed");
            assert!(!is_ipv4_connectivity_error(&raw));
            assert!(is_fatal_non_format_error(&raw));
            assert!(friendly_video_engine_error(&raw, "").contains("429"));
        }
        assert!(!is_rate_limit("video 429 unavailable"));
    }

    #[test]
    fn lossy_pipe_reader_preserves_cp1252_bot_check_errors_and_classifies_actionably() {
        // Real Windows CP1252 byte `0x92` right-single-quote inside yt-dlp stderr
        let cp1252_stderr: &[u8] = b"WARNING: [youtube] test\r\nERROR: [youtube] IcBF7rZ1yis: Sign in to confirm you\x92re not a bot. Use --cookies-from-browser\r\n";
        let full = read_pipe_lossy_to_string(cp1252_stderr, 4096);
        assert!(full.contains("Sign in to confirm"));
        assert!(is_bot_check_error(&full));

        let mut lines = Vec::new();
        for_each_pipe_line_lossy(cp1252_stderr, |l| lines.push(l));
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("IcBF7rZ1yis"));

        let friendly = friendly_video_engine_error(&full, "fallback");
        assert!(friendly.contains("Browser Cookies"));
        assert!(is_fatal_non_format_error(&friendly));

        let locked = friendly_video_engine_error(
            "ERROR: Could not copy Chrome cookie database. Permission denied",
            "fallback",
        );
        assert!(locked.contains("locked"));
        assert!(is_fatal_non_format_error(&locked));

        let args = yt_dlp_common_args(true);
        assert_eq!(args.first().map(String::as_str), Some("--ignore-config"));
        assert!(args.iter().any(|a| a == "--force-ipv4"));
        assert!(is_partial_download_filename("anime_4k.f315.webm"));
        assert!(!is_partial_download_filename("anime_4k.webm"));
    }

    #[test]
    fn yt_dlp_args_always_include_ignore_config_and_socket_timeout() {
        let ipv4_args = yt_dlp_common_args(true);
        let ipv6_args = yt_dlp_common_args(false);
        assert_eq!(ipv4_args.first().map(String::as_str), Some("--ignore-config"));
        assert_eq!(ipv6_args.first().map(String::as_str), Some("--ignore-config"));

        let dl_args = build_download_args_with_options(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            Path::new("C:\\tmp"),
            "bestvideo",
            None,
            0,
            None,
        );
        assert!(dl_args.iter().any(|a| a == "--ignore-config"));
        let st_idx = dl_args
            .iter()
            .position(|a| a == "--socket-timeout")
            .expect("missing --socket-timeout");
        assert_eq!(dl_args.get(st_idx + 1).map(String::as_str), Some("15"));
    }

    #[test]
    fn kill_on_close_job_assigns_child_and_cleanup_removes_only_dead_pid_staging_dirs() {
        // Spawn a tiny helper process and verify ChildKillGuard attaches cleanly without failing.
        let child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn cmd helper");
        let mut guard = ChildKillGuard::new(child);
        let _ = guard.as_mut().unwrap().wait();
        guard.disarm();

        let root = std::env::temp_dir().join(format!(
            "ow_staging_cleanup_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let dead_dir = root.join(".ourwallpaper-999999-0");
        let live_dir = root.join(format!(".ourwallpaper-{}-1", std::process::id()));
        let normal_dir = root.join("MyWallpaperScene");
        std::fs::create_dir_all(&dead_dir).unwrap();
        std::fs::write(dead_dir.join("stream.part"), b"partial").unwrap();
        std::fs::create_dir_all(&live_dir).unwrap();
        std::fs::create_dir_all(&normal_dir).unwrap();

        let removed = cleanup_stale_download_staging_dirs(&root);
        assert_eq!(removed, 1);
        assert!(!dead_dir.exists(), "dead-PID staging dir should be removed");
        assert!(live_dir.is_dir(), "live-PID staging dir must be preserved");
        assert!(normal_dir.is_dir(), "normal wallpaper folder must be preserved");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_ffmpeg_job_kills_hanging_child_on_timeout() {
        let out = std::env::temp_dir().join(format!("ow_ffmpeg_timeout_{}.mp4", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let cancel = AtomicBool::new(false);
        let t0 = Instant::now();
        let ok = run_ffmpeg_job(
            Path::new("ping"),
            &["-n", "30", "127.0.0.1"],
            &out,
            Duration::from_millis(250),
            Duration::from_millis(250),
            &cancel,
        );
        assert!(!ok, "timed-out child must fail");
        assert!(
            t0.elapsed() < Duration::from_secs(4),
            "timed-out child must be terminated promptly, took {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn download_marker_parser_rejects_stderr_outside_dir_and_unsafe_extensions() {
        let root = std::env::temp_dir().join(format!("ow_marker_sec_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let out_dir = root.join("staging");
        let outside = root.join("victim.mp4");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::write(&outside, b"important").unwrap();
        let valid_file = out_dir.join("real_clip.mp4");
        std::fs::write(&valid_file, b"video").unwrap();

        let pfx = "OURWALLPAPER_FILE_abc123:";
        let tpfx = "OURWALLPAPER_TITLE_abc123:";
        let mut final_path = None;
        let mut final_title = None;
        let mut saw_max = false;

        // 1. Stderr marker injection must be ignored even if path is inside out_dir.
        parse_download_output_line(
            true,
            &format!("{pfx}{}", valid_file.display()),
            &out_dir,
            pfx,
            tpfx,
            &mut final_path,
            &mut final_title,
            &mut saw_max,
        );
        assert!(final_path.is_none());

        // 2. Stdout marker pointing outside out_dir must be rejected.
        parse_download_output_line(
            false,
            &format!("{pfx}{}", outside.display()),
            &out_dir,
            pfx,
            tpfx,
            &mut final_path,
            &mut final_title,
            &mut saw_max,
        );
        assert!(final_path.is_none());

        // 3. First valid stdout path inside out_dir is accepted and cannot be overwritten later.
        parse_download_output_line(
            false,
            &format!("{pfx}{}", valid_file.display()),
            &out_dir,
            pfx,
            tpfx,
            &mut final_path,
            &mut final_title,
            &mut saw_max,
        );
        assert_eq!(final_path.as_deref(), Some(valid_file.as_path()));
        let second_file = out_dir.join("second.mp4");
        std::fs::write(&second_file, b"v2").unwrap();
        parse_download_output_line(
            false,
            &format!("{pfx}{}", second_file.display()),
            &out_dir,
            pfx,
            tpfx,
            &mut final_path,
            &mut final_title,
            &mut saw_max,
        );
        assert_eq!(final_path.as_deref(), Some(valid_file.as_path()));

        // 4. Cookies are restricted to YouTube hosts only.
        assert!(is_youtube_host("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(is_youtube_host("https://youtu.be/dQw4w9WgXcQ"));
        assert!(!is_youtube_host("https://motionbgs.com/full-moon-samurai"));
        assert!(!is_youtube_host("https://evil-youtube.com.attacker.test/v"));

        // 5. Extension allowlist coerces arbitrary/traversal extensions to mp4.
        let staging = TempDirGuard(out_dir.clone());
        let (_, safe_path) = staging.stream_paths("Clip", "../../evil.exe");
        assert_eq!(safe_path.extension().and_then(|e| e.to_str()), Some("mp4"));
        std::fs::write(&safe_path, b"video").unwrap();
        assert!(crate::engine::local_files::inside(&out_dir, &safe_path));
        drop(staging);

        // 6. Nonce prefix differs across invocations and contains 16 hex chars.
        let n1 = next_marker_nonce();
        let n2 = next_marker_nonce();
        assert_eq!(n1.len(), 16);
        assert!(n1.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(n1, n2);

        let _ = std::fs::remove_dir_all(&root);
    }
}
