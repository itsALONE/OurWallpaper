use crate::config::{bin_dir, wallpapers_dir};
use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const YT_DLP_DOWNLOAD_URL: &str =
    "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
const FINAL_PATH_PREFIX: &str = "OURWALLPAPER_FILE:";
const FINAL_TITLE_PREFIX: &str = "OURWALLPAPER_TITLE:";

#[derive(Debug, Clone)]
pub struct DownloadedVideo {
    pub title: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub enum DownloadUpdate {
    Status(String),
    Progress { fraction: f32, message: String },
    Completed(DownloadedVideo),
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

/// Build the exact `yt-dlp.exe` argument vector targeting Windows Media Foundation H.264 MP4 playback.
pub fn build_yt_dlp_args(url: &str, out_dir: &Path) -> Vec<String> {
    let template = out_dir
        .join("%(title).60s [%(id)s].%(ext)s")
        .to_string_lossy()
        .to_string();

    vec![
        "-f".to_string(),
        "bestvideo[ext=mp4][vcodec^=avc1]/best[ext=mp4]".to_string(),
        "--no-playlist".to_string(),
        "--restrict-filenames".to_string(),
        "--no-simulate".to_string(),
        "--newline".to_string(),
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

/// Parse a `yt-dlp` progress line (e.g. `[download]  42.5% of   18.34MiB at    4.20MiB/s ETA 00:03`).
pub fn parse_yt_dlp_progress(line: &str) -> Option<(f32, String)> {
    let trimmed = line.trim();
    if !trimmed.starts_with("[download]") {
        return None;
    }
    let rest = trimmed.strip_prefix("[download]")?.trim();
    let pct_idx = rest.find('%')?;
    let num_str = rest[..pct_idx].trim();
    let pct: f32 = num_str.parse().ok()?;
    let fraction = (pct / 100.0).clamp(0.0, 1.0);
    Some((fraction, format!("Downloading video... {rest}")))
}

/// Locate `yt-dlp.exe` in `%APPDATA%\OurWallpaper\bin\yt-dlp.exe` or on system `PATH`.
pub fn find_existing_yt_dlp() -> Option<PathBuf> {
    let local = local_yt_dlp_path();
    if local.is_file() {
        return Some(local);
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("yt-dlp.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Ensure `yt-dlp.exe` is available, downloading the official release from GitHub on first use.
pub fn ensure_yt_dlp<F>(on_update: &mut F) -> Result<PathBuf>
where
    F: FnMut(DownloadUpdate),
{
    if let Some(existing) = find_existing_yt_dlp() {
        return Ok(existing);
    }

    let dest_dir = bin_dir();
    std::fs::create_dir_all(&dest_dir)
        .with_context(|| format!("Failed to create {}", dest_dir.display()))?;

    let dest = local_yt_dlp_path();
    let part = dest_dir.join("yt-dlp.exe.part");

    on_update(DownloadUpdate::Status(
        "First-time setup: downloading yt-dlp.exe from GitHub...".to_string(),
    ));

    let mut response = ureq::get(YT_DLP_DOWNLOAD_URL)
        .header("User-Agent", "OurWallpaper/0.1")
        .call()
        .context("Failed to download yt-dlp.exe from GitHub. Check your internet connection.")?;

    let total_bytes: Option<u64> = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    let mut reader = response.body_mut().as_reader();
    let mut file = std::fs::File::create(&part)
        .with_context(|| format!("Failed to create {}", part.display()))?;

    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = 0u64;
    let mut last_reported_pct = 0u32;

    loop {
        let n = reader
            .read(&mut buf)
            .context("Network error while downloading yt-dlp.exe")?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        downloaded += n as u64;

        if let Some(total) = total_bytes
            && total > 0
        {
            let frac = (downloaded as f64 / total as f64).clamp(0.0, 1.0) as f32;
            let pct = (frac * 100.0) as u32;
            if pct >= last_reported_pct + 4 || pct == 100 {
                last_reported_pct = pct;
                on_update(DownloadUpdate::Progress {
                    fraction: frac,
                    message: format!(
                        "Downloading yt-dlp.exe ({:.1} / {:.1} MB)...",
                        downloaded as f64 / (1024.0 * 1024.0),
                        total as f64 / (1024.0 * 1024.0)
                    ),
                });
            }
        }
    }

    file.flush()?;
    drop(file);

    if downloaded < 100_000 {
        let _ = std::fs::remove_file(&part);
        bail!("Downloaded yt-dlp.exe appears incomplete ({downloaded} bytes).");
    }

    std::fs::rename(&part, &dest)
        .with_context(|| format!("Failed to finalize {}", dest.display()))?;

    on_update(DownloadUpdate::Status(
        "yt-dlp.exe installed. Preparing video download...".to_string(),
    ));

    Ok(dest)
}

/// Download a YouTube (or yt-dlp supported) video as a Windows Media Foundation compatible MP4.
pub fn download_youtube_wallpaper<F>(raw_url: &str, mut on_update: F) -> Result<DownloadedVideo>
where
    F: FnMut(DownloadUpdate),
{
    let url = validate_video_url(raw_url)?;
    let yt_dlp = ensure_yt_dlp(&mut on_update)?;

    let out_dir = wallpapers_dir();
    std::fs::create_dir_all(&out_dir)
        .with_context(|| format!("Failed to create {}", out_dir.display()))?;

    let started_at = SystemTime::now();
    on_update(DownloadUpdate::Status(
        "Resolving best H.264 MP4 video stream...".to_string(),
    ));

    let args = build_yt_dlp_args(&url, &out_dir);
    let mut child = Command::new(&yt_dlp)
        .args(&args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to launch {}", yt_dlp.display()))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    // Drain stderr on a tiny helper thread so pipes never deadlock.
    let stderr_handle = std::thread::spawn(move || {
        let mut collected = Vec::new();
        if let Some(err_stream) = stderr {
            let reader = BufReader::new(err_stream);
            for line in reader.lines().map_while(Result::ok) {
                if !line.trim().is_empty() {
                    collected.push(line);
                }
            }
        }
        collected
    });

    let mut final_path: Option<PathBuf> = None;
    let mut final_title: Option<String> = None;

    if let Some(out_stream) = stdout {
        let reader = BufReader::new(out_stream);
        for line in reader.lines().map_while(Result::ok) {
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
            } else if let Some((fraction, message)) = parse_yt_dlp_progress(trimmed) {
                on_update(DownloadUpdate::Progress { fraction, message });
            } else if trimmed.starts_with("[info]") || trimmed.starts_with("[youtube]") {
                on_update(DownloadUpdate::Status(
                    "Fetching video metadata from YouTube...".to_string(),
                ));
            }
        }
    }

    let status = child.wait().context("Failed waiting on yt-dlp.exe")?;
    let stderr_lines = stderr_handle.join().unwrap_or_default();

    if !status.success() {
        let err_tail = stderr_lines
            .iter()
            .rev()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        if err_tail.is_empty() {
            bail!("yt-dlp exited with code {:?}. Verify the URL is public and valid.", status.code());
        } else {
            bail!("Video download failed: {err_tail}");
        }
    }

    let resolved_path = final_path
        .filter(|p| p.is_file())
        .or_else(|| find_newest_mp4(&out_dir, started_at))
        .context("Download completed, but the saved .mp4 file could not be located.")?;

    let title = final_title.unwrap_or_else(|| {
        resolved_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("YouTube Wallpaper")
            .replace('_', " ")
    });

    Ok(DownloadedVideo {
        title,
        path: resolved_path,
    })
}

fn find_newest_mp4(dir: &Path, since: SystemTime) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
            && let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
            && modified >= since.checked_sub(std::time::Duration::from_secs(5)).unwrap_or(since)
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
        assert!(validate_video_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ").is_ok());
        assert!(validate_video_url("https://youtu.be/dQw4w9WgXcQ").is_ok());
        assert!(validate_video_url("").is_err());
        assert!(validate_video_url("not-a-url").is_err());
        assert!(validate_video_url("https://youtube.com/watch?v=abc def").is_err());
    }

    #[test]
    fn builds_expected_h264_mp4_yt_dlp_arguments() {
        let dir = PathBuf::from(r"C:\Users\Test\AppData\Roaming\OurWallpaper\wallpapers");
        let args = build_yt_dlp_args("https://www.youtube.com/watch?v=abc123", &dir);
        assert!(args.contains(&"bestvideo[ext=mp4][vcodec^=avc1]/best[ext=mp4]".to_string()));
        assert!(args.contains(&"--no-playlist".to_string()));
        assert!(args.contains(&"--restrict-filenames".to_string()));
        assert!(args.contains(&"--no-simulate".to_string()));
        assert!(
            args.iter()
                .any(|a| a.ends_with(r"%(title).60s [%(id)s].%(ext)s"))
        );
    }

    #[test]
    fn parses_yt_dlp_progress_percentage() {
        let line = "[download]  47.8% of   24.50MiB at    6.12MiB/s ETA 00:02";
        let (frac, msg) = parse_yt_dlp_progress(line).expect("should parse progress");
        assert!((frac - 0.478).abs() < 0.001);
        assert!(msg.contains("47.8%"));
        assert!(parse_yt_dlp_progress("[info] Downloading 1 format(s)").is_none());
    }
}
