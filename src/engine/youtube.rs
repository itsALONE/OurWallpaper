use crate::config::{bin_dir, wallpapers_dir};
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

    /// Lower height bound for checking whether high-FPS (>30fps) streams exist for this tier.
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
}

#[derive(Debug, Clone)]
pub enum ProbeUpdate {
    Status(String),
    Progress { fraction: f32, message: String },
    Ready(VideoProbeInfo),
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

/// Validate that the user entered a plausible HTTP/HTTPS video URL.
pub fn validate_video_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Please paste a YouTube or video URL first.");
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        bail!("URL must start with https:// or http:// (e.g. https://www.youtube.com/watch?v=...)");
    }
    if trimmed.chars().any(|c| c.is_whitespace()) {
        bail!("URL cannot contain spaces.");
    }
    Ok(trimmed.to_string())
}

/// Build the dynamic format selector based on chosen max height (`480`..`2160`) and max FPS (`30` or `60`).
pub fn build_format_selector(max_height: u32, max_fps: u32) -> String {
    if max_height <= 1080 {
        format!(
            "bestvideo[height<={max_height}][fps<={max_fps}][ext=mp4][vcodec^=avc1]/\
             bestvideo[height<={max_height}][fps<={max_fps}][ext=mp4]/\
             bestvideo[height<={max_height}][fps<={max_fps}]/\
             best[height<={max_height}]"
        )
    } else {
        // 2K / 4K streams on YouTube are served as VP9 / AV1 (webm or mp4), both hardware-decoded on Win11.
        format!(
            "bestvideo[height<={max_height}][fps<={max_fps}][ext=mp4]/\
             bestvideo[height<={max_height}][fps<={max_fps}][ext=webm]/\
             bestvideo[height<={max_height}][fps<={max_fps}]"
        )
    }
}

/// Build download argument vector for the chosen resolution & frame rate.
pub fn build_download_args(
    url: &str,
    out_dir: &Path,
    tier: QualityTier,
    max_fps: u32,
) -> Vec<String> {
    let template = out_dir
        .join("%(title).60s [%(id)s].%(ext)s")
        .to_string_lossy()
        .to_string();
    let format_sel = build_format_selector(tier.height(), max_fps);

    vec![
        "-f".to_string(),
        format_sel,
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

/// Parse a download progress line into `(fraction 0..1, clean user-facing percentage message)`.
pub fn parse_download_progress(line: &str) -> Option<(f32, String)> {
    let trimmed = line.trim();
    if !trimmed.starts_with("[download]") {
        return None;
    }
    let rest = trimmed.strip_prefix("[download]")?.trim();
    let pct_idx = rest.find('%')?;
    let num_str = rest[..pct_idx].trim();
    let pct: f32 = num_str.parse().ok()?;
    let fraction = (pct / 100.0).clamp(0.0, 1.0);
    let rounded = pct.round().clamp(0.0, 100.0) as u32;
    Some((fraction, format!("Downloading video ({rounded}%)...")))
}

/// Parse video metadata JSON (`-J`) into available resolution tiers (`480p`..`4K`) and FPS capabilities.
pub fn parse_video_metadata_json(url: &str, json_str: &str) -> Result<VideoProbeInfo> {
    let root: serde_json::Value =
        serde_json::from_str(json_str).context("Failed to read video quality information")?;

    let title = root
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("YouTube Video")
        .to_string();

    let mut video_streams: Vec<(u32, f64)> = Vec::new();
    if let Some(formats) = root.get("formats").and_then(|v| v.as_array()) {
        for fmt in formats {
            let vcodec = fmt.get("vcodec").and_then(|v| v.as_str()).unwrap_or("");
            if vcodec.eq_ignore_ascii_case("none") {
                continue;
            }
            let height = fmt
                .get("height")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            if height == 0 {
                continue;
            }
            let fps = fmt
                .get("fps")
                .and_then(|v| v.as_f64())
                .unwrap_or(30.0);
            video_streams.push((height, fps));
        }
    }

    let max_height = video_streams
        .iter()
        .map(|(h, _)| *h)
        .max()
        .unwrap_or(0);

    let mut tiers = [TierAvailability {
        tier: QualityTier::P480,
        available: false,
        has_60fps: false,
    }; 5];

    for (idx, tier) in QualityTier::ALL.iter().copied().enumerate() {
        let target_h = tier.height();
        let available = max_height >= target_h;
        let has_60fps = available
            && video_streams.iter().any(|&(h, fps)| {
                h >= tier.bucket_min_height() && h <= target_h + 16 && fps > 30.5
            });
        tiers[idx] = TierAvailability {
            tier,
            available,
            has_60fps,
        };
    }

    // If a video is below 480p (e.g., vintage 360p), keep 480p enabled as a fallback cap so it stays downloadable.
    if !tiers.iter().any(|t| t.available) {
        tiers[0].available = true;
        tiers[0].has_60fps = video_streams.iter().any(|&(_, fps)| fps > 30.5);
    }

    // Auto-select the highest available resolution up to 1080p (falling back upward if somehow only >1080p exists).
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
    })
}

/// Silently search for an existing `yt-dlp.exe` across local app bin, PATH, WinGet, Scoop,
/// Chocolatey, and Python Scripts folders before ever making a network request.
pub fn find_existing_yt_dlp() -> Option<PathBuf> {
    // 1. %APPDATA%\OurWallpaper\bin\yt-dlp.exe (must be > 1 MB to reject corrupt/0-byte partials)
    let local = local_yt_dlp_path();
    if is_valid_binary(&local, MIN_LOCAL_BIN_BYTES) {
        return Some(local);
    }

    // 2. System PATH
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("yt-dlp.exe");
            if is_valid_binary(&candidate, 1) {
                return Some(candidate);
            }
        }
    }

    // 3. Common Windows package manager & Python locations
    if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
        let local_appdata = PathBuf::from(local_appdata);

        // WinGet Links
        let winget_link = local_appdata
            .join("Microsoft")
            .join("WinGet")
            .join("Links")
            .join("yt-dlp.exe");
        if is_valid_binary(&winget_link, 1) {
            return Some(winget_link);
        }

        // WinGet Packages (recursive 2-level scan)
        let winget_pkgs = local_appdata
            .join("Microsoft")
            .join("WinGet")
            .join("Packages");
        if let Some(found) = scan_for_file(&winget_pkgs, "yt-dlp.exe", 2) {
            return Some(found);
        }

        // %LOCALAPPDATA%\Programs\Python\*\Scripts\yt-dlp.exe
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

/// Locate the video engine silently, or download it cleanly with strict timeouts,
/// `.part` atomic rename, cancellation support, and zero developer jargon in UI messages.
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

/// Step 1: Probe available resolutions (`480p`..`4K`) and FPS (`30`/`60`) for a YouTube URL
/// with a strict 20-second timeout and instant cancellation support.
pub fn probe_video_qualities<F>(
    raw_url: &str,
    cancel: Arc<AtomicBool>,
    mut on_update: F,
) -> Result<()>
where
    F: FnMut(ProbeUpdate),
{
    let url = validate_video_url(raw_url)?;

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

    // Drain stdout and stderr concurrently so large JSON outputs never fill Windows pipe buffers.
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
            let _ = child.kill();
            let _ = child.wait();
            on_update(ProbeUpdate::Cancelled);
            return Ok(());
        }
        if start.elapsed() >= PROBE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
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
    on_update(ProbeUpdate::Ready(info));
    Ok(())
}

/// Step 2: Download the video in the user's chosen resolution & frame rate with live 0..100% progress
/// and instant cancellation support.
pub fn download_youtube_wallpaper<F>(
    raw_url: &str,
    tier: QualityTier,
    max_fps: u32,
    cancel: Arc<AtomicBool>,
    mut on_update: F,
) -> Result<()>
where
    F: FnMut(DownloadUpdate),
{
    let url = validate_video_url(raw_url)?;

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

    let out_dir = wallpapers_dir();
    std::fs::create_dir_all(&out_dir)
        .with_context(|| format!("Failed to create {}", out_dir.display()))?;

    let started_at = SystemTime::now();
    on_update(DownloadUpdate::Progress {
        fraction: 0.0,
        message: format!("Downloading video ({} {} FPS)...", tier.label(), max_fps),
    });

    let args = build_download_args(&url, &out_dir, tier, max_fps);
    let mut child = Command::new(&engine_path)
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
            let _ = child.kill();
            let _ = child.wait();
            cleanup_partial_downloads(&out_dir, started_at);
            on_update(DownloadUpdate::Cancelled);
            return Ok(());
        }

        match child.try_wait()? {
            Some(status) => break status,
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };

    let _ = out_handle.join();
    let stderr_lines = err_handle.join().unwrap_or_default();

    // Drain any final lines emitted right as process exited.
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
            .unwrap_or_else(|| "Unable to download video. Please try another quality or link.".to_string());
        bail!("Download failed: {err_tail}");
    }

    let resolved_path = final_path
        .filter(|p| p.is_file())
        .or_else(|| find_newest_video(&out_dir, started_at))
        .context("Download finished, but the saved video file could not be located.")?;

    let title = final_title.unwrap_or_else(|| {
        resolved_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("YouTube Wallpaper")
            .replace('_', " ")
    });

    on_update(DownloadUpdate::Status("Applying wallpaper...".to_string()));
    on_update(DownloadUpdate::Completed(DownloadedVideo {
        title,
        path: resolved_path,
        quality_label: format!("{} · {} FPS", tier.label(), max_fps),
    }));

    Ok(())
}

fn cleanup_partial_downloads(dir: &Path, since: SystemTime) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("part"))
                && let Ok(meta) = entry.metadata()
                && let Ok(modified) = meta.modified()
                && modified >= since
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
        assert!(validate_video_url("").is_err());
        assert!(validate_video_url("not-a-url").is_err());
        assert!(validate_video_url("https://youtube.com/watch?v=abc def").is_err());
    }

    #[test]
    fn builds_dynamic_format_selectors_for_hd_and_4k() {
        let f1080 = build_format_selector(1080, 60);
        assert!(f1080.contains("bestvideo[height<=1080][fps<=60][ext=mp4][vcodec^=avc1]"));
        assert!(f1080.contains("best[height<=1080]"));

        let f4k = build_format_selector(2160, 60);
        assert!(f4k.contains("bestvideo[height<=2160][fps<=60][ext=mp4]"));
        assert!(f4k.contains("bestvideo[height<=2160][fps<=60][ext=webm]"));
        assert!(!f4k.contains("avc1"));
    }

    #[test]
    fn parses_download_progress_cleanly_without_jargon() {
        let line = "[download]  47.8% of   24.50MiB at    6.12MiB/s ETA 00:02";
        let (frac, msg) = parse_download_progress(line).expect("should parse progress");
        assert!((frac - 0.478).abs() < 0.001);
        assert_eq!(msg, "Downloading video (48%)...");
        assert!(!msg.to_lowercase().contains("yt-dlp"));
        assert!(parse_download_progress("[info] Downloading 1 format(s)").is_none());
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
    fn parses_720p_30fps_only_metadata_defaults() {
        let sample = r#"{
            "title": "Calm Forest Rain",
            "formats": [
                {"vcodec": "avc1.4d401e", "height": 480, "fps": 30},
                {"vcodec": "avc1.4d401f", "height": 720, "fps": 30}
            ]
        }"#;

        let info = parse_video_metadata_json("https://www.youtube.com/watch?v=demo", sample)
            .expect("should parse 720p30 metadata");
        assert!(info.tier_info(QualityTier::P720).available);
        assert!(!info.tier_info(QualityTier::P720).has_60fps);
        assert!(!info.tier_info(QualityTier::P1080).available);
        assert!(!info.tier_info(QualityTier::P2160).available);
        assert_eq!(info.default_tier, QualityTier::P720);
        assert_eq!(info.default_fps, 30);
    }
}
