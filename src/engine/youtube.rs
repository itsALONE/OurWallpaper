use crate::config::{CustomWallpaperKind, bin_dir};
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
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

static BACKEND_PART_SEQ: AtomicU64 = AtomicU64::new(0);
const APP_USER_AGENT: &str = concat!("OurWallpaper/", env!("CARGO_PKG_VERSION"), " (Windows)");
const MAX_ADVERTISED_BYTES: u64 = 100 * 1024 * 1024 * 1024; // 100 GB sanity ceiling

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MIN_LOCAL_BIN_BYTES: u64 = 1_000_000; // > 1 MB sanity check to reject corrupt/0-byte partials
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const YT_DLP_DOWNLOAD_URL: &str =
    "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
const FINAL_PATH_PREFIX: &str = "OURWALLPAPER_FILE:";
const FINAL_TITLE_PREFIX: &str = "OURWALLPAPER_TITLE:";
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    pub steam_workshop: Option<SteamWorkshopDetails>,
    pub direct_streams: HashMap<QualityTier, DirectWebStream>,
}

impl VideoProbeInfo {
    pub fn tier_info(&self, tier: QualityTier) -> TierAvailability {
        self.tiers
            .iter()
            .copied()
            .find(|t| t.tier == tier)
            .unwrap_or(TierAvailability {
                tier,
                available: false,
                has_60fps: false,
            })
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
    let fps_cap = max_fps.saturating_add(1);

    if max_height <= 1080 {
        format!(
            "bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][fps<={fps_cap}][ext=mp4][vcodec^=avc1][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][fps<={fps_cap}][ext=mp4][vcodec^=avc1]/\
             bestvideo[width>={min_h}][width<={max_height}][height>={min_h}][fps<={fps_cap}][ext=mp4][vcodec^=avc1]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][fps<={fps_cap}][ext=mp4]/\
             bestvideo[width>={min_h}][width<={max_height}][height>={min_h}][fps<={fps_cap}][ext=mp4]/\
             best[height>={min_h}][height<={max_height}][width>={min_h}][fps<={fps_cap}][ext=mp4]/\
             best[width>={min_h}][width<={max_height}][height>={min_h}][fps<={fps_cap}][ext=mp4]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][ext=mp4][vcodec^=avc1][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][ext=mp4][vcodec^=avc1]/\
             bestvideo[width>={min_h}][width<={max_height}][height>={min_h}][ext=mp4][vcodec^=avc1]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][ext=mp4]/\
             best[height>={min_h}][height<={max_height}][width>={min_h}][ext=mp4]/\
             best[width>={min_h}][width<={max_height}][height>={min_h}][ext=mp4]/\
             bestvideo[height<={max_height}][fps<={fps_cap}][ext=mp4][vcodec^=avc1]/\
             bestvideo[height<={max_height}][fps<={fps_cap}]/\
             best[height<={max_height}][ext=mp4]/\
             best[width<={max_height}][ext=mp4]/\
             best[ext=mp4]/best"
        )
    } else {
        format!(
            "bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][fps<={fps_cap}][vcodec^=vp9][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][fps<={fps_cap}][vcodec^=vp9]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][fps<={fps_cap}][vcodec^=vp09]/\
             bestvideo[width>={min_h}][width<={max_height}][height>={min_h}][fps<={fps_cap}][vcodec^=vp9]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][fps<={fps_cap}][ext=mp4][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][fps<={fps_cap}][ext=mp4]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][vcodec^=vp9][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][vcodec^=vp9]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][vcodec^=vp09]/\
             bestvideo[width>={min_h}][width<={max_height}][height>={min_h}][vcodec^=vp9]/\
             bestvideo[height>={min_h}][height<={max_height}][width>={min_h}][ext=mp4]/\
             bestvideo[width>={min_h}][width<={max_height}][height>={min_h}][ext=mp4]/\
             best[height>={min_h}][height<={max_height}][width>={min_h}][ext=mp4]/\
             best[width>={min_h}][width<={max_height}][height>={min_h}][ext=mp4]/\
             bestvideo[height<={max_height}][fps<={fps_cap}]/\
             best[height<={max_height}][ext=mp4]/\
             best[ext=mp4]/best"
        )
    }
}

/// Alternate fallback selectors used automatically if post-download decode verification fails:
/// tries VP9 WebM at exact target resolution/FPS, then MP4 at target resolution, then combined MP4.
fn build_fallback_format_selectors(max_height: u32, max_fps: u32) -> Vec<String> {
    let min_h = tier_min_height_for(max_height);
    let fps_cap = max_fps.saturating_add(1);
    let mut fallbacks = Vec::new();
    if max_height <= 1080 {
        fallbacks.push(format!(
            "bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}][vcodec^=vp9][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][vcodec^=vp9][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][vcodec^=vp9]"
        ));
    } else {
        fallbacks.push(format!(
            "bestvideo[height>={min_h}][height<={max_height}][fps<={fps_cap}][ext=mp4][protocol=https]/\
             bestvideo[height>={min_h}][height<={max_height}][ext=mp4]"
        ));
    }
    fallbacks.push(format!(
        "best[height<={max_height}][ext=mp4]/best[width<={max_height}][ext=mp4]/best[ext=mp4]/best"
    ));
    fallbacks
}

pub fn build_download_args(
    url: &str,
    out_dir: &Path,
    format_sel: &str,
    suffix: Option<&str>,
) -> Vec<String> {
    let file_tpl = match suffix {
        Some(tag) => format!("%(title).55s [{tag} %(id)s].%(ext)s"),
        None => "%(title).60s [%(id)s].%(ext)s".to_string(),
    };

    vec![
        "-f".to_string(),
        format_sel.to_string(),
        "--concurrent-fragments".to_string(),
        "8".to_string(),
        "--buffer-size".to_string(),
        "16K".to_string(),
        "--http-chunk-size".to_string(),
        "10M".to_string(),
        "--no-mtime".to_string(),
        "--no-playlist".to_string(),
        "--newline".to_string(),
        "--restrict-filenames".to_string(),
        "--no-warnings".to_string(),
        "--no-simulate".to_string(),
        "--progress".to_string(),
        "--print".to_string(),
        format!("after_move:{FINAL_PATH_PREFIX}%(filepath)s"),
        "--print".to_string(),
        format!("after_move:{FINAL_TITLE_PREFIX}%(title)s"),
        "-P".to_string(),
        out_dir.to_string_lossy().to_string(),
        "-o".to_string(),
        file_tpl,
        url.to_string(),
    ]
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
                        "Downloading: {done_mb:.1} MB / {total_mb:.1} MB ({rounded}%)"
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
        return Some((0.0, append_stats(format!("Downloading: {done_mb:.1} MB"))));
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

/// Parse video metadata JSON (`-J`) into available resolution tiers (`480p`..`4K`) and FPS capabilities.
/// Uses `min(width, height)` so both vertical Reels/TikToks (`1080x1920`) and landscape videos
/// (`3840x2160`) map accurately to `480p`, `720p`, `1080p`, `2K`, and `4K`.
pub fn parse_video_metadata_json(url: &str, json_str: &str) -> Result<VideoProbeInfo> {
    let root: serde_json::Value =
        serde_json::from_str(json_str).context("Failed to read video quality information")?;

    let title = extract_clean_title(&root);

    let mut video_streams: Vec<(u32, f64)> = Vec::new();
    if let Some(formats) = root.get("formats").and_then(|v| v.as_array()) {
        for fmt in formats {
            let vcodec = fmt.get("vcodec").and_then(|v| v.as_str()).unwrap_or("");
            if vcodec.eq_ignore_ascii_case("none") {
                continue;
            }
            let width = fmt.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let height = fmt.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let short_side = match (width, height) {
                (0, 0) => continue,
                (0, h) => h,
                (w, 0) => w,
                (w, h) => w.min(h),
            };
            let fps = fmt.get("fps").and_then(|v| v.as_f64()).unwrap_or(30.0);
            video_streams.push((short_side, fps));
        }
    }

    // Fallback for single-stream platforms (Instagram/TikTok/X direct responses without `formats` array)
    if video_streams.is_empty() {
        let width = root.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let height = root.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let short_side = match (width, height) {
            (0, 0) => 0,
            (0, h) => h,
            (w, 0) => w,
            (w, h) => w.min(h),
        };
        if short_side > 0 {
            let fps = root.get("fps").and_then(|v| v.as_f64()).unwrap_or(30.0);
            video_streams.push((short_side, fps));
        }
    }

    let max_short_side = video_streams.iter().map(|(s, _)| *s).max().unwrap_or(0);

    let mut tiers = [TierAvailability {
        tier: QualityTier::P480,
        available: false,
        has_60fps: false,
    }; 5];

    for (idx, tier) in QualityTier::ALL.iter().copied().enumerate() {
        let target_h = tier.height();
        let available = max_short_side >= target_h;
        let has_60fps = available
            && video_streams.iter().any(|&(s, fps)| {
                s >= tier.bucket_min_height() && s <= target_h + 16 && fps > 30.5
            });
        tiers[idx] = TierAvailability {
            tier,
            available,
            has_60fps,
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
        steam_workshop: None,
        direct_streams: HashMap::new(),
    })
}

/// Silently search for an existing `yt-dlp.exe` across local app bin, PATH, WinGet, Scoop,
/// Chocolatey, and Python Scripts folders before ever making a network request.
pub fn find_existing_yt_dlp() -> Option<PathBuf> {
    let local = local_yt_dlp_path();
    if is_valid_binary(&local, MIN_LOCAL_BIN_BYTES) {
        return Some(local);
    }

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
    Ready(PathBuf),
    Cancelled,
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

    let dest_dir = bin_dir();
    std::fs::create_dir_all(&dest_dir)
        .with_context(|| format!("Failed to create {}", dest_dir.display()))?;

    let dest = local_yt_dlp_path();
    let seq = BACKEND_PART_SEQ.fetch_add(1, Ordering::Relaxed);
    let part = dest_dir.join(format!("yt-dlp.{}.{seq}.part", std::process::id()));
    let _ = std::fs::remove_file(&part);

    struct BackendPartGuard(PathBuf);
    impl Drop for BackendPartGuard {
        fn drop(&mut self) {
            if self.0.exists() {
                let _ = std::fs::remove_file(&self.0);
            }
        }
    }
    let _part_guard = BackendPartGuard(part.clone());

    log::info!(
        "No local video engine found; downloading official binary to {}",
        dest.display()
    );
    on_progress(Some(0.0), "Preparing video engine...".to_string());

    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();

    let agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(1)))
        .max_redirects(10)
        .build()
        .new_agent();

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
    let mut file = std::fs::File::create(&part)
        .with_context(|| format!("Failed to create temporary file {}", part.display()))?;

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
                ) =>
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

    if downloaded < MIN_LOCAL_BIN_BYTES {
        bail!("Video engine setup was incomplete. Please try again.");
    }
    crate::engine::updater::validate_windows_pe_binary(&part, MIN_LOCAL_BIN_BYTES)
        .map_err(|_| anyhow::anyhow!("Video engine setup could not be verified. Please try again."))?;

    if std::fs::rename(&part, &dest).is_err() {
        let _ = std::fs::remove_file(&dest);
        std::fs::rename(&part, &dest)
            .map_err(|err| {
                log::warn!("Failed to finalize {}: {err}", dest.display());
                anyhow::anyhow!("Could not finish installing the video engine. Please retry.")
            })?;
    }

    log::info!(
        "Video engine installed successfully ({:.1} MB)",
        downloaded as f64 / (1024.0 * 1024.0)
    );

    Ok(BackendOutcome::Ready(dest))
}

/// RAII process-tree guard ensuring spawned child trees are always terminated on early return or panic.
struct ChildKillGuard {
    child: Option<std::process::Child>,
}

impl ChildKillGuard {
    fn new(child: std::process::Child) -> Self {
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

/// Sanitize raw video-engine stderr lines so end users never see `yt-dlp`, CLI flags, paths, or stack dumps.
fn friendly_video_engine_error(raw: &str, fallback: &str) -> String {
    let low = raw.to_ascii_lowercase();
    if low.contains("private video") || low.contains("login required") || low.contains("sign in") {
        return "This video is private or requires signing in.".to_string();
    }
    if low.contains("video unavailable") || low.contains("has been removed") || low.contains("not available") {
        return "This video is unavailable or has been removed.".to_string();
    }
    if low.contains("unsupported url") {
        return "This link is not a supported video or wallpaper page.".to_string();
    }
    if low.contains("http error 403") || low.contains("403 forbidden") {
        return "This site blocked direct download access (HTTP 403).".to_string();
    }
    if low.contains("http error 404") || low.contains("404 not found") {
        return "The video link could not be found (HTTP 404).".to_string();
    }
    if low.contains("http error 429") || low.contains("too many requests") {
        return "The video host is temporarily rate-limiting requests. Please retry in a moment."
            .to_string();
    }
    if low.contains("timed out") || low.contains("timeout") {
        return "The video host timed out. Check your connection and try again.".to_string();
    }
    if low.contains("getaddrinfo") || low.contains("failed to resolve") || low.contains("connection refused") || low.contains("network") {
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
fn kill_process_tree(child: &mut std::process::Child) {
    let pid = child.id();
    let _ = Command::new("taskkill")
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
                let mut tiers = [TierAvailability {
                    tier: QualityTier::P480,
                    available: false,
                    has_60fps: false,
                }; 5];
                for (idx, tier) in QualityTier::ALL.iter().copied().enumerate() {
                    tiers[idx] = TierAvailability {
                        tier,
                        available: tier == QualityTier::P1080,
                        has_60fps: tier == QualityTier::P1080,
                    };
                }
                on_update(ProbeUpdate::Ready(Box::new(VideoProbeInfo {
                    url,
                    title,
                    tiers,
                    default_tier: QualityTier::P1080,
                    default_fps: 60,
                    steam_workshop: Some(details),
                    direct_streams: HashMap::new(),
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
                log::info!(
                    "No direct high-res HTML video streams found on '{}'; falling back to video engine",
                    url
                );
            }
            Err(err) => {
                if cancel.load(Ordering::Relaxed) {
                    on_update(ProbeUpdate::Cancelled);
                    return Ok(());
                }
                log::info!("Direct HTML scan skipped for '{}': {err}", url);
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

    let mut child_guard = ChildKillGuard::new(
        Command::new(&engine_path)
            .args(["-J", "--no-playlist", "--no-warnings", &url])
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
        let mut s = String::new();
        if let Some(mut out) = stdout {
            let _ = out.read_to_string(&mut s);
        }
        s
    });
    let stderr_handle = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut err) = stderr {
            let _ = err.read_to_string(&mut s);
        }
        s
    });

    let start = Instant::now();
    let exit_status = loop {
        if cancel.load(Ordering::Relaxed) {
            child_guard.kill_now();
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            on_update(ProbeUpdate::Cancelled);
            return Ok(());
        }
        if start.elapsed() >= PROBE_TIMEOUT {
            child_guard.kill_now();
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            bail!("Timed out while checking video qualities (20s). Check the link and try again.");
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

    if !exit_status.success() {
        log::warn!("Video quality check stderr for '{url}': {err_text}");
        bail!(
            "{}",
            friendly_video_engine_error(
                &err_text,
                "Could not read video qualities. Verify the link is public and valid."
            )
        );
    }

    let info = parse_video_metadata_json(&url, &json_text)?;
    on_update(ProbeUpdate::Ready(Box::new(info)));
    Ok(())
}

enum SingleDownloadOutcome {
    Downloaded { path: PathBuf, title: String },
    Cancelled,
}

#[allow(clippy::too_many_arguments)]
fn execute_single_download<F>(
    engine_path: &Path,
    url: &str,
    out_dir: &Path,
    format_sel: &str,
    suffix: Option<&str>,
    max_download_size_mb: Option<u64>,
    cancel: &AtomicBool,
    on_update: &mut F,
) -> Result<SingleDownloadOutcome>
where
    F: FnMut(DownloadUpdate),
{
    let started_at = SystemTime::now();
    let mut args = build_download_args(url, out_dir, format_sel, suffix);
    if let Some(mb) = max_download_size_mb.filter(|&m| m > 0) {
        let insert_pos = args.len().saturating_sub(1);
        args.insert(insert_pos, "--max-filesize".to_string());
        args.insert(insert_pos + 1, format!("{mb}M"));
    }
    let mut child_guard = ChildKillGuard::new(
        Command::new(engine_path)
            .args(&args)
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
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let _ = tx_out.send((false, line));
            }
        }
    });

    let tx_err = line_tx;
    let err_handle = std::thread::spawn(move || {
        let mut errs = Vec::new();
        if let Some(stream) = stderr {
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                if !line.trim().is_empty() {
                    errs.push(line.clone());
                    let _ = tx_err.send((true, line));
                }
            }
        }
        errs
    });

    let mut final_path: Option<PathBuf> = None;
    let mut final_title: Option<String> = None;
    let mut saw_max_filesize_abort = false;

    let exit_status = loop {
        while let Ok((_is_err, line)) = line_rx.try_recv() {
            let trimmed = line.trim();
            if let Some(p) = trimmed.strip_prefix(FINAL_PATH_PREFIX) {
                let p = p.trim();
                if !p.is_empty() {
                    final_path = Some(PathBuf::from(p));
                }
            } else if let Some(t) = trimmed.strip_prefix(FINAL_TITLE_PREFIX) {
                let t = t.trim();
                if !t.is_empty() {
                    final_title = Some(t.to_string());
                }
            } else {
                let low = trimmed.to_ascii_lowercase();
                if low.contains("max-filesize") || low.contains("file is larger than") {
                    saw_max_filesize_abort = true;
                }
                if let Some((fraction, message)) = parse_download_progress(trimmed) {
                    on_update(DownloadUpdate::Progress { fraction, message });
                }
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

    while let Ok((_is_err, line)) = line_rx.try_recv() {
        let trimmed = line.trim();
        if let Some(p) = trimmed.strip_prefix(FINAL_PATH_PREFIX) {
            let p = p.trim();
            if !p.is_empty() {
                final_path = Some(PathBuf::from(p));
            }
        } else if let Some(t) = trimmed.strip_prefix(FINAL_TITLE_PREFIX) {
            let t = t.trim();
            if !t.is_empty() {
                final_title = Some(t.to_string());
            }
        } else {
            let low = trimmed.to_ascii_lowercase();
            if low.contains("max-filesize") || low.contains("file is larger than") {
                saw_max_filesize_abort = true;
            }
        }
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
        log::warn!("Video download process exited non-zero: {full_err}");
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
        .filter(|p| p.is_file())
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
        let _ = std::fs::remove_file(&resolved_path);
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
            "-y",
            "-i",
            &src_path.to_string_lossy(),
            "-an",
            "-c:v",
            "copy",
            "-movflags",
            "+faststart",
            &remux_path.to_string_lossy(),
        ],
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
            "-y",
            "-i",
            &src_path.to_string_lossy(),
            "-an",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "20",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
            &dst_path.to_string_lossy(),
        ],
        cancel,
    );
    if transcode_ok && dst_path.is_file() {
        Some(dst_path)
    } else {
        let _ = std::fs::remove_file(&dst_path);
        None
    }
}

fn run_ffmpeg_job(ffmpeg: &Path, args: &[&str], cancel: &AtomicBool) -> bool {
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

    loop {
        if cancel.load(Ordering::Relaxed) {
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

    crate::config::check_destination_writable_and_space(out_dir, 64 * 1024 * 1024)?;

    let primary_sel = build_format_selector(tier.height(), max_fps);
    let mut selectors = vec![(primary_sel, None)];
    for (idx, fb) in build_fallback_format_selectors(tier.height(), max_fps)
        .into_iter()
        .enumerate()
    {
        selectors.push((fb, Some(format!("compat{}", idx + 1))));
    }

    let source_label = format!("Imported from {}", detect_source_platform(&url));
    let mut last_download_err: Option<String> = None;
    let mut saw_decode_failure = false;

    for (attempt_idx, (format_sel, suffix)) in selectors.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            on_update(DownloadUpdate::Cancelled);
            return Ok(());
        }
        if attempt_idx == 0 {
            on_update(DownloadUpdate::Progress {
                fraction: 0.0,
                message: format!("Downloading video ({} · {} FPS)...", tier.label(), max_fps),
            });
        } else {
            on_update(DownloadUpdate::Progress {
                fraction: 0.0,
                message: "Fetching compatible hardware-playable stream...".to_string(),
            });
        }

        let dl_res = execute_single_download(
            &engine_path,
            &url,
            out_dir,
            format_sel,
            suffix.as_deref(),
            max_download_size_mb,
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
                if msg.contains("Max Download Size limit") {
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
                    path,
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
                                path,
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

struct TempDirGuard(PathBuf);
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
    if href.starts_with("https://") || href.starts_with("http://") {
        return Some(href.to_string());
    }
    let origin = extract_url_origin(base_url)?;
    if let Some(rest) = href.strip_prefix("//") {
        let scheme = if base_url.starts_with("http://") {
            "http"
        } else {
            "https"
        };
        return Some(format!("{scheme}://{rest}"));
    }
    if href.starts_with('/') {
        return Some(format!("{origin}{href}"));
    }
    // Path-relative against base directory
    let clean_base = base_url.split(['?', '#']).next().unwrap_or(base_url);
    let dir = match clean_base.rfind('/') {
        Some(pos) if pos >= origin.len() => &clean_base[..=pos],
        _ => return Some(format!("{origin}/{href}")),
    };
    Some(format!("{dir}{href}"))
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
        " Live Wallpaper",
        " Free Live Wallpaper",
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
            .call()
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
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(timeout_secs.min(8))))
        .timeout_recv_response(Some(Duration::from_secs(timeout_secs)))
        .timeout_recv_body(Some(Duration::from_secs(timeout_secs)))
        .build()
        .into()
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
            .call()
            .ok()
    };

    let (ct, cd, cl, is_video) = match agent
        .head(&cand.url)
        .header("User-Agent", BROWSER_USER_AGENT)
        .header("Referer", referer)
        .call()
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
        Err(ureq::Error::StatusCode(400 | 403 | 405 | 501)) => match range_fallback() {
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
    let mut tiers = [TierAvailability {
        tier: QualityTier::P480,
        available: false,
        has_60fps: false,
    }; 5];
    for (idx, tier) in QualityTier::ALL.iter().copied().enumerate() {
        let avail = streams.contains_key(&tier);
        tiers[idx] = TierAvailability {
            tier,
            available: avail,
            has_60fps: avail,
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
        steam_workshop: None,
        direct_streams: streams,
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
        if verify_candidate_stream_head(&agent, &mut cand, page_url) {
            let title = extract_html_page_title("", page_url);
            let ranked = rank_html_video_candidates(vec![cand], page_url);
            return Ok(build_probe_info_from_direct_streams(page_url, title, ranked));
        }
        return Ok(None);
    }

    // Case B: Fetch HTML webpage (capped to 2 MB read)
    let agent = build_web_probe_agent(10);
    let mut resp = agent
        .get(page_url)
        .header("User-Agent", BROWSER_USER_AGENT)
        .call()?;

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
        .take(2 * 1024 * 1024)
        .read_to_end(&mut html_buf)?;
    let html = String::from_utf8_lossy(&html_buf);

    let (title, candidates) = extract_html_video_candidates(&html, page_url);
    if candidates.is_empty() {
        return Ok(None);
    }

    let head_agent = build_web_probe_agent(8);
    let probe_deadline = Instant::now() + PROBE_TIMEOUT;
    let mut verified: Vec<HtmlVideoCandidate> = Vec::new();
    for mut cand in candidates.into_iter().take(10) {
        if cancel.load(Ordering::Relaxed) || Instant::now() >= probe_deadline {
            break;
        }
        if verify_candidate_stream_head(&head_agent, &mut cand, page_url) {
            verified.push(cand);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }

    if verified.is_empty() {
        return Ok(None);
    }

    let ranked = rank_html_video_candidates(verified, page_url);
    log::info!(
        "Extracted {} verified direct video tier(s) from '{}' (title='{}')",
        ranked.len(),
        page_url,
        title
    );
    Ok(build_probe_info_from_direct_streams(page_url, title, ranked))
}

/// Download a verified direct HTTP `.mp4`/`.webm` stream extracted from a webpage URL with
/// live `MB` + `MB/s` progress, `< 1s` cancel latency, and Media Foundation ground-truth verification.
pub fn download_direct_web_stream<F>(
    stream: &DirectWebStream,
    out_dir: &Path,
    custom_name: Option<&str>,
    selected_tier: QualityTier,
    max_download_size_mb: Option<u64>,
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
        let actual_mb = stream.content_length as f64 / (1024.0 * 1024.0);
        let limit_mb = limit_bytes / (1024 * 1024);
        bail!(
            "This video ({actual_mb:.1} MB) exceeds your Max Download Size limit ({limit_mb} MB). Increase or remove the limit in Settings."
        );
    }

    std::fs::create_dir_all(out_dir)?;
    crate::config::check_destination_writable_and_space(out_dir, 64 * 1024 * 1024)?;

    let title = custom_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize_video_title)
        .unwrap_or_else(|| "Imported Video".to_string());
    let safe_stem = crate::config::sanitize_windows_filename(&title, "Imported_Video", 56);
    let ext = if stream.extension.is_empty() {
        "mp4"
    } else {
        stream.extension.as_str()
    };

    let mut final_path = out_dir.join(format!("{safe_stem}.{}", ext));
    if final_path.exists() {
        for n in 2..1000u32 {
            let cand = out_dir.join(format!("{safe_stem} ({n}).{ext}"));
            if !cand.exists() {
                final_path = cand;
                break;
            }
        }
    }
    let part_path = out_dir.join(format!(
        "{safe_stem}.{}.{}.part",
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));

    struct PartGuard(PathBuf);
    impl Drop for PartGuard {
        fn drop(&mut self) {
            if self.0.exists() {
                let _ = std::fs::remove_file(&self.0);
            }
        }
    }
    let _part_guard = PartGuard(part_path.clone());

    on_update(DownloadUpdate::Progress {
        fraction: 0.0,
        message: format!("Downloading {} stream...", selected_tier.label()),
    });

    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(12)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(1)))
        .max_redirects(8)
        .build()
        .into();

    let mut resp = agent
        .get(&stream.url)
        .header("User-Agent", BROWSER_USER_AGENT)
        .header("Referer", &stream.referer)
        .call()
        .map_err(|err| {
            log::warn!("Direct webpage stream request failed ({}): {err}", stream.url);
            anyhow::anyhow!("{}", crate::engine::discover::friendly_network_error(&err))
        })?;

    let total_bytes = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(stream.content_length);

    if let Some(limit_bytes) = max_bytes
        && total_bytes > limit_bytes
    {
        let actual_mb = total_bytes as f64 / (1024.0 * 1024.0);
        let limit_mb = limit_bytes / (1024 * 1024);
        bail!(
            "This video ({actual_mb:.1} MB) exceeds your Max Download Size limit ({limit_mb} MB). Increase or remove the limit in Settings."
        );
    }

    let mut reader = resp.body_mut().as_reader();
    let mut out_file = std::fs::File::create(&part_path)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut downloaded: u64 = 0;
    let start = Instant::now();
    let mut last_emit: Option<Instant> = None;
    let mut timeouts = 0u32;

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(out_file);
            on_update(DownloadUpdate::Cancelled);
            return Ok(());
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                timeouts = 0;
                downloaded += n as u64;
                if let Some(limit_bytes) = max_bytes
                    && downloaded > limit_bytes
                {
                    drop(out_file);
                    let limit_mb = limit_bytes / (1024 * 1024);
                    bail!(
                        "Video download exceeded your Max Download Size limit ({limit_mb} MB). Increase or remove the limit in Settings."
                    );
                }
                out_file.write_all(&buf[..n])?;
                if last_emit.is_none_or(|t| t.elapsed() >= Duration::from_millis(120)) {
                    let elapsed = start.elapsed().as_secs_f64().max(0.05);
                    let mb_s = (downloaded as f64 / elapsed) / (1024.0 * 1024.0);
                    let done_mb = downloaded as f64 / (1024.0 * 1024.0);
                    let (frac, msg) = if total_bytes > 0 {
                        let tot_mb = total_bytes as f64 / (1024.0 * 1024.0);
                        let f = (downloaded as f64 / total_bytes as f64).clamp(0.0, 1.0) as f32;
                        let pct = (f * 100.0).round() as u32;
                        (
                            f,
                            format!(
                                "Downloading ({}): {done_mb:.1} / {tot_mb:.1} MB ({pct}%) · {mb_s:.1} MB/s",
                                selected_tier.label()
                            ),
                        )
                    } else {
                        (
                            0.0,
                            format!(
                                "Downloading ({}): {done_mb:.1} MB · {mb_s:.1} MB/s",
                                selected_tier.label()
                            ),
                        )
                    };
                    on_update(DownloadUpdate::Progress {
                        fraction: frac,
                        message: msg,
                    });
                    last_emit = Some(Instant::now());
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                timeouts += 1;
                if timeouts >= 45 {
                    drop(out_file);
                    bail!("Connection timed out while downloading video. Please try again.");
                }
            }
            Err(err) => {
                drop(out_file);
                log::warn!("Direct stream read error: {err}");
                bail!("Connection interrupted while downloading video. Please try again.");
            }
        }
    }
    out_file.flush()?;
    drop(out_file);

    if downloaded < 16 * 1024 {
        bail!("Downloaded video stream was unexpectedly empty. Please try another link.");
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
        path,
        quality_label: specs.formatted_badge(),
        source_label: "Imported from Video URL".to_string(),
        kind: CustomWallpaperKind::YouTubeVideo,
    }));
    Ok(())
}

fn is_partial_download_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".part")
        || lower.ends_with(".ytdl")
        || lower.ends_with(".tmp")
        || lower.contains(".part-frag")
        || lower.contains(".part.")
}

fn cleanup_partial_downloads(dir: &Path, since: SystemTime) {
    let cutoff = since
        .checked_sub(Duration::from_secs(2))
        .unwrap_or(since);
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
                let _ = std::fs::remove_file(path);
            }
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
        assert!(f1080.contains(
            "bestvideo[height>=900][height<=1080][width>=900][fps<=61][ext=mp4][vcodec^=avc1]"
        ));
        assert!(f1080.contains("best[width>=900][width<=1080][height>=900][fps<=61][ext=mp4]"));
        assert!(f1080.contains("best[ext=mp4]/best"));

        let f4k = build_format_selector(2160, 60);
        assert!(
            f4k.contains("bestvideo[height>=1800][height<=2160][width>=1800][fps<=61][vcodec^=vp9]")
        );
        assert!(f4k.contains("bestvideo[height>=1800][height<=2160][width>=1800][ext=mp4]"));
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

        let args = build_download_args(
            "https://www.youtube.com/watch?v=k0VArOdAFOs",
            Path::new("."),
            "best",
            None,
        );
        assert!(args.windows(2).any(|w| w == ["--concurrent-fragments", "8"]));
        assert!(args.windows(2).any(|w| w == ["--buffer-size", "16K"]));
        assert!(args.windows(2).any(|w| w == ["--http-chunk-size", "10M"]));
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
}
