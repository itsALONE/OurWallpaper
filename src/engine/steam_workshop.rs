use crate::config::{CustomWallpaperKind, bin_dir};
use crate::engine::scene3d::{
    PARALLAX_MANIFEST_FILENAME, ParallaxLayerSpec, ParallaxManifest, verify_gltf_loads,
};
use crate::engine::video::verify_video_decodes;
use crate::engine::youtube::{
    DownloadUpdate, DownloadedVideo, find_ffmpeg_on_path, sanitize_video_title,
    try_remux_or_transcode_with_ffmpeg,
};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const STEAM_API_FILE_DETAILS_URL: &str =
    "https://api.steampowered.com/ISteamRemoteStorage/GetPublishedFileDetails/v1/";
const STEAMCMD_ZIP_URL: &str =
    "https://steamcdn-a.akamaihd.net/client/installer/steamcmd.zip";
const MIN_STEAMCMD_BYTES: u64 = 100_000;
const MIN_VIDEO_BYTES: u64 = 4_096;
const STEAMCMD_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

const VIDEO_EXTENSIONS: &[&str] = &["mp4", "webm", "mkv", "mov", "avi"];
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkshopItemType {
    Video,
    Web,
    Scene,
}

impl WorkshopItemType {
    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "Video",
            Self::Web => "3D Web",
            Self::Scene => "3D Scene",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SteamWorkshopDetails {
    pub published_file_id: String,
    pub title: String,
    pub consumer_app_id: u32,
    pub file_size: u64,
    pub file_url: Option<String>,
    pub preview_url: Option<String>,
    pub tags: Vec<String>,
    pub resolution_label: Option<String>,
    pub item_type: WorkshopItemType,
}

impl SteamWorkshopDetails {
    /// Clean UI metadata badge, e.g. `Steam Workshop · Video · 3840×2160 · 153.0 MB` or `Steam Workshop · 3D Web · 12.4 MB`.
    pub fn badge_label(&self) -> String {
        let mut parts = vec![
            "Steam Workshop".to_string(),
            self.item_type.label().to_string(),
        ];
        if let Some(ref res) = self.resolution_label {
            parts.push(res.clone());
        }
        if self.file_size > 0 {
            let mb = self.file_size as f64 / (1024.0 * 1024.0);
            parts.push(format!("{mb:.1} MB"));
        }
        parts.join(" · ")
    }
}

/// Detect whether `url` points to a Steam Workshop item page.
pub fn is_steam_workshop_url(url: &str) -> bool {
    extract_steam_workshop_id(url).is_some()
}

/// Extract the numeric `publishedfileid` from:
/// - `https://steamcommunity.com/sharedfiles/filedetails/?id=<ID>`
/// - `https://steamcommunity.com/workshop/filedetails/?id=<ID>`
///
/// Supports optional `www.`, extra query params, or hash fragments.
pub fn extract_steam_workshop_id(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;

    let (host_part, rest) = without_scheme.split_once('/')?;
    let host_no_port = host_part.split(':').next().unwrap_or(host_part);
    let host_lower = host_no_port.to_ascii_lowercase();
    if host_lower != "steamcommunity.com" && host_lower != "www.steamcommunity.com" {
        return None;
    }

    let without_fragment = rest.split('#').next().unwrap_or(rest);
    let (path_part, query_part) = without_fragment.split_once('?')?;
    let path_lower = path_part.trim_end_matches('/').to_ascii_lowercase();
    if path_lower != "sharedfiles/filedetails" && path_lower != "workshop/filedetails" {
        return None;
    }

    for pair in query_part.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k.eq_ignore_ascii_case("id") {
            let id = v.trim().trim_end_matches('/');
            if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                return Some(id.to_string());
            }
        }
    }

    None
}

fn build_http_agent(read_timeout_secs: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();

    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(read_timeout_secs)))
        .max_redirects(10)
        .build()
        .new_agent()
}

fn json_value_to_u64(v: &serde_json::Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        Some(n)
    } else if let Some(s) = v.as_str() {
        s.trim().parse::<u64>().ok()
    } else {
        None
    }
}

fn extract_resolution_from_tags(tags: &[String]) -> Option<String> {
    for tag in tags {
        let t = tag.trim();
        let lower = t.to_ascii_lowercase();
        // Match patterns like `3840 x 2160`, `1920x1080`, `Dual 3840 x 1080`
        if let Some(x_idx) = lower.find('x') {
            let left_digits: String = lower[..x_idx]
                .trim_end()
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            let right_digits: String = lower[x_idx + 1..]
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect();
            if let (Ok(w), Ok(h)) = (left_digits.parse::<u32>(), right_digits.parse::<u32>())
                && (320..=16384).contains(&w)
                && (240..=16384).contains(&h)
            {
                return Some(format!("{w}×{h}"));
            }
        }
        if lower == "4k" || lower == "2160p" {
            return Some("4K".to_string());
        }
        if lower == "2k" || lower == "1440p" {
            return Some("2K".to_string());
        }
        if lower == "1080p" {
            return Some("1080p".to_string());
        }
    }
    None
}

/// Parse Valve's `ISteamRemoteStorage/GetPublishedFileDetails/v1/` JSON response.
pub fn parse_workshop_details_json(
    published_file_id: &str,
    json_str: &str,
) -> Result<SteamWorkshopDetails> {
    let root: serde_json::Value = serde_json::from_str(json_str)
        .context("Failed to read Steam Workshop details response.")?;

    let item = root
        .get("response")
        .and_then(|r| r.get("publishedfiledetails"))
        .and_then(|arr| arr.as_array())
        .and_then(|arr| arr.first())
        .context("Steam Workshop item details were missing from the response.")?;

    let result_code = item
        .get("result")
        .and_then(json_value_to_u64)
        .unwrap_or(0);
    if result_code != 1 {
        bail!("This Steam Workshop item was not found or is set to private.");
    }

    let id = item
        .get("publishedfileid")
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .unwrap_or_else(|| published_file_id.to_string());

    let raw_title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let title = {
        let cleaned = sanitize_video_title(raw_title);
        if cleaned == "Imported Video" && raw_title.trim().is_empty() {
            format!("Workshop Wallpaper {id}")
        } else {
            cleaned
        }
    };

    let consumer_app_id = item
        .get("consumer_app_id")
        .and_then(json_value_to_u64)
        .filter(|&v| v > 0)
        .or_else(|| {
            item.get("creator_app_id")
                .and_then(json_value_to_u64)
                .filter(|&v| v > 0)
        })
        .unwrap_or(0) as u32;

    if consumer_app_id == 0 {
        bail!("Steam Workshop item is missing its application ID.");
    }

    let file_size = item
        .get("file_size")
        .and_then(json_value_to_u64)
        .unwrap_or(0);

    let file_url = item
        .get("file_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(str::to_string);

    let preview_url = item
        .get("preview_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(str::to_string);

    let mut tags = Vec::new();
    if let Some(tag_arr) = item.get("tags").and_then(|v| v.as_array()) {
        for entry in tag_arr {
            if let Some(t) = entry.get("tag").and_then(|v| v.as_str()) {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    tags.push(trimmed.to_string());
                }
            }
        }
    }

    let description = item
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let has_video_tag = tags.iter().any(|t| {
        let lower = t.to_ascii_lowercase();
        lower == "video" || lower.contains("video")
    });
    let has_web_tag = tags
        .iter()
        .any(|t| t.eq_ignore_ascii_case("web"));
    let has_scene_tag = tags.iter().any(|t| {
        let lower = t.to_ascii_lowercase();
        lower == "scene" || lower == "preset" || lower == "application"
    });
    let desc_lower = description.to_ascii_lowercase();
    let item_type = if has_video_tag {
        WorkshopItemType::Video
    } else if has_web_tag || desc_lower.contains("type: web") {
        WorkshopItemType::Web
    } else if has_scene_tag || desc_lower.contains("type: scene") {
        WorkshopItemType::Scene
    } else {
        WorkshopItemType::Video
    };

    let resolution_label = extract_resolution_from_tags(&tags);

    Ok(SteamWorkshopDetails {
        published_file_id: id,
        title,
        consumer_app_id,
        file_size,
        file_url,
        preview_url,
        tags,
        resolution_label,
        item_type,
    })
}

/// Step 1: Look up public Steam Workshop item metadata without requiring any API key.
pub fn fetch_workshop_details(
    published_file_id: &str,
    cancel: &AtomicBool,
) -> Result<SteamWorkshopDetails> {
    if cancel.load(Ordering::Relaxed) {
        bail!("Cancelled");
    }

    let agent = build_http_agent(30);
    let body = format!("itemcount=1&publishedfileids[0]={published_file_id}");

    let mut resp = agent
        .post(STEAM_API_FILE_DETAILS_URL)
        .header("User-Agent", "OurWallpaper/0.1 (Windows)")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(body)
        .context("Unable to reach Steam Workshop. Please check your internet connection.")?;

    if cancel.load(Ordering::Relaxed) {
        bail!("Cancelled");
    }

    let json_text = resp
        .body_mut()
        .read_to_string()
        .context("Failed to read Steam Workshop metadata response.")?;

    parse_workshop_details_json(published_file_id, &json_text)
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn format_speed(bytes_per_sec: f64) -> String {
    let mb_s = bytes_per_sec / (1024.0 * 1024.0);
    if mb_s >= 0.1 {
        format!("{mb_s:.1} MB/s")
    } else if bytes_per_sec > 0.0 {
        format!("{:.0} KB/s", bytes_per_sec / 1024.0)
    } else {
        String::new()
    }
}

fn format_download_progress_msg(
    prefix: &str,
    done_bytes: u64,
    total_bytes: u64,
    bytes_per_sec: f64,
) -> (f32, String) {
    let done_mb = done_bytes as f64 / (1024.0 * 1024.0);
    let speed = format_speed(bytes_per_sec);

    if total_bytes > 0 {
        let total_mb = total_bytes as f64 / (1024.0 * 1024.0);
        let frac = (done_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0) as f32;
        let pct = (frac * 100.0).round().clamp(0.0, 100.0) as u32;
        let mut msg = format!("{prefix}: {done_mb:.1} MB / {total_mb:.1} MB ({pct}%)");
        if !speed.is_empty() {
            msg.push_str("  ·  ");
            msg.push_str(&speed);
        }
        (frac, msg)
    } else {
        let mut msg = format!("{prefix}: {done_mb:.1} MB");
        if !speed.is_empty() {
            msg.push_str("  ·  ");
            msg.push_str(&speed);
        }
        (0.0, msg)
    }
}

/// Stream-download an HTTP/HTTPS file to `dest` with live `MB` + `MB/s` progress and cancel support.
/// Returns `Ok(true)` if finished, `Ok(false)` if cancelled.
fn stream_download_file<F>(
    url: &str,
    dest: &Path,
    hint_total_bytes: u64,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<bool>
where
    F: FnMut(u64, u64, f64),
{
    let agent = build_http_agent(60);
    let mut response = agent
        .get(url)
        .header("User-Agent", "OurWallpaper/0.1 (Windows)")
        .call()
        .context("Unable to connect to download server.")?;

    let total_bytes = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(hint_total_bytes);

    let mut reader = response.body_mut().as_reader();
    let mut file = std::fs::File::create(dest)
        .with_context(|| format!("Failed to create {}", dest.display()))?;

    let mut buf = [0u8; 64 * 1024];
    let mut downloaded = 0u64;
    let started = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(dest);
            return Ok(false);
        }

        let n = reader
            .read(&mut buf)
            .context("Connection interrupted during download.")?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        downloaded += n as u64;

        if last_emit.elapsed() >= Duration::from_millis(80) {
            let elapsed = started.elapsed().as_secs_f64().max(0.05);
            on_progress(downloaded, total_bytes, downloaded as f64 / elapsed);
            last_emit = Instant::now();
        }
    }

    file.flush()?;
    let elapsed = started.elapsed().as_secs_f64().max(0.05);
    on_progress(downloaded, total_bytes.max(downloaded), downloaded as f64 / elapsed);
    Ok(true)
}

// =========================================================================
// Tier 2: Local Steam Library Discovery (`libraryfolders.vdf` + Registry)
// =========================================================================

fn read_steam_path_from_registry() -> Option<PathBuf> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::core::PCWSTR;

    let subkey: Vec<u16> = "Software\\Valve\\Steam\0".encode_utf16().collect();
    let value_name: Vec<u16> = "SteamPath\0".encode_utf16().collect();
    let mut hkey = HKEY::default();

    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }

        let mut data_type = REG_SZ;
        let mut buf_bytes = vec![0u8; 1024];
        let mut buf_len = buf_bytes.len() as u32;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut data_type),
            Some(buf_bytes.as_mut_ptr()),
            Some(&mut buf_len),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);

        if !ok || buf_len < 2 {
            return None;
        }

        let u16_len = (buf_len as usize) / 2;
        let wide: Vec<u16> = buf_bytes[..u16_len * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[lo, hi]| u16::from_le_bytes([lo, hi]))
            .take_while(|&w| w != 0)
            .collect();
        let s = String::from_utf16_lossy(&wide).replace('/', "\\");
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(PathBuf::from(trimmed))
        }
    }
}

/// Parse Steam's `libraryfolders.vdf` text to extract every library root path.
pub fn parse_library_folders_vdf(vdf_text: &str) -> Vec<PathBuf> {
    let mut libs = Vec::new();
    let mut seen = HashSet::new();

    for line in vdf_text.lines() {
        let mut tokens = Vec::new();
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '"' {
                let mut tok = String::new();
                while let Some(nc) = chars.next() {
                    if nc == '\\' {
                        if let Some(esc) = chars.next() {
                            tok.push(esc);
                        }
                    } else if nc == '"' {
                        break;
                    } else {
                        tok.push(nc);
                    }
                }
                tokens.push(tok);
            }
        }

        if tokens.len() >= 2 {
            let key = tokens[0].as_str();
            let val = tokens[1].trim();
            let is_path_entry = key.eq_ignore_ascii_case("path")
                || (key.bytes().all(|b| b.is_ascii_digit())
                    && (val.contains(":\\") || val.contains(":/")));
            if is_path_entry && !val.is_empty() {
                let normalized = val.replace('/', "\\");
                let dedup_key = normalized.to_ascii_lowercase();
                if seen.insert(dedup_key) {
                    libs.push(PathBuf::from(normalized));
                }
            }
        }
    }

    libs
}

fn push_unique_dir(roots: &mut Vec<PathBuf>, seen: &mut HashSet<String>, p: PathBuf) {
    if p.is_dir() {
        let key = p.to_string_lossy().to_ascii_lowercase();
        if seen.insert(key) {
            roots.push(p);
        }
    }
}

fn discover_steam_library_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();

    if let Some(reg_path) = read_steam_path_from_registry() {
        push_unique_dir(&mut roots, &mut seen, reg_path);
    }
    push_unique_dir(
        &mut roots,
        &mut seen,
        PathBuf::from(r"C:\Program Files (x86)\Steam"),
    );
    push_unique_dir(&mut roots, &mut seen, PathBuf::from(r"C:\Program Files\Steam"));

    let initial = roots.clone();
    for root in initial {
        let vdf_path = root.join("steamapps").join("libraryfolders.vdf");
        if let Ok(text) = std::fs::read_to_string(&vdf_path) {
            for lib in parse_library_folders_vdf(&text) {
                push_unique_dir(&mut roots, &mut seen, lib);
            }
        }
    }

    roots
}

fn find_local_steam_workshop_dir(consumer_app_id: u32, published_file_id: &str) -> Option<PathBuf> {
    for lib in discover_steam_library_roots() {
        let candidate = lib
            .join("steamapps")
            .join("workshop")
            .join("content")
            .join(consumer_app_id.to_string())
            .join(published_file_id);
        if candidate.is_dir()
            && std::fs::read_dir(&candidate)
                .ok()
                .and_then(|mut it| it.next())
                .is_some()
        {
            return Some(candidate);
        }
    }
    None
}

// =========================================================================
// Tier 3: Silent `steamcmd.exe` Discovery, Bootstrap & Anonymous Fetch
// =========================================================================

fn local_steamcmd_dir() -> PathBuf {
    bin_dir().join("steamcmd")
}

fn is_valid_file(path: &Path, min_bytes: u64) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() >= min_bytes)
        .unwrap_or(false)
}

pub fn find_existing_steamcmd() -> Option<PathBuf> {
    let app_bin = local_steamcmd_dir().join("steamcmd.exe");
    if is_valid_file(&app_bin, MIN_STEAMCMD_BYTES) {
        return Some(app_bin);
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("steamcmd.exe");
            if is_valid_file(&candidate, MIN_STEAMCMD_BYTES) {
                return Some(candidate);
            }
        }
    }

    let c_steamcmd = PathBuf::from(r"C:\steamcmd\steamcmd.exe");
    if is_valid_file(&c_steamcmd, MIN_STEAMCMD_BYTES) {
        return Some(c_steamcmd);
    }

    None
}

enum SteamCmdReady {
    Path(PathBuf),
    Cancelled,
}

fn ensure_steamcmd<F>(cancel: &AtomicBool, on_update: &mut F) -> Result<SteamCmdReady>
where
    F: FnMut(DownloadUpdate),
{
    if cancel.load(Ordering::Relaxed) {
        return Ok(SteamCmdReady::Cancelled);
    }
    if let Some(existing) = find_existing_steamcmd() {
        log::info!("Located existing Workshop downloader at {}", existing.display());
        return Ok(SteamCmdReady::Path(existing));
    }

    let dir = local_steamcmd_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create {}", dir.display()))?;

    let zip_part = dir.join("steamcmd.zip.part");
    let zip_path = dir.join("steamcmd.zip");
    let exe_part = dir.join("steamcmd.exe.part");
    let exe_path = dir.join("steamcmd.exe");
    let _ = std::fs::remove_file(&zip_part);
    let _ = std::fs::remove_file(&exe_part);

    log::info!(
        "No local SteamCMD binary found; downloading archive into {}",
        dir.display()
    );
    on_update(DownloadUpdate::Progress {
        fraction: 0.0,
        message: "Preparing Workshop downloader...".to_string(),
    });

    let completed = stream_download_file(STEAMCMD_ZIP_URL, &zip_part, 2_500_000, cancel, |done, total, _| {
        if total > 0 {
            let frac = (done as f64 / total as f64).clamp(0.0, 1.0) as f32;
            let pct = (frac * 100.0).round() as u32;
            on_update(DownloadUpdate::Progress {
                fraction: frac * 0.25,
                message: format!("Preparing Workshop downloader ({pct}%)..."),
            });
        }
    })?;

    if !completed {
        let _ = std::fs::remove_file(&zip_part);
        return Ok(SteamCmdReady::Cancelled);
    }

    if zip_path.exists() {
        let _ = std::fs::remove_file(&zip_path);
    }
    std::fs::rename(&zip_part, &zip_path)
        .with_context(|| format!("Failed to finalize {}", zip_path.display()))?;

    // Extract steamcmd.exe from the zip archive in pure Rust.
    {
        let f = std::fs::File::open(&zip_path)
            .with_context(|| format!("Failed to open {}", zip_path.display()))?;
        let mut archive = zip::ZipArchive::new(f)
            .context("Downloaded Workshop downloader archive was invalid.")?;

        let mut extracted = false;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            let name = entry.name()?.to_ascii_lowercase();
            if name == "steamcmd.exe" || name.ends_with("/steamcmd.exe") {
                let mut out = std::fs::File::create(&exe_part)?;
                std::io::copy(&mut entry, &mut out)?;
                out.flush()?;
                extracted = true;
                break;
            }
        }
        if !extracted {
            let _ = std::fs::remove_file(&zip_path);
            let _ = std::fs::remove_file(&exe_part);
            bail!("Workshop downloader archive did not contain the expected executable.");
        }
    }

    let _ = std::fs::remove_file(&zip_path);
    if !is_valid_file(&exe_part, MIN_STEAMCMD_BYTES) {
        let _ = std::fs::remove_file(&exe_part);
        bail!("Workshop downloader setup was incomplete. Please try again.");
    }

    if exe_path.exists() {
        let _ = std::fs::remove_file(&exe_path);
    }
    std::fs::rename(&exe_part, &exe_path)
        .with_context(|| format!("Failed to install {}", exe_path.display()))?;

    Ok(SteamCmdReady::Path(exe_path))
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&path));
            }
        }
    }
    total
}

fn parse_steamcmd_self_update_pct(line: &str) -> Option<u32> {
    // e.g. `Downloading update (12,345 of 42,000 KB)...`
    let lower = line.to_ascii_lowercase();
    let idx = lower.find("downloading update (")?;
    let inside = &lower[idx + "downloading update (".len()..];
    let end = inside.find(')')?;
    let body = &inside[..end];
    let (lhs, rhs) = body.split_once(" of ")?;
    let parse_num = |s: &str| -> Option<f64> {
        let digits: String = s
            .chars()
            .filter(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        digits.parse::<f64>().ok()
    };
    let done = parse_num(lhs)?;
    let total = parse_num(rhs)?;
    if total > 0.0 {
        Some(((done / total) * 100.0).round().clamp(0.0, 100.0) as u32)
    } else {
        None
    }
}

fn parse_steamcmd_success_path(line: &str) -> Option<PathBuf> {
    // e.g. `Success. Downloaded item 3737783343 to "C:\...\steamapps\workshop\content\4056970\3737783343" (160441796 bytes)`
    let idx = line.find("Success. Downloaded item ")?;
    let rest = &line[idx..];
    let to_idx = rest.find(" to \"")?;
    let after = &rest[to_idx + 5..];
    let end_quote = after.find('"')?;
    let p = after[..end_quote].trim();
    if p.is_empty() {
        None
    } else {
        Some(PathBuf::from(p))
    }
}

fn read_stream_chunks<R: Read>(mut reader: R, tx: std::sync::mpsc::Sender<String>) {
    let mut buf = [0u8; 4096];
    let mut current = String::new();
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        let chunk = String::from_utf8_lossy(&buf[..n]);
        for ch in chunk.chars() {
            if ch == '\n' || ch == '\r' {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    let _ = tx.send(trimmed.to_string());
                }
                current.clear();
            } else {
                current.push(ch);
            }
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        let _ = tx.send(trimmed.to_string());
    }
}

enum SteamCmdRunResult {
    Downloaded {
        content_dir: PathBuf,
        extra_cleanup_dirs: Vec<PathBuf>,
    },
    Cancelled,
}

fn download_via_steamcmd<F>(
    details: &SteamWorkshopDetails,
    temp_root: &Path,
    cancel: &AtomicBool,
    on_update: &mut F,
) -> Result<SteamCmdRunResult>
where
    F: FnMut(DownloadUpdate),
{
    let steamcmd_exe = match ensure_steamcmd(cancel, on_update)? {
        SteamCmdReady::Path(p) => p,
        SteamCmdReady::Cancelled => return Ok(SteamCmdRunResult::Cancelled),
    };
    let steamcmd_dir = steamcmd_exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(local_steamcmd_dir);

    let install_dir = temp_root.join("workshop_staging");
    std::fs::create_dir_all(&install_dir)?;

    let app_id_str = details.consumer_app_id.to_string();
    let item_id_str = details.published_file_id.clone();

    let watch_dirs = [
        install_dir
            .join("steamapps")
            .join("workshop")
            .join("downloads")
            .join(&app_id_str)
            .join(&item_id_str),
        install_dir
            .join("steamapps")
            .join("workshop")
            .join("content")
            .join(&app_id_str)
            .join(&item_id_str),
        steamcmd_dir
            .join("steamapps")
            .join("workshop")
            .join("downloads")
            .join(&app_id_str)
            .join(&item_id_str),
        steamcmd_dir
            .join("steamapps")
            .join("workshop")
            .join("content")
            .join(&app_id_str)
            .join(&item_id_str),
    ];

    // Up to 2 attempts: SteamCMD's very first run self-updates (~40 MB) and occasionally exits
    // before running the workshop command, so retry seamlessly once if a self-update occurred.
    for attempt in 0..2 {
        if cancel.load(Ordering::Relaxed) {
            return Ok(SteamCmdRunResult::Cancelled);
        }

        on_update(DownloadUpdate::Progress {
            fraction: 0.0,
            message: "Downloading Workshop wallpaper...".to_string(),
        });

        let mut child = Command::new(&steamcmd_exe)
            .current_dir(&steamcmd_dir)
            .args([
                "+force_install_dir",
                &install_dir.to_string_lossy(),
                "+login",
                "anonymous",
                "+app_info_update",
                "1",
                "+app_info_print",
                &app_id_str,
                "+workshop_download_item",
                &app_id_str,
                &item_id_str,
                "+quit",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .context("Failed to start Workshop downloader.")?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let tx_out = tx.clone();
        let out_handle = std::thread::spawn(move || {
            if let Some(s) = stdout {
                read_stream_chunks(s, tx_out);
            }
        });
        let err_handle = std::thread::spawn(move || {
            if let Some(s) = stderr {
                read_stream_chunks(s, tx);
            }
        });

        let mut saw_self_update = false;
        let mut saw_download_error = false;
        let mut saw_error_line: Option<String> = None;
        let mut parsed_success_path: Option<PathBuf> = None;
        let mut all_lines = Vec::new();

        let mut dl_started: Option<Instant> = None;
        let mut last_activity = Instant::now();
        let mut last_poll = Instant::now();
        let mut last_bytes = 0u64;

        loop {
            while let Ok(line) = rx.try_recv() {
                last_activity = Instant::now();
                log::debug!("[steamcmd] {line}");
                if let Some(pct) = parse_steamcmd_self_update_pct(&line) {
                    saw_self_update = true;
                    on_update(DownloadUpdate::Progress {
                        fraction: (pct as f32 / 100.0) * 0.25,
                        message: format!("Preparing Workshop downloader ({pct}%)..."),
                    });
                } else if line.contains("Updating Steam")
                    || line.contains("Checking for available updates")
                    || line.contains("Extracting package")
                    || line.contains("Installing update")
                {
                    saw_self_update = true;
                    on_update(DownloadUpdate::Status(
                        "Preparing Workshop downloader...".to_string(),
                    ));
                } else if line.contains("Downloading item ") {
                    if dl_started.is_none() {
                        dl_started = Some(Instant::now());
                    }
                    on_update(DownloadUpdate::Progress {
                        fraction: 0.0,
                        message: "Downloading Workshop wallpaper...".to_string(),
                    });
                } else if let Some(p) = parse_steamcmd_success_path(&line) {
                    parsed_success_path = Some(p);
                } else if is_steamcmd_error_line(&line) {
                    saw_download_error = true;
                    saw_error_line = Some(line.clone());
                }
                all_lines.push(line);
            }

            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                cleanup_steamcmd_item_dirs(&steamcmd_dir, &app_id_str, &item_id_str);
                return Ok(SteamCmdRunResult::Cancelled);
            }

            if last_poll.elapsed() >= Duration::from_millis(250) {
                last_poll = Instant::now();
                let current_bytes: u64 = watch_dirs.iter().map(|d| dir_size_bytes(d)).max().unwrap_or(0);
                if current_bytes > 0 {
                    if current_bytes != last_bytes {
                        last_activity = Instant::now();
                        last_bytes = current_bytes;
                    }
                    let start = *dl_started.get_or_insert_with(Instant::now);
                    let elapsed = start.elapsed().as_secs_f64().max(0.1);
                    let speed = current_bytes as f64 / elapsed;
                    let (frac, msg) = format_download_progress_msg(
                        "Downloading Workshop wallpaper",
                        current_bytes,
                        details.file_size,
                        speed,
                    );
                    on_update(DownloadUpdate::Progress {
                        fraction: frac,
                        message: msg,
                    });
                }
            }

            if last_activity.elapsed() >= STEAMCMD_IDLE_TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                cleanup_steamcmd_item_dirs(&steamcmd_dir, &app_id_str, &item_id_str);
                bail!("Workshop download timed out while waiting for Steam servers. Please try again.");
            }

            match child.try_wait()? {
                Some(_status) => break,
                None => std::thread::sleep(Duration::from_millis(60)),
            }
        }

        let _ = out_handle.join();
        let _ = err_handle.join();
        while let Ok(line) = rx.try_recv() {
            log::debug!("[steamcmd] {line}");
            if let Some(p) = parse_steamcmd_success_path(&line) {
                parsed_success_path = Some(p);
            } else if is_steamcmd_error_line(&line) {
                saw_download_error = true;
                saw_error_line = Some(line.clone());
            }
            all_lines.push(line);
        }

        let mut extra_cleanup = vec![
            steamcmd_dir
                .join("steamapps")
                .join("workshop")
                .join("downloads")
                .join(&app_id_str)
                .join(&item_id_str),
            steamcmd_dir
                .join("steamapps")
                .join("workshop")
                .join("content")
                .join(&app_id_str)
                .join(&item_id_str),
        ];

        // Locate downloaded folder from stdout path or standard staging/steamcmd locations.
        let candidates = [
            parsed_success_path.clone(),
            Some(
                install_dir
                    .join("steamapps")
                    .join("workshop")
                    .join("content")
                    .join(&app_id_str)
                    .join(&item_id_str),
            ),
            Some(
                steamcmd_dir
                    .join("steamapps")
                    .join("workshop")
                    .join("content")
                    .join(&app_id_str)
                    .join(&item_id_str),
            ),
        ];

        for cand in candidates.into_iter().flatten() {
            if cand.is_dir()
                && std::fs::read_dir(&cand)
                    .ok()
                    .and_then(|mut it| it.next())
                    .is_some()
            {
                if cand.starts_with(&steamcmd_dir) && !extra_cleanup.contains(&cand) {
                    extra_cleanup.push(cand.clone());
                }
                return Ok(SteamCmdRunResult::Downloaded {
                    content_dir: cand,
                    extra_cleanup_dirs: extra_cleanup,
                });
            }
        }

        if saw_download_error {
            log::warn!(
                "SteamCMD rejected Workshop download for app={} item={}: {}",
                details.consumer_app_id,
                details.published_file_id,
                saw_error_line.as_deref().unwrap_or("unknown error")
            );
            cleanup_steamcmd_item_dirs(&steamcmd_dir, &app_id_str, &item_id_str);
            bail!(
                "Steam requires owning this Workshop app — click Subscribe in Steam and OurWallpaper will import it automatically."
            );
        }

        if attempt == 0 && saw_self_update {
            log::info!("Workshop downloader completed initial self-update; retrying item download...");
            continue;
        }

        let tail = all_lines
            .iter()
            .rev()
            .find(|l| !l.trim().is_empty())
            .cloned()
            .unwrap_or_default();
        log::warn!(
            "Workshop download produced no files for app={} item={} (last output: {})",
            details.consumer_app_id,
            details.published_file_id,
            tail
        );
        cleanup_steamcmd_item_dirs(&steamcmd_dir, &app_id_str, &item_id_str);
        bail!(
            "Steam requires owning this Workshop app — click Subscribe in Steam and OurWallpaper will import it automatically."
        );
    }

    bail!("Unable to download this Steam Workshop wallpaper. Please try again.")
}

fn is_steamcmd_error_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    // Ignore VDF metadata lines printed by `+app_info_print`.
    if trimmed.starts_with('"') || trimmed.starts_with('{') || trimmed.starts_with('}') {
        return false;
    }
    trimmed.contains("ERROR! Download item")
        || trimmed.contains("Access Denied")
        || trimmed.contains("No subscription")
        || trimmed.contains("Account Logon Denied")
}

fn cleanup_steamcmd_item_dirs(steamcmd_dir: &Path, app_id: &str, item_id: &str) {
    let dl = steamcmd_dir
        .join("steamapps")
        .join("workshop")
        .join("downloads")
        .join(app_id)
        .join(item_id);
    let content = steamcmd_dir
        .join("steamapps")
        .join("workshop")
        .join("content")
        .join(app_id)
        .join(item_id);
    let _ = std::fs::remove_dir_all(dl);
    let _ = std::fs::remove_dir_all(content);
}

// =========================================================================
// Asset Discovery & Pure-Rust Wallpaper Engine `.pkg` Archive Unpacker
// Supports Video, 3D `.glb`/`.gltf`, Web (`index.html`), and `.png`/`.jpg`/`.tex` Parallax Layers
// =========================================================================

fn is_video_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| VIDEO_EXTENSIONS.iter().any(|v| ext.eq_ignore_ascii_case(v)))
}

fn is_video_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| VIDEO_EXTENSIONS.iter().any(|v| ext.eq_ignore_ascii_case(v)))
}

fn is_model_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("glb") || ext.eq_ignore_ascii_case("gltf"))
}

fn is_model_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("glb") || ext.eq_ignore_ascii_case("gltf"))
}

fn is_image_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| IMAGE_EXTENSIONS.iter().any(|v| ext.eq_ignore_ascii_case(v)))
}

fn is_image_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| IMAGE_EXTENSIONS.iter().any(|v| ext.eq_ignore_ascii_case(v)))
}

fn is_html_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

fn is_preview_filename(name: &str) -> bool {
    Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("preview") || stem.eq_ignore_ascii_case("thumbnail"))
}

fn read_u32_le<R: Read>(r: &mut R) -> Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

#[derive(Debug, Clone)]
struct PkgEntry {
    name: String,
    offset: u64,
    size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ExtractedPkgAssets {
    pub videos: Vec<PathBuf>,
    pub models: Vec<PathBuf>,
    pub web_entry: Option<PathBuf>,
    pub images: Vec<PathBuf>,
}

/// Extract an embedded standard PNG or JPEG payload out of a Wallpaper Engine `.tex` container.
fn extract_embedded_image_from_tex(bytes: &[u8]) -> Option<(&'static str, Vec<u8>)> {
    // Look for PNG signature (`\x89PNG\r\n\x1a\n`) through `IEND` chunk + 4-byte CRC.
    const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if let Some(start) = bytes.windows(PNG_SIG.len()).position(|w| w == PNG_SIG) {
        let slice = &bytes[start..];
        let end = slice
            .windows(4)
            .position(|w| w == b"IEND")
            .map(|p| (p + 8).min(slice.len()))
            .unwrap_or(slice.len());
        let candidate = &slice[..end];
        if image::load_from_memory(candidate).is_ok() {
            return Some(("png", candidate.to_vec()));
        }
    }

    // Look for JPEG SOI (`FF D8 FF`) through EOI (`FF D9`).
    if let Some(start) = bytes.windows(3).position(|w| w == [0xFF, 0xD8, 0xFF]) {
        let slice = &bytes[start..];
        let end = slice
            .windows(2)
            .rposition(|w| w == [0xFF, 0xD9])
            .map(|p| p + 2)
            .unwrap_or(slice.len());
        let candidate = &slice[..end];
        if image::load_from_memory(candidate).is_ok() {
            return Some(("jpg", candidate.to_vec()));
        }
    }

    None
}

fn sanitize_pkg_relative_path(raw: &str) -> PathBuf {
    let mut rel = PathBuf::new();
    for seg in raw.split(['/', '\\']) {
        let clean = seg.trim();
        if clean.is_empty() || clean == "." || clean == ".." {
            continue;
        }
        let safe: String = clean
            .chars()
            .map(|c| {
                if matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || c.is_control() {
                    '_'
                } else {
                    c
                }
            })
            .collect();
        if !safe.is_empty() {
            rel.push(safe);
        }
    }
    if rel.as_os_str().is_empty() {
        rel.push("asset.bin");
    }
    rel
}

/// Pure-Rust Wallpaper Engine `.pkg` (`PKGV0001` / `PKGV0002`) multi-asset extractor:
/// Parses the length-prefixed header table and unpacks embedded 3D models (`.glb`/`.gltf`),
/// videos (`.mp4`/`.webm`/`.mkv`/`.mov`/`.avi`), web assets (`index.html`), and layered
/// images (`.png`/`.jpg`/`.webp` + embedded PNG/JPEG payloads inside `.tex` files).
pub fn extract_assets_from_pkg(pkg_path: &Path, out_dir: &Path) -> Result<ExtractedPkgAssets> {
    let mut file = std::fs::File::open(pkg_path)
        .with_context(|| format!("Failed to open package {}", pkg_path.display()))?;
    let file_len = file.metadata()?.len();
    extract_assets_from_pkg_reader(&mut file, file_len, out_dir)
}

pub fn extract_assets_from_pkg_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    out_dir: &Path,
) -> Result<ExtractedPkgAssets> {
    let magic_len = read_u32_le(reader)? as usize;
    if !(4..=32).contains(&magic_len) {
        bail!("Unsupported package header length ({magic_len})");
    }
    let mut magic_buf = vec![0u8; magic_len];
    reader.read_exact(&mut magic_buf)?;
    let magic = std::str::from_utf8(&magic_buf).context("Package magic is not valid UTF-8")?;
    if !magic.starts_with("PKGV") {
        bail!("Not a valid Wallpaper Engine package (magic '{magic}')");
    }

    let entry_count = read_u32_le(reader)? as usize;
    if entry_count > 100_000 {
        bail!("Package entry count ({entry_count}) exceeds safety limit");
    }

    let mut entries = Vec::with_capacity(entry_count.min(1024));
    for _ in 0..entry_count {
        let name_len = read_u32_le(reader)? as usize;
        if name_len == 0 || name_len > 4096 {
            bail!("Invalid package entry name length ({name_len})");
        }
        let mut name_buf = vec![0u8; name_len];
        reader.read_exact(&mut name_buf)?;
        let name = String::from_utf8_lossy(&name_buf).into_owned();
        let offset = read_u32_le(reader)? as u64;
        let size = read_u32_le(reader)? as u64;
        entries.push(PkgEntry { name, offset, size });
    }

    let data_base = reader.stream_position()?;
    std::fs::create_dir_all(out_dir)?;

    let has_gltf_or_html = entries.iter().any(|e| {
        let lower = e.name.to_ascii_lowercase();
        lower.ends_with(".gltf") || lower.ends_with(".html") || lower.ends_with(".htm")
    });

    let mut assets = ExtractedPkgAssets::default();

    for entry in &entries {
        if entry.size == 0 {
            continue;
        }
        let lower = entry.name.to_ascii_lowercase();
        let is_vid = entry.size >= 1024 && is_video_name(&lower);
        let is_mdl = entry.size >= 64 && is_model_name(&lower);
        let is_img = entry.size >= 512 && is_image_name(&lower);
        let is_tex = entry.size >= 512 && lower.ends_with(".tex") && entry.size <= 32 * 1024 * 1024;
        let is_html = lower.ends_with(".html") || lower.ends_with(".htm");
        let is_companion = has_gltf_or_html
            && (lower.ends_with(".bin")
                || lower.ends_with(".js")
                || lower.ends_with(".mjs")
                || lower.ends_with(".css")
                || lower.ends_with(".json")
                || lower.ends_with(".wasm")
                || lower.ends_with(".glsl")
                || lower.ends_with(".svg"));

        if !(is_vid || is_mdl || is_img || is_tex || is_html || is_companion) {
            continue;
        }

        let abs_start = data_base
            .checked_add(entry.offset)
            .context("Package entry offset overflow")?;
        let abs_end = abs_start
            .checked_add(entry.size)
            .context("Package entry size overflow")?;
        if abs_end > file_len {
            continue;
        }

        reader.seek(SeekFrom::Start(abs_start))?;

        if is_tex {
            let mut raw = vec![0u8; entry.size as usize];
            if reader.read_exact(&mut raw).is_ok()
                && let Some((ext, img_bytes)) = extract_embedded_image_from_tex(&raw)
            {
                let mut rel = sanitize_pkg_relative_path(&entry.name);
                rel.set_extension(ext);
                let dest = out_dir.join(rel);
                if let Some(p) = dest.parent() {
                    let _ = std::fs::create_dir_all(p);
                }
                if std::fs::write(&dest, &img_bytes).is_ok() {
                    assets.images.push(dest);
                }
            }
            continue;
        }

        let rel = sanitize_pkg_relative_path(&entry.name);
        let dest = out_dir.join(rel);
        if let Some(p) = dest.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let mut out_file = std::fs::File::create(&dest)?;
        let mut limited = reader.take(entry.size);
        std::io::copy(&mut limited, &mut out_file)?;
        out_file.flush()?;

        if is_vid {
            assets.videos.push(dest);
        } else if is_mdl {
            assets.models.push(dest);
        } else if is_html {
            let prefer_index = lower.ends_with("index.html");
            if assets.web_entry.is_none() || prefer_index {
                assets.web_entry = Some(dest);
            }
        } else if is_img {
            assets.images.push(dest);
        }
    }

    Ok(assets)
}

#[derive(Debug, Clone)]
pub enum ResolvedWorkshopPayload {
    Video(PathBuf),
    Model3D {
        entry_path: PathBuf,
        source_dir: PathBuf,
        is_single_glb: bool,
    },
    Web3D {
        entry_html: PathBuf,
        root_dir: PathBuf,
    },
    Parallax3D {
        image_paths: Vec<PathBuf>,
    },
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<(PathBuf, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.is_dir() {
                collect_files_recursive(&path, out);
            } else if meta.is_file() {
                out.push((path, meta.len()));
            }
        }
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if src_path.is_file() {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn unpack_zip_to_dir(zip_path: &Path, out_dir: &Path) -> Result<bool> {
    let f = std::fs::File::open(zip_path)?;
    let Ok(mut archive) = zip::ZipArchive::new(f) else {
        return Ok(false);
    };
    std::fs::create_dir_all(out_dir)?;
    let mut extracted_any = false;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let raw_name = entry.name()?.into_owned();
        let rel = sanitize_pkg_relative_path(&raw_name);
        let dest = out_dir.join(rel);
        if let Some(p) = dest.parent() {
            let _ = std::fs::create_dir_all(p);
        }
        let mut out = std::fs::File::create(&dest)?;
        std::io::copy(&mut entry, &mut out)?;
        out.flush()?;
        extracted_any = true;
    }
    Ok(extracted_any)
}

/// Inspect a Workshop folder (including any `.pkg` or `.zip` archives inside it) and route to:
/// 1. Native Video (`.mp4`/`.webm`/`.mkv`/`.mov`/`.avi`)
/// 2. Native 3D Model (`.glb`/`.gltf`)
/// 3. Interactive WebGL / Three.js 3D Web Scene (`index.html` + assets)
/// 4. 2.5D/3D Multi-Layer Depth Parallax Scene (`.png`/`.jpg`/`.webp` or `.tex` image layers)
pub fn resolve_workshop_payload(
    root_dir: &Path,
    extract_dir: &Path,
    hint_type: WorkshopItemType,
) -> Result<ResolvedWorkshopPayload> {
    let mut files = Vec::new();
    collect_files_recursive(root_dir, &mut files);

    // Unpack any `.zip` archives first so their contents participate in normal discovery.
    let mut zip_dirs = Vec::new();
    for (idx, (path, len)) in files.iter().enumerate() {
        if *len >= 32
            && (path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
                || is_zip_magic(path))
        {
            let z_out = extract_dir.join(format!("zip_{idx}"));
            if unpack_zip_to_dir(path, &z_out).unwrap_or(false) {
                zip_dirs.push(z_out);
            }
        }
    }
    for zd in &zip_dirs {
        collect_files_recursive(zd, &mut files);
    }

    // Check for `project.json` Web entry hint (`"type": "web"`, `"file": "index.html"`).
    let mut project_web_html: Option<PathBuf> = None;
    for (path, _) in &files {
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("project.json"))
            && let Ok(text) = std::fs::read_to_string(path)
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
        {
            let ptype = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if ptype.eq_ignore_ascii_case("web")
                && let Some(file_rel) = val.get("file").and_then(|v| v.as_str())
            {
                let candidate = path
                    .parent()
                    .unwrap_or(root_dir)
                    .join(file_rel);
                if candidate.is_file() {
                    project_web_html = Some(candidate);
                }
            }
        }
    }

    // 1. If explicitly a `Web` item (or project.json says `web`) and `index.html` exists -> Web3D!
    let loose_html = project_web_html.or_else(|| {
        files
            .iter()
            .filter(|(p, _)| is_html_ext(p))
            .min_by_key(|(p, _)| {
                let is_index = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("index.html"));
                let depth = p.components().count();
                (!is_index, depth)
            })
            .map(|(p, _)| p.clone())
    });

    if hint_type == WorkshopItemType::Web
        && let Some(ref html_path) = loose_html
    {
        return Ok(ResolvedWorkshopPayload::Web3D {
            root_dir: html_path.parent().unwrap_or(root_dir).to_path_buf(),
            entry_html: html_path.clone(),
        });
    }

    // 2. Loose video files (largest non-preview video first)
    let mut videos: Vec<(PathBuf, u64)> = files
        .iter()
        .filter(|(p, len)| *len >= MIN_VIDEO_BYTES && is_video_ext(p))
        .cloned()
        .collect();
    if !videos.is_empty() {
        videos.sort_by(|a, b| {
            let a_prev = is_preview_filename(&a.0.to_string_lossy());
            let b_prev = is_preview_filename(&b.0.to_string_lossy());
            a_prev.cmp(&b_prev).then_with(|| b.1.cmp(&a.1))
        });
        return Ok(ResolvedWorkshopPayload::Video(videos[0].0.clone()));
    }

    // 3. Loose 3D models (`.glb` / `.gltf`, largest first)
    let mut models: Vec<(PathBuf, u64)> = files
        .iter()
        .filter(|(p, len)| *len >= 64 && is_model_ext(p))
        .cloned()
        .collect();
    if !models.is_empty() {
        models.sort_by_key(|a| std::cmp::Reverse(a.1));
        let entry = models[0].0.clone();
        let is_glb = entry
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("glb"));
        return Ok(ResolvedWorkshopPayload::Model3D {
            source_dir: entry.parent().unwrap_or(root_dir).to_path_buf(),
            entry_path: entry,
            is_single_glb: is_glb,
        });
    }

    // 4. Loose HTML5 / Three.js `index.html`
    if let Some(html_path) = loose_html {
        return Ok(ResolvedWorkshopPayload::Web3D {
            root_dir: html_path.parent().unwrap_or(root_dir).to_path_buf(),
            entry_html: html_path,
        });
    }

    // 5. Unpack Wallpaper Engine `.pkg` archives (scanning for 3D models, videos, web, and image/.tex layers!)
    let mut pkgs: Vec<(PathBuf, u64)> = files
        .iter()
        .filter(|(p, len)| {
            *len >= 32
                && (p
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("pkg"))
                    || is_pkg_magic(p))
        })
        .cloned()
        .collect();
    pkgs.sort_by_key(|a| std::cmp::Reverse(a.1));

    let mut collected_images: Vec<PathBuf> = Vec::new();
    for (idx, (pkg_path, _)) in pkgs.iter().enumerate() {
        let pkg_out = extract_dir.join(format!("pkg_{idx}"));
        match extract_assets_from_pkg(pkg_path, &pkg_out) {
            Ok(mut pkg_assets) => {
                if !pkg_assets.videos.is_empty() {
                    pkg_assets.videos.sort_by(|a, b| {
                        let sa = std::fs::metadata(a).map(|m| m.len()).unwrap_or(0);
                        let sb = std::fs::metadata(b).map(|m| m.len()).unwrap_or(0);
                        is_preview_filename(&a.to_string_lossy())
                            .cmp(&is_preview_filename(&b.to_string_lossy()))
                            .then_with(|| sb.cmp(&sa))
                    });
                    return Ok(ResolvedWorkshopPayload::Video(pkg_assets.videos[0].clone()));
                }
                if !pkg_assets.models.is_empty() {
                    let entry = pkg_assets.models[0].clone();
                    let is_glb = entry
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("glb"));
                    return Ok(ResolvedWorkshopPayload::Model3D {
                        source_dir: entry.parent().unwrap_or(&pkg_out).to_path_buf(),
                        entry_path: entry,
                        is_single_glb: is_glb,
                    });
                }
                if let Some(html_path) = pkg_assets.web_entry {
                    return Ok(ResolvedWorkshopPayload::Web3D {
                        root_dir: html_path.parent().unwrap_or(&pkg_out).to_path_buf(),
                        entry_html: html_path,
                    });
                }
                collected_images.extend(pkg_assets.images);
            }
            Err(err) => {
                log::warn!("Skipping unreadable .pkg '{}': {err}", pkg_path.display());
            }
        }
    }

    // Also include any loose non-preview high-res images in the Workshop folder (if `.pkg` had none)
    for (p, len) in &files {
        if *len >= 4096 && is_image_ext(p) && !is_preview_filename(&p.to_string_lossy()) {
            collected_images.push(p.clone());
        }
    }

    // 6. Assemble readable background/foreground images into a 2.5D/3D Multi-Layer Parallax Scene!
    let mut ranked_layers: Vec<(PathBuf, u64, bool)> = Vec::new();
    for img_path in collected_images {
        if is_preview_filename(&img_path.to_string_lossy()) {
            continue;
        }
        if let Ok(img) = image::open(&img_path) {
            let (w, h) = (img.width() as u64, img.height() as u64);
            if w >= 256 && h >= 128 {
                let rgba = img.to_rgba8();
                let total_px = (w * h).max(1);
                let transparent_px = rgba
                    .pixels()
                    .step_by(17)
                    .filter(|p| p.0[3] < 245)
                    .count() as u64;
                let has_alpha_cutout = transparent_px * 17 * 20 > total_px; // >5% transparent => foreground layer
                ranked_layers.push((img_path, w * h, has_alpha_cutout));
            }
        }
    }

    if !ranked_layers.is_empty() {
        // Background opaque largest layers first, alpha-cutout foreground layers on top!
        ranked_layers.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| b.1.cmp(&a.1)));
        let layer_paths: Vec<PathBuf> = ranked_layers.into_iter().take(6).map(|(p, _, _)| p).collect();
        return Ok(ResolvedWorkshopPayload::Parallax3D {
            image_paths: layer_paths,
        });
    }

    bail!(
        "This Steam Workshop package uses proprietary compiled shaders with no usable video, 3D model, web scene, or image layers."
    )
}

fn is_zip_magic(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut hdr = [0u8; 4];
    f.read_exact(&mut hdr).is_ok() && hdr == [b'P', b'K', 0x03, 0x04]
}

fn is_pkg_magic(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut hdr = [0u8; 8];
    f.read_exact(&mut hdr).is_ok() && &hdr[4..8] == b"PKGV"
}

fn sanitize_windows_filename_stem(raw: &str, fallback: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        let forbidden = matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || ch.is_control();
        if forbidden {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    let collapsed: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let truncated: String = trimmed.chars().take(60).collect();
    let final_stem = truncated.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if final_stem.is_empty() {
        fallback.to_string()
    } else {
        final_stem.to_string()
    }
}

fn copy_file_atomic(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let part = dst.with_extension("part");
    let _ = std::fs::remove_file(&part);
    std::fs::copy(src, &part)
        .with_context(|| format!("Failed to save wallpaper to {}", dst.display()))?;
    if dst.exists() {
        let _ = std::fs::remove_file(dst);
    }
    std::fs::rename(&part, dst)
        .with_context(|| format!("Failed to finalize {}", dst.display()))?;
    Ok(())
}

/// Multi-source 3-tier Steam Workshop video downloader:
/// 1. Tier 1: Direct Steam CDN (`file_url`) if provided by `GetPublishedFileDetails`.
/// 2. Tier 2: Local Steam Workshop cache check (`libraryfolders.vdf` + standard Steam install).
/// 3. Tier 3: Silent `steamcmd.exe` anonymous Workshop fetch.
///
/// Extracts loose or `.pkg`-embedded videos, verifies Windows Media Foundation frame-0 decode,
/// saves cleanly into `out_dir`, and cleans up all temporary files.
pub fn download_steam_workshop_wallpaper<F>(
    details: &SteamWorkshopDetails,
    out_dir: &Path,
    custom_name: Option<&str>,
    cancel: Arc<AtomicBool>,
    mut on_update: F,
) -> Result<()>
where
    F: FnMut(DownloadUpdate),
{
    if cancel.load(Ordering::Relaxed) {
        on_update(DownloadUpdate::Cancelled);
        return Ok(());
    }

    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("Failed to create {}", out_dir.display()))?;

    let temp_root = std::env::temp_dir().join(format!(
        "ourwallpaper_workshop_{}_{}",
        std::process::id(),
        details.published_file_id
    ));
    let _ = std::fs::remove_dir_all(&temp_root);
    std::fs::create_dir_all(&temp_root)?;
    let _temp_guard = TempDirGuard(temp_root.clone());

    let extract_dir = temp_root.join("extracted");
    std::fs::create_dir_all(&extract_dir)?;

    let mut extra_cleanup_dirs: Vec<PathBuf> = Vec::new();
    let mut source_dir: Option<PathBuf> = None;

    // Tier 1: Direct Steam CDN (`file_url`)
    if let Some(ref cdn_url) = details.file_url {
        log::info!(
            "Steam Workshop {}: attempting Tier 1 direct CDN download",
            details.published_file_id
        );
        let direct_dir = temp_root.join("cdn");
        std::fs::create_dir_all(&direct_dir)?;

        let url_ext = cdn_url
            .split('?')
            .next()
            .and_then(|u| Path::new(u).extension())
            .and_then(|e| e.to_str())
            .filter(|e| e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or("bin");
        let raw_file = direct_dir.join(format!("workshop_item.{url_ext}"));

        on_update(DownloadUpdate::Progress {
            fraction: 0.0,
            message: "Downloading Workshop wallpaper...".to_string(),
        });

        match stream_download_file(cdn_url, &raw_file, details.file_size, &cancel, |done, total, speed| {
            let (frac, msg) =
                format_download_progress_msg("Downloading Workshop wallpaper", done, total, speed);
            on_update(DownloadUpdate::Progress {
                fraction: frac,
                message: msg,
            });
        }) {
            Ok(false) => {
                on_update(DownloadUpdate::Cancelled);
                return Ok(());
            }
            Ok(true) => {
                // Rename untyped CDN payloads if they start with PKGV magic so the scanner unpacks them.
                if url_ext.eq_ignore_ascii_case("bin") && is_pkg_magic(&raw_file) {
                    let pkg_renamed = direct_dir.join("workshop_item.pkg");
                    let _ = std::fs::rename(&raw_file, &pkg_renamed);
                }
                source_dir = Some(direct_dir);
            }
            Err(err) => {
                log::warn!(
                    "Tier 1 direct Steam CDN download failed ({err}); falling back to local cache / Workshop fetch"
                );
            }
        }
    }

    // Tier 2: Local Steam Workshop cache check
    if source_dir.is_none()
        && let Some(local_cache) =
            find_local_steam_workshop_dir(details.consumer_app_id, &details.published_file_id)
    {
        log::info!(
            "Steam Workshop {}: found in local Steam cache at {}",
            details.published_file_id,
            local_cache.display()
        );
        on_update(DownloadUpdate::Status(
            "Importing from local Steam library...".to_string(),
        ));
        source_dir = Some(local_cache);
    }

    // Tier 3: Silent SteamCMD anonymous Workshop fetch
    if source_dir.is_none() {
        log::info!(
            "Steam Workshop {}: fetching via Tier 3 anonymous Workshop download (app={})",
            details.published_file_id,
            details.consumer_app_id
        );
        match download_via_steamcmd(details, &temp_root, &cancel, &mut on_update)? {
            SteamCmdRunResult::Cancelled => {
                on_update(DownloadUpdate::Cancelled);
                return Ok(());
            }
            SteamCmdRunResult::Downloaded {
                content_dir,
                extra_cleanup_dirs: extra,
            } => {
                extra_cleanup_dirs = extra;
                source_dir = Some(content_dir);
            }
        }
    }

    let cleanup_extra = || {
        for d in &extra_cleanup_dirs {
            let _ = std::fs::remove_dir_all(d);
        }
    };

    if cancel.load(Ordering::Relaxed) {
        cleanup_extra();
        on_update(DownloadUpdate::Cancelled);
        return Ok(());
    }

    let content_dir = match source_dir {
        Some(d) => d,
        None => {
            cleanup_extra();
            bail!("Unable to download this Steam Workshop wallpaper.");
        }
    };

    // Extract & route the Workshop payload (Video / 3D .glb/.gltf / 3D Web / 3D Parallax Scene).
    on_update(DownloadUpdate::Status(
        "Unpacking Workshop wallpaper...".to_string(),
    ));
    let payload = match resolve_workshop_payload(&content_dir, &extract_dir, details.item_type) {
        Ok(p) => p,
        Err(err) => {
            cleanup_extra();
            return Err(err);
        }
    };

    let display_title = custom_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(sanitize_video_title)
        .unwrap_or_else(|| sanitize_video_title(&details.title));
    let stem = sanitize_windows_filename_stem(&display_title, "Steam_Workshop_Wallpaper");

    match payload {
        ResolvedWorkshopPayload::Video(mut video_path) => {
            on_update(DownloadUpdate::Status(
                "Verifying video playback...".to_string(),
            ));
            let mut decoded_dims = verify_video_decodes(&video_path.to_string_lossy());
            if decoded_dims.is_err() && find_ffmpeg_on_path().is_some() {
                on_update(DownloadUpdate::Status(
                    "Preparing video for native hardware playback...".to_string(),
                ));
                let staged_copy = extract_dir.join(
                    video_path
                        .file_name()
                        .unwrap_or_else(|| std::ffi::OsStr::new("workshop_video.mp4")),
                );
                let ffmpeg_input = if video_path.starts_with(&temp_root) {
                    video_path.clone()
                } else if std::fs::copy(&video_path, &staged_copy).is_ok() {
                    staged_copy
                } else {
                    video_path.clone()
                };
                if let Some(fixed) = try_remux_or_transcode_with_ffmpeg(&ffmpeg_input, &cancel) {
                    let check = verify_video_decodes(&fixed.to_string_lossy());
                    if check.is_ok() {
                        video_path = fixed;
                        decoded_dims = check;
                    }
                }
            }

            if cancel.load(Ordering::Relaxed) {
                cleanup_extra();
                on_update(DownloadUpdate::Cancelled);
                return Ok(());
            }

            let (w, h, decoder_desc) = match decoded_dims {
                Ok(res) => res,
                Err(err) => {
                    cleanup_extra();
                    bail!("This Steam Workshop video could not be decoded on this PC ({err}).");
                }
            };

            let ext = video_path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("mp4")
                .to_ascii_lowercase();
            let dest_path =
                out_dir.join(format!("{stem} [steam_{}].{ext}", details.published_file_id));

            copy_file_atomic(&video_path, &dest_path)?;
            cleanup_extra();

            log::info!(
                "Imported Steam Workshop video {} ('{}') -> {} ({}x{} via {})",
                details.published_file_id,
                display_title,
                dest_path.display(),
                w,
                h,
                decoder_desc
            );

            on_update(DownloadUpdate::Status("Applying wallpaper...".to_string()));
            on_update(DownloadUpdate::Completed(DownloadedVideo {
                title: display_title,
                path: dest_path,
                quality_label: format!("{w}×{h}"),
                source_label: "Imported from Steam Workshop".to_string(),
                kind: CustomWallpaperKind::YouTubeVideo,
            }));
        }
        ResolvedWorkshopPayload::Model3D {
            entry_path,
            source_dir: model_dir,
            is_single_glb,
        } => {
            on_update(DownloadUpdate::Status("Validating 3D model...".to_string()));
            let (meshes, tris) = match verify_gltf_loads(&entry_path.to_string_lossy()) {
                Ok(stats) => stats,
                Err(err) => {
                    cleanup_extra();
                    bail!("This Steam Workshop 3D model could not be loaded ({err}).");
                }
            };

            let dest_path = if is_single_glb {
                let p = out_dir.join(format!("{stem} [steam_3d_{}].glb", details.published_file_id));
                copy_file_atomic(&entry_path, &p)?;
                p
            } else {
                let target_dir =
                    out_dir.join(format!("{stem} [steam_3d_{}]", details.published_file_id));
                let _ = std::fs::remove_dir_all(&target_dir);
                copy_dir_recursive(&model_dir, &target_dir)?;
                let entry_name = entry_path
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("scene.gltf"));
                target_dir.join(entry_name)
            };
            cleanup_extra();

            log::info!(
                "Imported Steam Workshop 3D model {} ('{}') -> {} ({meshes} meshes, {tris} tris)",
                details.published_file_id,
                display_title,
                dest_path.display()
            );

            on_update(DownloadUpdate::Status("Applying 3D wallpaper...".to_string()));
            on_update(DownloadUpdate::Completed(DownloadedVideo {
                title: display_title,
                path: dest_path,
                quality_label: format!("3D · {tris} tris"),
                source_label: "3D Model · Steam Workshop".to_string(),
                kind: CustomWallpaperKind::Scene3D,
            }));
        }
        ResolvedWorkshopPayload::Web3D {
            entry_html,
            root_dir: web_root,
        } => {
            let target_dir =
                out_dir.join(format!("{stem} [steam_web_{}]", details.published_file_id));
            let _ = std::fs::remove_dir_all(&target_dir);
            copy_dir_recursive(&web_root, &target_dir)?;
            let rel_html = entry_html
                .strip_prefix(&web_root)
                .unwrap_or_else(|_| Path::new("index.html"));
            let dest_html = target_dir.join(rel_html);
            cleanup_extra();

            log::info!(
                "Imported Steam Workshop 3D Web scene {} ('{}') -> {}",
                details.published_file_id,
                display_title,
                dest_html.display()
            );

            on_update(DownloadUpdate::Status(
                "Applying 3D Web wallpaper...".to_string(),
            ));
            on_update(DownloadUpdate::Completed(DownloadedVideo {
                title: display_title,
                path: dest_html,
                quality_label: "3D WebGL".to_string(),
                source_label: "3D Web · Steam Workshop".to_string(),
                kind: CustomWallpaperKind::Web3D,
            }));
        }
        ResolvedWorkshopPayload::Parallax3D { image_paths } => {
            let target_dir =
                out_dir.join(format!("{stem} [steam_scene_{}]", details.published_file_id));
            let _ = std::fs::remove_dir_all(&target_dir);
            std::fs::create_dir_all(&target_dir)?;

            let count = image_paths.len().max(1);
            let mut layer_specs = Vec::with_capacity(image_paths.len());
            for (idx, src_img) in image_paths.iter().enumerate() {
                let ext = src_img
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("png")
                    .to_ascii_lowercase();
                let fname = format!("layer_{idx:02}.{ext}");
                let dst_img = target_dir.join(&fname);
                std::fs::copy(src_img, &dst_img)?;
                let t = if count == 1 {
                    0.5
                } else {
                    idx as f32 / (count - 1) as f32
                };
                layer_specs.push(ParallaxLayerSpec {
                    path: fname,
                    depth: 0.18 + t * 0.78,
                    scale: 1.08 + t * 0.10,
                });
            }

            let manifest = ParallaxManifest {
                layers: layer_specs,
            };
            let manifest_path = target_dir.join(PARALLAX_MANIFEST_FILENAME);
            let json = serde_json::to_string_pretty(&manifest)?;
            crate::config::atomic_write_text(&manifest_path, &json)?;
            cleanup_extra();

            log::info!(
                "Imported Steam Workshop 3D Parallax Scene {} ('{}') -> {} ({} layers)",
                details.published_file_id,
                display_title,
                manifest_path.display(),
                image_paths.len()
            );

            on_update(DownloadUpdate::Status(
                "Applying 3D Parallax Scene...".to_string(),
            ));
            on_update(DownloadUpdate::Completed(DownloadedVideo {
                title: display_title,
                path: manifest_path,
                quality_label: format!("3D Parallax · {} layers", image_paths.len()),
                source_label: "3D Parallax · Steam Workshop".to_string(),
                kind: CustomWallpaperKind::Parallax3D,
            }));
        }
    }

    Ok(())
}

/// CLI live verification helper (`ourwallpaper.exe --test-steam-workshop <URL>`):
/// Probes the Workshop item via Steam's public Web API, runs the 3-tier download/extraction
/// pipeline into a temporary directory, verifies frame-0 Media Foundation decoding, and
/// cleans up all temporary files afterward.
pub fn run_steam_workshop_live_test(url: &str) -> Result<()> {
    println!("==========================================================================");
    println!("  OurWallpaper Steam Workshop Live Verification");
    println!("  URL: {url}");
    println!("==========================================================================");

    let id = extract_steam_workshop_id(url)
        .context("URL is not a valid Steam Workshop sharedfiles/workshop link")?;
    let cancel = Arc::new(AtomicBool::new(false));

    let t0 = Instant::now();
    let details = fetch_workshop_details(&id, &cancel)?;
    println!(
        "[1/3] Metadata API : OK in {:.2}s | id={} | app={} | title='{}' | badge='{}'",
        t0.elapsed().as_secs_f64(),
        details.published_file_id,
        details.consumer_app_id,
        details.title,
        details.badge_label()
    );
    println!(
        "      Tags={:?} | DirectCDN={} | Preview={}",
        details.tags,
        details.file_url.is_some(),
        details.preview_url.is_some()
    );

    let temp_out = std::env::temp_dir().join(format!(
        "ourwallpaper_ws_livetest_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&temp_out)?;
    let _guard = TempDirGuard(temp_out.clone());

    let mut downloaded: Option<DownloadedVideo> = None;
    let mut last_msg = String::new();
    let t1 = Instant::now();

    let dl_res = download_steam_workshop_wallpaper(
        &details,
        &temp_out,
        Some(&details.title),
        cancel,
        |upd| match upd {
            DownloadUpdate::Status(s) => {
                if s != last_msg {
                    println!("      [status] {s}");
                    last_msg = s;
                }
            }
            DownloadUpdate::Progress { fraction, message } => {
                if message != last_msg {
                    println!(
                        "      [{:>3}%] {message}",
                        (fraction * 100.0).round() as u32
                    );
                    last_msg = message;
                }
            }
            DownloadUpdate::Completed(v) => downloaded = Some(v),
            DownloadUpdate::Cancelled => println!("      [cancelled]"),
            DownloadUpdate::Failed(e) => eprintln!("      [failed] {e}"),
        },
    );

    match dl_res {
        Ok(()) => {
            let vid = downloaded.context("Download reported Ok but returned no video")?;
            let size_mb = std::fs::metadata(&vid.path)
                .map(|m| m.len() as f64 / (1024.0 * 1024.0))
                .unwrap_or(0.0);
            println!(
                "[2/3] Download & Decode : PASS in {:.2}s | '{}' ({}, {:.1} MB) -> {}",
                t1.elapsed().as_secs_f64(),
                vid.title,
                vid.quality_label,
                size_mb,
                vid.path.display()
            );
            let _ = std::fs::remove_file(&vid.path);
            println!("[3/3] Cleanup           : Temporary test video & staging folders removed");
            println!("==========================================================================");
            println!("  STEAM WORKSHOP LIVE TEST PASSED");
            println!("==========================================================================");
            Ok(())
        }
        Err(err) => {
            println!(
                "[2/3] Download Result   : {err}"
            );
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn extracts_steam_workshop_ids_from_all_url_variants() {
        assert_eq!(
            extract_steam_workshop_id(
                "https://steamcommunity.com/sharedfiles/filedetails/?id=3737783343"
            )
            .as_deref(),
            Some("3737783343")
        );
        assert_eq!(
            extract_steam_workshop_id(
                "https://www.steamcommunity.com/workshop/filedetails/?id=2845920123&searchtext=cyberpunk"
            )
            .as_deref(),
            Some("2845920123")
        );
        assert_eq!(
            extract_steam_workshop_id(
                "http://steamcommunity.com/sharedfiles/filedetails?foo=1&id=99887766#comments"
            )
            .as_deref(),
            Some("99887766")
        );
        assert!(is_steam_workshop_url(
            "https://steamcommunity.com/sharedfiles/filedetails/?id=3737783343"
        ));
        assert!(!is_steam_workshop_url(
            "https://www.youtube.com/watch?v=7fmW9faGDDI"
        ));
        assert_eq!(
            extract_steam_workshop_id(
                "https://steamcommunity.com/sharedfiles/filedetails/?id=notanumber"
            ),
            None
        );
        assert_eq!(
            extract_steam_workshop_id(
                "https://evil-steamcommunity.com/sharedfiles/filedetails/?id=12345"
            ),
            None
        );
    }

    #[test]
    fn parses_steam_api_video_web_and_scene_items() {
        let video_json = r#"{
            "response": {
                "result": 1,
                "resultcount": 1,
                "publishedfiledetails": [{
                    "publishedfileid": "3737783343",
                    "result": 1,
                    "creator_app_id": 4056970,
                    "consumer_app_id": 4056970,
                    "file_size": "160441796",
                    "file_url": "",
                    "preview_url": "https://images.steamusercontent.com/ugc/preview/",
                    "title": "кот кайфует",
                    "description": "ну он кайфует",
                    "tags": [
                        {"tag": "home"},
                        {"tag": "Video"},
                        {"tag": "3840 x 2160"}
                    ]
                }]
            }
        }"#;

        let details =
            parse_workshop_details_json("3737783343", video_json).expect("should parse video item");
        assert_eq!(details.published_file_id, "3737783343");
        assert_eq!(details.consumer_app_id, 4056970);
        assert_eq!(details.file_size, 160_441_796);
        assert_eq!(details.title, "кот кайфует");
        assert_eq!(details.item_type, WorkshopItemType::Video);
        assert_eq!(details.file_url, None);
        assert_eq!(
            details.preview_url.as_deref(),
            Some("https://images.steamusercontent.com/ugc/preview/")
        );
        assert_eq!(details.resolution_label.as_deref(), Some("3840×2160"));
        assert_eq!(
            details.badge_label(),
            "Steam Workshop · Video · 3840×2160 · 153.0 MB"
        );

        let scene_json = r#"{
            "response": {
                "result": 1,
                "resultcount": 1,
                "publishedfiledetails": [{
                    "publishedfileid": "1234567890",
                    "result": 1,
                    "consumer_app_id": 431960,
                    "file_size": 42000000,
                    "title": "Interactive Cyberpunk 3D Room",
                    "tags": [
                        {"tag": "Scene"},
                        {"tag": "1920 x 1080"}
                    ]
                }]
            }
        }"#;

        let scene = parse_workshop_details_json("1234567890", scene_json)
            .expect("should accept 3D Scene item");
        assert_eq!(scene.item_type, WorkshopItemType::Scene);
        assert!(scene.badge_label().contains("3D Scene"));

        let web_json = r#"{
            "response": {
                "result": 1,
                "resultcount": 1,
                "publishedfiledetails": [{
                    "publishedfileid": "222333444",
                    "result": 1,
                    "consumer_app_id": 431960,
                    "file_size": 12582912,
                    "title": "Three.js Orbital Planet",
                    "tags": [{"tag": "Web"}]
                }]
            }
        }"#;

        let web = parse_workshop_details_json("222333444", web_json)
            .expect("should accept 3D Web item");
        assert_eq!(web.item_type, WorkshopItemType::Web);
        assert_eq!(web.badge_label(), "Steam Workshop · 3D Web · 12.0 MB");
    }

    #[test]
    fn parses_steam_library_folders_vdf_cleanly() {
        let vdf = r#"
        "libraryfolders"
        {
            "0"
            {
                "path"      "C:\\Program Files (x86)\\Steam"
            }
            "1"
            {
                "path"      "D:\\Games\\SteamLibrary"
            }
        }
        "#;
        let libs = parse_library_folders_vdf(vdf);
        assert_eq!(libs.len(), 2);
        assert_eq!(libs[0], PathBuf::from(r"C:\Program Files (x86)\Steam"));
        assert_eq!(libs[1], PathBuf::from(r"D:\Games\SteamLibrary"));
    }

    fn build_synthetic_pkg(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut blob = Vec::new();
        let magic = b"PKGV0001";
        blob.extend_from_slice(&(magic.len() as u32).to_le_bytes());
        blob.extend_from_slice(magic);
        blob.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        let mut offset = 0u32;
        for (name, data) in entries {
            blob.extend_from_slice(&(name.len() as u32).to_le_bytes());
            blob.extend_from_slice(name.as_bytes());
            blob.extend_from_slice(&offset.to_le_bytes());
            blob.extend_from_slice(&(data.len() as u32).to_le_bytes());
            offset += data.len() as u32;
        }
        for (_, data) in entries {
            blob.extend_from_slice(data);
        }
        blob
    }

    #[test]
    fn extracts_video_3d_glb_and_parallax_tex_layers_from_pkg_archives() {
        // 1. Embedded MP4 inside PKGV0001
        let mut mp4_data = vec![0xABu8; 4096];
        mp4_data[..12].copy_from_slice(b"\x00\x00\x00\x18ftypmp42");
        let pkg_vid = build_synthetic_pkg(&[
            ("project.json", br#"{"type":"video"}"#),
            ("materials/scene.mp4", &mp4_data),
        ]);
        let out_dir = std::env::temp_dir().join(format!(
            "ourwallpaper_pkg_multi_{}",
            std::process::id()
        ));
        let _guard = TempDirGuard(out_dir.clone());
        let vid_len = pkg_vid.len() as u64;
        let mut cursor = Cursor::new(pkg_vid);
        let assets = extract_assets_from_pkg_reader(&mut cursor, vid_len, &out_dir.join("v"))
            .expect("should unpack video pkg");
        assert_eq!(assets.videos.len(), 1);
        assert_eq!(std::fs::read(&assets.videos[0]).unwrap().len(), 4096);

        // 2. Embedded 3D `.glb` inside PKGV0001
        let glb_payload = vec![0x67u8; 256];
        let pkg_glb = build_synthetic_pkg(&[("models/hero.glb", &glb_payload)]);
        let glb_len = pkg_glb.len() as u64;
        let mut cur_glb = Cursor::new(pkg_glb);
        let assets_glb = extract_assets_from_pkg_reader(&mut cur_glb, glb_len, &out_dir.join("g"))
            .expect("should unpack glb pkg");
        assert_eq!(assets_glb.models.len(), 1);
        assert!(assets_glb.models[0].to_string_lossy().ends_with("hero.glb"));

        // 3. Embedded `.tex` containing PNG image -> routed to Parallax3D!
        let mut png_bytes = Vec::new();
        {
            let img = image::RgbaImage::from_pixel(320, 180, image::Rgba([20, 120, 210, 255]));
            img.write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
                .unwrap();
        }
        let mut tex_blob = b"TEXV0005\0TEXB0003\0".to_vec();
        tex_blob.extend_from_slice(&png_bytes);
        let pkg_tex = build_synthetic_pkg(&[("materials/bg_layer.tex", &tex_blob)]);
        let scene_dir = out_dir.join("scene_root");
        std::fs::create_dir_all(&scene_dir).unwrap();
        std::fs::write(scene_dir.join("scene.pkg"), &pkg_tex).unwrap();

        let payload = resolve_workshop_payload(
            &scene_dir,
            &out_dir.join("scene_extract"),
            WorkshopItemType::Scene,
        )
        .expect("should resolve .tex pkg into Parallax3D");
        match payload {
            ResolvedWorkshopPayload::Parallax3D { image_paths } => {
                assert_eq!(image_paths.len(), 1);
            }
            other => panic!("Expected Parallax3D payload, got {other:?}"),
        }

        // 4. Web3D routing when `index.html` is present
        let web_dir = out_dir.join("web_root");
        std::fs::create_dir_all(&web_dir).unwrap();
        std::fs::write(web_dir.join("index.html"), "<!doctype html><canvas></canvas>").unwrap();
        let web_payload = resolve_workshop_payload(
            &web_dir,
            &out_dir.join("web_extract"),
            WorkshopItemType::Web,
        )
        .expect("should resolve Web3D payload");
        assert!(matches!(web_payload, ResolvedWorkshopPayload::Web3D { .. }));
    }

    #[test]
    fn sanitizes_unicode_and_illegal_windows_filename_chars() {
        assert_eq!(
            sanitize_windows_filename_stem("кот кайфует", "fallback"),
            "кот кайфует"
        );
        assert_eq!(
            sanitize_windows_filename_stem("Cyber: City / 4K* <Loop>?", "fallback"),
            "Cyber City 4K Loop"
        );
        assert_eq!(sanitize_windows_filename_stem("...   ", "fallback"), "fallback");
    }
}
