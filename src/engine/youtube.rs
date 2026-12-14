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
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MIN_LOCAL_BIN_BYTES: u64 = 1_000_000; // > 1 MB sanity check to reject corrupt/0-byte partials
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

#[derive(Debug, Clone)]
pub struct VideoProbeInfo {
    pub url: String,
    pub title: String,
    pub tiers: [TierAvailability; 5],
    pub default_tier: QualityTier,
    pub default_fps: u32,
    pub steam_workshop: Option<SteamWorkshopDetails>,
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
            "URL must start with https:// or http:// (e.g. YouTube, Steam Workshop, X, Instagram, TikTok)"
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
    let template = out_dir.join(file_tpl).to_string_lossy().to_string();

    vec![
        "-f".to_string(),
        format_sel.to_string(),
        "--concurrent-fragments".to_string(),
        "8".to_string(),
        "--buffer-size".to_string(),
        "16K".to_string(),
        "--http-chunk-size".to_string(),
        "10M".to_string(),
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
        "-o".to_string(),
        template,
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
    let part = dest_dir.join("yt-dlp.exe.part");
    let _ = std::fs::remove_file(&part);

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
        .timeout_per_read(Some(Duration::from_secs(60)))
        .max_redirects(10)
        .build()
        .new_agent();

    let mut response = agent
        .get(YT_DLP_DOWNLOAD_URL)
        .header("User-Agent", "OurWallpaper/0.1 (Windows)")
        .call()
        .context("Unable to prepare video engine. Please check your internet connection.")?;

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

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(&part);
            return Ok(BackendOutcome::Cancelled);
        }

        let n = reader
            .read(&mut buf)
            .context("Connection interrupted while preparing video engine.")?;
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
        let _ = std::fs::remove_file(&part);
        bail!("Video engine setup was incomplete ({downloaded} bytes). Please try again.");
    }

    if dest.exists() {
        let _ = std::fs::remove_file(&dest);
    }
    std::fs::rename(&part, &dest)
        .with_context(|| format!("Failed to finalize {}", dest.display()))?;

    log::info!(
        "Video engine installed successfully ({:.1} MB)",
        downloaded as f64 / (1024.0 * 1024.0)
    );

    Ok(BackendOutcome::Ready(dest))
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

    let mut child = Command::new(&engine_path)
        .args(["-J", "--no-playlist", "--no-warnings", &url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("Failed to start video quality check")?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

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
            kill_process_tree(&mut child);
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            on_update(ProbeUpdate::Cancelled);
            return Ok(());
        }
        if start.elapsed() >= PROBE_TIMEOUT {
            kill_process_tree(&mut child);
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            bail!("Timed out while checking video qualities (20s). Check the link and try again.");
        }
        match child.try_wait()? {
            Some(status) => break status,
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };

    let json_text = stdout_handle.join().unwrap_or_default();
    let err_text = stderr_handle.join().unwrap_or_default();

    if !exit_status.success() {
        let hint = err_text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("Please verify the video link is public and valid.");
        bail!("Could not read video qualities: {hint}");
    }

    let info = parse_video_metadata_json(&url, &json_text)?;
    on_update(ProbeUpdate::Ready(Box::new(info)));
    Ok(())
}

enum SingleDownloadOutcome {
    Downloaded { path: PathBuf, title: String },
    Cancelled,
}

fn execute_single_download<F>(
    engine_path: &Path,
    url: &str,
    out_dir: &Path,
    format_sel: &str,
    suffix: Option<&str>,
    cancel: &AtomicBool,
    on_update: &mut F,
) -> Result<SingleDownloadOutcome>
where
    F: FnMut(DownloadUpdate),
{
    let started_at = SystemTime::now();
    let args = build_download_args(url, out_dir, format_sel, suffix);
    let mut child = Command::new(engine_path)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("Failed to start video download")?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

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
            } else if let Some((fraction, message)) = parse_download_progress(trimmed) {
                on_update(DownloadUpdate::Progress { fraction, message });
            }
        }

        if cancel.load(Ordering::Relaxed) {
            kill_process_tree(&mut child);
            let _ = out_handle.join();
            let _ = err_handle.join();
            // Brief retry allows Windows to release handles from the terminated yt-dlp child tree.
            cleanup_partial_downloads(out_dir, started_at);
            std::thread::sleep(Duration::from_millis(60));
            cleanup_partial_downloads(out_dir, started_at);
            return Ok(SingleDownloadOutcome::Cancelled);
        }

        match child.try_wait()? {
            Some(status) => break status,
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
        }
    }

    if !exit_status.success() {
        let err_tail = stderr_lines
            .iter()
            .rev()
            .find(|l| !l.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| {
                "Unable to download video. Please try another quality or link.".to_string()
            });
        bail!("Download failed: {err_tail}");
    }

    let resolved_path = final_path
        .filter(|p| p.is_file())
        .or_else(|| find_newest_video(out_dir, started_at))
        .context("Download finished, but the saved video file could not be located.")?;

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
    let Ok(mut child) = Command::new(ffmpeg)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    else {
        return false;
    };

    loop {
        if cancel.load(Ordering::Relaxed) {
            kill_process_tree(&mut child);
            return false;
        }
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => return false,
        }
    }
}

/// Step 2: Download the video in the chosen resolution & FPS into `out_dir`, verify real Windows
/// Media Foundation decoding immediately, and fall back automatically to a compatible stream if needed.
pub fn download_youtube_wallpaper<F>(
    raw_url: &str,
    out_dir: &Path,
    custom_name: Option<&str>,
    tier: QualityTier,
    max_fps: u32,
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
        return download_steam_workshop_wallpaper(&details, out_dir, custom_name, cancel, on_update);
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

    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("Failed to create {}", out_dir.display()))?;

    let primary_sel = build_format_selector(tier.height(), max_fps);
    let mut selectors = vec![(primary_sel, None)];
    for (idx, fb) in build_fallback_format_selectors(tier.height(), max_fps)
        .into_iter()
        .enumerate()
    {
        selectors.push((fb, Some(format!("compat{}", idx + 1))));
    }

    let source_label = format!("Imported from {}", detect_source_platform(&url));
    let mut last_decode_err = String::new();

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
                log::warn!("Download attempt {} failed: {err}", attempt_idx + 1);
                last_decode_err = err.to_string();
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
                last_decode_err = dec_err.to_string();

                // If ffmpeg is available on system PATH, try instant lossless remux first (~50ms), then H.264 transcode.
                if attempt_idx == 0 && !cancel.load(Ordering::Relaxed) && find_ffmpeg_on_path().is_some() {
                    on_update(DownloadUpdate::Status(
                        "Preparing video for native hardware playback...".to_string(),
                    ));
                    if let Some(fixed_path) = try_remux_or_transcode_with_ffmpeg(&path, &cancel) {
                        let _ = std::fs::remove_file(&path);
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

    bail!(
        "This video stream could not be decoded on this PC ({last_decode_err}). Try 1080p or install the VP9/AV1 Video Extensions from Microsoft Store."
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
}
