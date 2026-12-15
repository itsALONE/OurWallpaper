use crate::config::{CustomWallpaperKind, app_data_dir};
use crate::engine::thumbnail::{THUMB_HEIGHT, THUMB_WIDTH, resize_rgba_cover};
use crate::engine::video::probe_video_specs;
use crate::engine::youtube::{
    DownloadUpdate, DownloadedVideo, find_ffmpeg_on_path, try_remux_or_transcode_with_ffmpeg,
};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

const MOTIONBGS_BASE: &str = "https://motionbgs.com";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const PARALLEL_WORKERS: usize = 4;
const MIN_PARALLEL_BYTES: u64 = 4 * 1024 * 1024;
const THUMB_CACHE_PREFIX: &str = "v2_";
const MAX_DISCOVER_CACHE_FILES: usize = 250;
const TARGET_DISCOVER_CACHE_FILES: usize = 180;
const MAX_DISCOVER_CACHE_BYTES: u64 = 40 * 1024 * 1024;
const TARGET_DISCOVER_CACHE_BYTES: u64 = 30 * 1024 * 1024;

static CACHE_PURGED_ONCE: OnceLock<()> = OnceLock::new();
static CACHE_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscoverCategory {
    Trending,
    Anime,
    Gaming,
    MoviesTv,
    SciFiCyberpunk,
    Cars,
    Nature,
    Abstract,
}

impl DiscoverCategory {
    pub const ALL: [DiscoverCategory; 8] = [
        Self::Trending,
        Self::Anime,
        Self::Gaming,
        Self::MoviesTv,
        Self::SciFiCyberpunk,
        Self::Cars,
        Self::Nature,
        Self::Abstract,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Trending => "Trending",
            Self::Anime => "Anime",
            Self::Gaming => "Gaming",
            Self::MoviesTv => "Movies & TV",
            Self::SciFiCyberpunk => "Sci-Fi & Cyberpunk",
            Self::Cars => "Cars",
            Self::Nature => "Nature",
            Self::Abstract => "Abstract",
        }
    }

    pub fn page_url(self, page: u32) -> String {
        self.page_url_with_4k_filter(page, false)
    }

    /// Build the catalog URL for a category, routing `Trending` directly to `motionbgs.com/4k/`
    /// whenever the `4K Only` filter toggle is enabled.
    pub fn page_url_with_4k_filter(self, page: u32, only_4k: bool) -> String {
        let p = page.max(1);
        match self {
            Self::Trending => {
                if only_4k {
                    if p == 1 {
                        format!("{MOTIONBGS_BASE}/4k/")
                    } else {
                        format!("{MOTIONBGS_BASE}/4k/{p}/")
                    }
                } else if p == 1 {
                    format!("{MOTIONBGS_BASE}/")
                } else {
                    format!("{MOTIONBGS_BASE}/{p}/")
                }
            }
            Self::Anime => category_tag_url("anime", p),
            Self::Gaming => category_tag_url("games", p),
            Self::MoviesTv => category_tag_url("tv", p),
            Self::SciFiCyberpunk => category_tag_url("sci-fi", p),
            Self::Cars => category_tag_url("car", p),
            Self::Nature => category_tag_url("nature", p),
            Self::Abstract => category_tag_url("abstract", p),
        }
    }
}

/// Resolution selector for the Discover quality bar (`[ 4K ] [ 1080p ]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DiscoverResolution {
    /// Strict 4K mode: shows ONLY genuine 4K-capable wallpapers and downloads 4K streams.
    #[default]
    Uhd4k,
    /// Full HD mode: shows all matching wallpapers and downloads 1080p streams.
    Hd1080p,
}

impl DiscoverResolution {
    pub const ALL: [DiscoverResolution; 2] = [Self::Uhd4k, Self::Hd1080p];

    pub fn label(self) -> &'static str {
        match self {
            Self::Uhd4k => "4K",
            Self::Hd1080p => "1080p",
        }
    }

    pub fn helper_text(self) -> &'static str {
        match self {
            Self::Uhd4k => "Show strictly 4K-capable wallpapers and download 4K (3840×2160) streams",
            Self::Hd1080p => "Show all wallpapers and download 1080p (1920×1080) streams",
        }
    }

    pub fn is_4k(self) -> bool {
        matches!(self, Self::Uhd4k)
    }
}

/// Complete Discover download quality target combining the resolution choice (`4K` | `1080p`)
/// with the independent `Best Quality` bitrate preference (`ON` = highest-bitrate master,
/// `OFF` = lighter / faster variant for the chosen resolution).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiscoverQuality {
    pub resolution: DiscoverResolution,
    pub best_quality: bool,
}

impl Default for DiscoverQuality {
    fn default() -> Self {
        Self::BEST_4K
    }
}

impl DiscoverQuality {
    pub const BEST_4K: Self = Self {
        resolution: DiscoverResolution::Uhd4k,
        best_quality: true,
    };
    #[cfg(test)]
    pub const LIGHT_4K: Self = Self {
        resolution: DiscoverResolution::Uhd4k,
        best_quality: false,
    };
    #[cfg(test)]
    pub const BEST_1080P: Self = Self {
        resolution: DiscoverResolution::Hd1080p,
        best_quality: true,
    };
    pub const LIGHT_1080P: Self = Self {
        resolution: DiscoverResolution::Hd1080p,
        best_quality: false,
    };
}

/// Strictly filter visible Discover cards according to the selected resolution:
/// - `DiscoverResolution::Uhd4k`: keeps ONLY genuine 4K-capable listings (`item.has_4k`).
/// - `DiscoverResolution::Hd1080p`: keeps all matching listings (every item offers 1080p).
pub fn filter_items_for_resolution(
    items: &[DiscoverItem],
    resolution: DiscoverResolution,
) -> Vec<DiscoverItem> {
    items
        .iter()
        .filter(|it| !resolution.is_4k() || it.has_4k)
        .cloned()
        .collect()
}

fn category_tag_url(slug: &str, page: u32) -> String {
    if page <= 1 {
        format!("{MOTIONBGS_BASE}/tag:{slug}/")
    } else {
        format!("{MOTIONBGS_BASE}/tag:{slug}/{page}/")
    }
}

pub fn search_url(query: &str) -> String {
    let encoded = url_encode_query(query.trim());
    format!("{MOTIONBGS_BASE}/search?q={encoded}")
}

fn url_encode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => {
                out.push_str(&format!("%{other:02X}"));
            }
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoverItem {
    pub id: String,
    pub title: String,
    /// Honest highest advertised resolution tier on the listing (`4K`, `2K`, or `1080p`).
    pub quality_badge: String,
    pub has_4k: bool,
    pub has_2k: bool,
    pub has_1080p: bool,
    pub page_url: String,
    pub thumb_url: String,
    /// Lightweight `960x540` (~1 MB) muted MP4 preview loop URL for sustained-hover previews.
    pub preview_url: Option<String>,
    pub download_url_4k: Option<String>,
    pub download_url_2k: Option<String>,
    pub download_url_hd: String,
}

impl DiscoverItem {
    /// Filename tag used to match already-installed Discover wallpapers in `My Wallpapers`.
    pub fn file_id_tag(&self) -> String {
        format!("[discover_{}]", self.id)
    }
}

/// A real `.mp4` download option extracted from a `motionbgs.com` wallpaper detail page `<div class=download>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailDownloadOption {
    pub tier_label: String,
    pub width: u32,
    pub height: u32,
    pub advertised_size: Option<String>,
    /// Parsed advertised byte size (used to break resolution ties in favor of the highest-bitrate master).
    pub advertised_bytes: u64,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct DiscoverPage {
    pub items: Vec<DiscoverItem>,
    pub next_page_url: Option<String>,
}

pub fn discover_cache_dir() -> PathBuf {
    app_data_dir().join("cache").join("discover")
}

pub fn previews_cache_dir() -> PathBuf {
    app_data_dir().join("cache").join("previews")
}

/// Hard safety limits for hover preview clip downloads & cache (never fetch a 50+ MB 4K master!).
pub const MAX_PREVIEW_CLIP_BYTES: u64 = 6 * 1024 * 1024;
pub const MAX_PREVIEW_CACHE_FILES: usize = 40;
pub const MAX_PREVIEW_CACHE_BYTES: u64 = 25 * 1024 * 1024;

/// Deterministically derive the lightweight `960x540` `.mp4` preview stream URL directly from a
/// `motionbgs.com` listing thumbnail path (e.g. `/media/10478/columbina-moongoddess.3840x2160.jpg`
/// -> `https://motionbgs.com/media/10478/columbina-moongoddess.960x540.mp4`).
pub fn derive_motionbgs_preview_url(thumb_url: &str) -> Option<String> {
    let media_pos = thumb_url.find("/media/")?;
    let after_media = &thumb_url[media_pos + "/media/".len()..];
    let slash = after_media.find('/')?;
    let media_id = &after_media[..slash];
    if media_id.is_empty() || !media_id.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let filename = &after_media[slash + 1..];
    let filename = filename.split(['?', '#']).next().unwrap_or(filename);
    // Strip `.3840x2160.jpg.webp` / `.1920x1080.jpg` / `.jpg` suffixes to isolate the slug.
    let slug = filename.split('.').next()?.trim();
    if slug.is_empty() {
        return None;
    }
    Some(format!("{MOTIONBGS_BASE}/media/{media_id}/{slug}.960x540.mp4"))
}

/// Fallback extractor for a lightweight preview `.mp4` clip inside a `motionbgs.com` detail page
/// (strictly selecting `/media/...mp4` preview clips and rejecting full `/dl/` downloads).
pub fn extract_detail_preview_url(html: &str) -> Option<String> {
    let mut pos = 0usize;
    while let Some(rel) = html[pos..].find("/media/") {
        let start = pos + rel;
        let rest = &html[start..];
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
            .unwrap_or(rest.len());
        let candidate = &rest[..end];
        pos = start + end.max(1);
        if candidate.to_ascii_lowercase().ends_with(".mp4") && !candidate.contains("/dl/") {
            return Some(resolve_motionbgs_url(candidate));
        }
    }
    None
}

/// Evict oldest cached hover preview clips when `dir` exceeds `max_files` or `max_bytes`.
pub fn evict_preview_cache(dir: &Path, max_files: usize, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let mut total_bytes: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        // Clean up any orphaned `.part` file older than 30 seconds
        if path.extension().and_then(|e| e.to_str()) == Some("part") {
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|e| e > Duration::from_secs(30));
            if stale {
                let _ = std::fs::remove_file(&path);
            }
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            let len = meta.len();
            total_bytes = total_bytes.saturating_add(len);
            files.push((modified, len, path));
        }
    }
    if files.len() <= max_files && total_bytes <= max_bytes {
        return;
    }
    // Oldest first
    files.sort_by_key(|(modified, _, _)| *modified);
    let mut count = files.len();
    for (_, len, path) in files {
        if count <= max_files && total_bytes <= max_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            count = count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

/// Stream a lightweight `<= 6 MB` hover preview `.mp4` clip into `%APPDATA%\OurWallpaper\cache\previews`
/// with instant cancellation and automatic 25 MB / 40-file LRU eviction.
pub fn fetch_or_cached_preview_clip(
    id: &str,
    preview_url: &str,
    page_url: &str,
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    if cancel.load(Ordering::Relaxed) {
        bail!("Preview cancelled");
    }
    let cache_dir = previews_cache_dir();
    let _ = std::fs::create_dir_all(&cache_dir);
    let safe_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let target = cache_dir.join(format!("p_{safe_id}.mp4"));
    if let Ok(meta) = std::fs::metadata(&target)
        && meta.is_file()
        && meta.len() >= 8192
        && meta.len() <= MAX_PREVIEW_CLIP_BYTES
    {
        return Ok(target);
    }

    let part = cache_dir.join(format!("p_{safe_id}_{}.part", std::process::id()));
    let agent = build_http_agent(12);

    let try_download = |url: &str| -> Result<()> {
        let resp = agent
            .get(url)
            .header("User-Agent", USER_AGENT)
            .header("Referer", page_url)
            .call()?;
        if let Some(cl) = resp
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            && cl > MAX_PREVIEW_CLIP_BYTES
        {
            bail!("Preview clip exceeded 6 MB safety ceiling");
        }
        let mut reader = resp.into_body().into_reader();
        let mut file = std::fs::File::create(&part)?;
        let mut buf = [0u8; 16384];
        let mut written: u64 = 0;
        loop {
            if cancel.load(Ordering::Relaxed) {
                drop(file);
                let _ = std::fs::remove_file(&part);
                bail!("Preview cancelled");
            }
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            written = written.saturating_add(n as u64);
            if written > MAX_PREVIEW_CLIP_BYTES {
                drop(file);
                let _ = std::fs::remove_file(&part);
                bail!("Preview clip exceeded 6 MB safety ceiling");
            }
            file.write_all(&buf[..n])?;
        }
        file.flush()?;
        drop(file);
        if written < 8192 {
            let _ = std::fs::remove_file(&part);
            bail!("Preview clip too small");
        }
        Ok(())
    };

    if try_download(preview_url).is_err() {
        let _ = std::fs::remove_file(&part);
        if cancel.load(Ordering::Relaxed) || page_url.trim().is_empty() {
            bail!("Preview unavailable");
        }
        // Fallback: inspect detail page once for an explicit `/media/...mp4` preview stream.
        let html = agent
            .get(page_url)
            .header("User-Agent", USER_AGENT)
            .call()?
            .body_mut()
            .read_to_string()?;
        let fallback_url = extract_detail_preview_url(&html)
            .ok_or_else(|| anyhow::anyhow!("No preview clip found on page"))?;
        if fallback_url == preview_url {
            bail!("Preview clip unavailable");
        }
        if let Err(err) = try_download(&fallback_url) {
            let _ = std::fs::remove_file(&part);
            return Err(err);
        }
    }

    if cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(&part);
        bail!("Preview cancelled");
    }

    if target.exists() {
        let _ = std::fs::remove_file(&target);
    }
    if let Err(err) = std::fs::rename(&part, &target) {
        let _ = std::fs::remove_file(&part);
        return Err(err.into());
    }
    evict_preview_cache(&cache_dir, MAX_PREVIEW_CACHE_FILES, MAX_PREVIEW_CACHE_BYTES);
    Ok(target)
}

fn build_http_agent(read_timeout_secs: u64) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();

    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(12)))
        .timeout_recv_response(Some(Duration::from_secs(18)))
        .timeout_per_read(Some(Duration::from_secs(read_timeout_secs)))
        .max_redirects(8)
        .build()
        .new_agent()
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some(semi_rel) = bytes[i + 1..].iter().take(10).position(|&b| b == b';')
        {
            let entity = &input[i + 1..i + 1 + semi_rel];
            let replacement = match entity {
                "amp" => Some("&"),
                "lt" => Some("<"),
                "gt" => Some(">"),
                "quot" => Some("\""),
                "apos" | "#39" | "#x27" | "#039" => Some("'"),
                "nbsp" => Some(" "),
                "#8217" | "rsquo" => Some("’"),
                "#8211" | "ndash" => Some("–"),
                "#8212" | "mdash" => Some("—"),
                _ => None,
            };
            if let Some(rep) = replacement {
                out.push_str(rep);
                i += semi_rel + 2;
                continue;
            }
            if let Some(hex) = entity.strip_prefix("#x").or_else(|| entity.strip_prefix("#X"))
                && let Ok(code) = u32::from_str_radix(hex, 16)
                && let Some(ch) = char::from_u32(code)
            {
                out.push(ch);
                i += semi_rel + 2;
                continue;
            }
            if let Some(dec) = entity.strip_prefix('#')
                && let Ok(code) = dec.parse::<u32>()
                && let Some(ch) = char::from_u32(code)
            {
                out.push(ch);
                i += semi_rel + 2;
                continue;
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Extract an HTML attribute value handling quoted (`href="..."`, `href='...'`) AND
/// unquoted minified HTML (`href=/columbina-moongoddess`).
fn extract_html_attr<'a>(tag_slice: &'a str, attr_name: &str) -> Option<&'a str> {
    let lower = tag_slice.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(&needle) {
        let pos = search_from + rel;
        let boundary_ok = pos == 0
            || lower.as_bytes()[pos - 1].is_ascii_whitespace()
            || lower.as_bytes()[pos - 1] == b'<';
        if !boundary_ok {
            search_from = pos + needle.len();
            continue;
        }
        let val_start = pos + needle.len();
        if val_start >= tag_slice.len() {
            return None;
        }
        let rest = &tag_slice[val_start..];
        let first = rest.as_bytes()[0];
        if first == b'"' || first == b'\'' {
            let quote = first as char;
            let inner = &rest[1..];
            let end = inner.find(quote)?;
            return Some(&inner[..end]);
        } else {
            let end = rest
                .find(|c: char| c.is_ascii_whitespace() || c == '>' || c == '"' || c == '\'')
                .unwrap_or(rest.len());
            return Some(&rest[..end]);
        }
    }
    None
}

fn resolve_motionbgs_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else if trimmed.starts_with("//") {
        format!("https:{trimmed}")
    } else if trimmed.starts_with('/') {
        format!("{MOTIONBGS_BASE}{trimmed}")
    } else {
        format!("{MOTIONBGS_BASE}/{trimmed}")
    }
}

fn extract_media_id_from_path(src: &str) -> Option<String> {
    let idx = src.find("/media/")?;
    let after = &src[idx + "/media/".len()..];
    let id: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if id.is_empty() { None } else { Some(id) }
}

fn extract_inner_span_text<'a>(block: &'a str, class_name: &str) -> Option<&'a str> {
    let patterns = [
        format!("<span class={class_name}>"),
        format!("<span class=\"{class_name}\">"),
        format!("<span class='{class_name}'>"),
    ];
    for pat in &patterns {
        if let Some(start) = block.find(pat.as_str()) {
            let after = &block[start + pat.len()..];
            if let Some(end) = after.find("</span>") {
                return Some(after[..end].trim());
            }
        }
    }
    None
}

fn is_motionbgs_no_results_page(html: &str) -> bool {
    let Some(main_pos) = html.find("<main") else {
        return false;
    };
    // Only inspect the page heading region so a wallpaper literally titled "No Results" can't trip it.
    let head_end = (main_pos + 600).min(html.len());
    let mut end = head_end;
    while end > main_pos && !html.is_char_boundary(end) {
        end -= 1;
    }
    let head = html[main_pos..end].to_ascii_lowercase();
    head.contains("<h1>no results found")
}

/// Parse a `motionbgs.com` listing/category/search HTML page into structured wallpaper items
/// and an optional `next_page_url` for seamless pagination.
pub fn parse_motionbgs_listing_html(html: &str) -> DiscoverPage {
    let mut items = Vec::new();
    let mut seen_ids = HashSet::new();

    // A search with zero matches still renders a "Popular wallpapers" grid below the
    // `No Results Found` heading; never present those unrelated suggestions as search results.
    if is_motionbgs_no_results_page(html) {
        return DiscoverPage {
            items,
            next_page_url: None,
        };
    }

    // Locate card grid container `<div class=tmb>` (or `<div class="tmb">`), falling back to `<main>`.
    let grid_start = html
        .find("<div class=tmb>")
        .or_else(|| html.find("<div class=\"tmb\">"))
        .or_else(|| html.find("<main"))
        .unwrap_or(0);
    let grid_slice = &html[grid_start..];
    let grid_end = grid_slice
        .find("<section class=pag>")
        .or_else(|| grid_slice.find("<section class=\"pag\">"))
        .or_else(|| grid_slice.find("<div class=larrow>"))
        .or_else(|| grid_slice.find("<div class=\"larrow\">"))
        .or_else(|| grid_slice.find("</main>"))
        .unwrap_or(grid_slice.len());
    let cards_html = &grid_slice[..grid_end];

    let mut cursor = 0usize;
    while let Some(a_rel) = cards_html[cursor..].find("<a ") {
        let a_start = cursor + a_rel;
        let Some(a_close_rel) = cards_html[a_start..].find("</a>") else {
            break;
        };
        let a_end = a_start + a_close_rel + 4;
        let block = &cards_html[a_start..a_end];
        cursor = a_end;

        let Some(open_tag_end) = block.find('>') else {
            continue;
        };
        let open_tag = &block[..=open_tag_end];
        let Some(raw_href) = extract_html_attr(open_tag, "href") else {
            continue;
        };
        if !raw_href.starts_with('/') || raw_href.starts_with("/tag:") || raw_href.starts_with("/search") {
            continue;
        }

        // Extract `<img ... src=...>` JPEG thumbnail (preferred for fast decoding via `image` crate).
        let img_src = block
            .find("<img ")
            .and_then(|img_pos| {
                let img_slice = &block[img_pos..];
                let end = img_slice.find('>')?;
                let img_tag = &img_slice[..=end];
                extract_html_attr(img_tag, "src")
                    .or_else(|| extract_html_attr(img_tag, "data-src"))
            })
            .or_else(|| {
                // Fallback to JPEG `<source srcset=...>`.
                let mut s_pos = 0;
                while let Some(rel) = block[s_pos..].find("<source ") {
                    let st = s_pos + rel;
                    let end = block[st..].find('>')?;
                    let tag = &block[st..=st + end];
                    s_pos = st + end + 1;
                    if let Some(ss) = extract_html_attr(tag, "srcset")
                        && ss.contains(".jpg")
                        && !ss.ends_with(".webp")
                    {
                        return Some(ss);
                    }
                }
                None
            });

        let Some(raw_thumb) = img_src else {
            continue;
        };

        let Some(media_id) = extract_media_id_from_path(raw_thumb) else {
            continue;
        };
        if !seen_ids.insert(media_id.clone()) {
            continue;
        }

        let raw_title = extract_inner_span_text(block, "ttl")
            .or_else(|| {
                extract_html_attr(open_tag, "title")
                    .map(|t| t.trim_end_matches(" live wallpaper").trim())
            })
            .unwrap_or("Live Wallpaper");
        let title = decode_html_entities(raw_title).trim().to_string();
        if title.is_empty() {
            continue;
        }

        let raw_frm = extract_inner_span_text(block, "frm").unwrap_or("");
        let frm_lower = raw_frm.trim().to_ascii_lowercase();
        let thumb_lower = raw_thumb.to_ascii_lowercase();

        let has_4k = frm_lower == "4k"
            || frm_lower.contains("2160")
            || thumb_lower.contains("3840x2160")
            || thumb_lower.contains("4096x2160");
        let has_2k = frm_lower == "2k"
            || frm_lower.contains("1440")
            || thumb_lower.contains("2560x1440");
        // Every motionbgs wallpaper provides an HD (1920x1080) download stream.
        let has_1080p = true;

        let quality_badge = if has_4k {
            "4K".to_string()
        } else if has_2k {
            "2K".to_string()
        } else {
            "1080p".to_string()
        };

        let download_url_4k = if has_4k {
            Some(format!("{MOTIONBGS_BASE}/dl/4k/{media_id}/"))
        } else {
            None
        };
        let download_url_2k = if has_2k {
            Some(format!("{MOTIONBGS_BASE}/dl/2k/{media_id}/"))
        } else {
            None
        };
        let download_url_hd = format!("{MOTIONBGS_BASE}/dl/hd/{media_id}/");
        let resolved_thumb = upgrade_motionbgs_thumb_url(&resolve_motionbgs_url(raw_thumb), "960x540");
        let preview_url = derive_motionbgs_preview_url(raw_thumb);

        items.push(DiscoverItem {
            id: media_id,
            title,
            quality_badge,
            has_4k,
            has_2k,
            has_1080p,
            page_url: resolve_motionbgs_url(raw_href),
            thumb_url: resolved_thumb,
            preview_url,
            download_url_4k,
            download_url_2k,
            download_url_hd,
        });
    }

    // Parse pagination link from `<section class=pag>` ("Next") or `<div class=larrow>` ("View More Wallpapers").
    let next_page_url = extract_next_page_url(html);

    DiscoverPage {
        items,
        next_page_url,
    }
}

fn extract_next_page_url(html: &str) -> Option<String> {
    // 1. Category / Search pagination: `<section class=pag>...<a href=/tag:anime/2/> Next ...</a></section>`
    if let Some(pag_start) = html
        .find("<section class=pag>")
        .or_else(|| html.find("<section class=\"pag\">"))
    {
        let pag_slice = &html[pag_start..];
        let pag_end = pag_slice.find("</section>").unwrap_or(pag_slice.len());
        let pag_html = &pag_slice[..pag_end];
        let mut pos = 0;
        while let Some(rel) = pag_html[pos..].find("<a ") {
            let st = pos + rel;
            let Some(end_rel) = pag_html[st..].find("</a>") else {
                break;
            };
            let a_block = &pag_html[st..st + end_rel + 4];
            pos = st + end_rel + 4;
            if a_block.contains("Next")
                && let Some(gt) = a_block.find('>')
                && let Some(href) = extract_html_attr(&a_block[..=gt], "href")
                && !href.is_empty()
            {
                return Some(resolve_motionbgs_url(href));
            }
        }
    }

    // 2. Homepage "View More Wallpapers" link: `<div class=larrow><a ... href=/2/>`
    if let Some(arr_start) = html
        .find("<div class=larrow>")
        .or_else(|| html.find("<div class=\"larrow\">"))
    {
        let arr_slice = &html[arr_start..];
        let arr_end = arr_slice.find("</div>").unwrap_or(arr_slice.len());
        let arr_html = &arr_slice[..arr_end];
        if let Some(a_pos) = arr_html.find("<a ")
            && let Some(gt) = arr_html[a_pos..].find('>')
            && let Some(href) = extract_html_attr(&arr_html[a_pos..=a_pos + gt], "href")
            && !href.is_empty()
        {
            return Some(resolve_motionbgs_url(href));
        }
    }

    None
}

/// Upgrade a `motionbgs.com/i/c/<WxH>/media/...` thumbnail URL to a crisp high-res preset
/// (`960x540` or `640x360`) so maximized 4-column studio cards stay razor-sharp.
pub fn upgrade_motionbgs_thumb_url(url: &str, target_size: &str) -> String {
    if let Some(ic_pos) = url.find("/i/c/") {
        let after = &url[ic_pos + 5..];
        if let Some(slash_pos) = after.find('/') {
            let prefix = &url[..ic_pos + 5];
            let suffix = &after[slash_pos..];
            return format!("{prefix}{target_size}{suffix}");
        }
    }
    url.to_string()
}

fn parse_dims_from_text(text: &str) -> Option<(u32, u32)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start_w = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'x' || bytes[i] == b'X') {
                let w_str = &text[start_w..i];
                i += 1;
                let start_h = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let h_str = &text[start_h..i];
                if let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>())
                    && w >= 640
                    && h >= 360
                {
                    return Some((w, h));
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

fn parse_size_paren_from_text(text: &str) -> Option<String> {
    let mut cursor = 0;
    while let Some(open_rel) = text[cursor..].find('(') {
        let open = cursor + open_rel;
        let Some(close_rel) = text[open..].find(')') else {
            break;
        };
        let inside = text[open + 1..open + close_rel].trim();
        let lower = inside.to_ascii_lowercase();
        if lower.ends_with("mb") || lower.ends_with("gb") || lower.ends_with("kb") {
            return Some(inside.to_string());
        }
        cursor = open + close_rel + 1;
    }
    None
}

fn parse_size_bytes(raw: &str) -> u64 {
    let lower = raw.trim().to_ascii_lowercase();
    let (num_str, mult): (&str, f64) = if let Some(s) = lower.strip_suffix("gb") {
        (s, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(s) = lower.strip_suffix("mb") {
        (s, 1024.0 * 1024.0)
    } else if let Some(s) = lower.strip_suffix("kb") {
        (s, 1024.0)
    } else {
        return 0;
    };
    num_str
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| (v * mult).round() as u64)
        .unwrap_or(0)
}

/// Strictly reject low-resolution preview clips (`/media/...960x540.mp4`, `.640x360.`, preview loops).
fn is_preview_clip_url(raw_href: &str) -> bool {
    let lower = raw_href.trim().to_ascii_lowercase();
    if lower.contains("/media/")
        && (lower.contains("960x540")
            || lower.contains("640x360")
            || lower.contains("480x270")
            || lower.contains("364x205")
            || lower.contains("preview"))
    {
        return true;
    }
    lower.contains("/i/c/") || lower.contains("preview.mp4")
}

/// Extract every real downloadable `.mp4` / `/dl/` variant from a `motionbgs.com` wallpaper detail page,
/// strictly excluding `<video><source>` preview loops (`/media/...960x540.mp4`) and ranking highest
/// resolution + highest advertised bitrate/size first.
pub fn extract_detail_download_links(html: &str) -> Vec<DetailDownloadOption> {
    let section = if let Some(dl_pos) = html
        .find("<div class=download>")
        .or_else(|| html.find("<div class=\"download\">"))
    {
        &html[dl_pos..]
    } else {
        html
    };

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut pos = 0usize;

    while let Some(a_rel) = section[pos..].find("<a ") {
        let a_start = pos + a_rel;
        let Some(a_end_rel) = section[a_start..].find("</a>") else {
            break;
        };
        let a_block = &section[a_start..a_start + a_end_rel + 4];
        pos = a_start + a_end_rel + 4;

        let Some(gt) = a_block.find('>') else {
            continue;
        };
        let Some(href) = extract_html_attr(&a_block[..=gt], "href") else {
            continue;
        };
        let href_lower = href.to_ascii_lowercase();
        let is_dl_endpoint = href_lower.starts_with("/dl/") || href_lower.contains("/dl/");
        let is_direct_mp4 = href_lower.ends_with(".mp4") && !is_preview_clip_url(href);
        if (!is_dl_endpoint && !is_direct_mp4) || is_preview_clip_url(href) {
            continue;
        }
        let full_url = resolve_motionbgs_url(href);
        if !seen.insert(full_url.clone()) {
            continue;
        }

        let (default_w, default_h, default_tier) =
            if href_lower.contains("/dl/4k/") || href_lower.contains("3840x2160") {
                (3840, 2160, "4K")
            } else if href_lower.contains("/dl/2k/") || href_lower.contains("2560x1440") {
                (2560, 1440, "2K")
            } else if href_lower.contains("/dl/hd/") || href_lower.contains("1920x1080") {
                (1920, 1080, "1080p")
            } else {
                (0, 0, "HD")
            };

        let (width, height) = parse_dims_from_text(a_block).unwrap_or((default_w, default_h));
        let tier_label = if width >= 3840 || height >= 2160 {
            "4K".to_string()
        } else if width >= 2560 || height >= 1440 {
            "2K".to_string()
        } else if width >= 1920 || height >= 1080 {
            "1080p".to_string()
        } else {
            default_tier.to_string()
        };
        let advertised_size = parse_size_paren_from_text(a_block);
        let advertised_bytes = advertised_size
            .as_deref()
            .map(parse_size_bytes)
            .unwrap_or(0);

        out.push(DetailDownloadOption {
            tier_label,
            width,
            height,
            advertised_size,
            advertised_bytes,
            url: full_url,
        });
    }

    // Rank highest pixel area first, breaking ties by largest/highest-bitrate master file size.
    out.sort_by_key(|o| {
        std::cmp::Reverse((u64::from(o.width) * u64::from(o.height), o.advertised_bytes))
    });
    out
}

/// Pure deterministic ordering of candidate `(tier_label, url)` streams for unit tests & selection.
#[cfg(test)]
pub fn order_download_candidates(
    detail_links: &[DetailDownloadOption],
    item: &DiscoverItem,
    quality: DiscoverQuality,
) -> Vec<(String, String)> {
    resolve_download_candidates_inner(detail_links, item, quality, None)
}

/// Resolve and rank all downloadable `.mp4` candidates for `quality`, performing a lightweight HTTP `HEAD`
/// tie-break whenever multiple streams share the top resolution (or size/resolution is ambiguous) so
/// **`Best Quality (True 4K)`** ALWAYS downloads the largest, highest-bitrate master stream.
pub fn resolve_download_url(
    detail_links: &[DetailDownloadOption],
    item: &DiscoverItem,
    quality: DiscoverQuality,
) -> Vec<(String, String)> {
    resolve_download_candidates_inner(detail_links, item, quality, Some(&item.page_url))
}

fn resolve_download_candidates_inner(
    detail_links: &[DetailDownloadOption],
    item: &DiscoverItem,
    quality: DiscoverQuality,
    head_referer: Option<&str>,
) -> Vec<(String, String)> {
    #[derive(Clone)]
    struct Cand {
        label: String,
        area: u64,
        height: u32,
        bytes: u64,
        url: String,
    }

    let mut candidates: Vec<Cand> = if !detail_links.is_empty() {
        detail_links
            .iter()
            .map(|d| Cand {
                label: d.tier_label.clone(),
                area: u64::from(d.width) * u64::from(d.height),
                height: d.height.max(d.width * 9 / 16),
                bytes: d.advertised_bytes,
                url: d.url.clone(),
            })
            .collect()
    } else {
        let mut fallback = Vec::new();
        if let Some(ref u4k) = item.download_url_4k
            && !u4k.is_empty()
        {
            fallback.push(Cand {
                label: "4K".to_string(),
                area: 3840 * 2160,
                height: 2160,
                bytes: 0,
                url: u4k.clone(),
            });
        }
        if let Some(ref u2k) = item.download_url_2k
            && !u2k.is_empty()
        {
            fallback.push(Cand {
                label: "2K".to_string(),
                area: 2560 * 1440,
                height: 1440,
                bytes: 0,
                url: u2k.clone(),
            });
        }
        if !item.download_url_hd.is_empty() {
            fallback.push(Cand {
                label: "1080p".to_string(),
                area: 1920 * 1080,
                height: 1080,
                bytes: 0,
                url: item.download_url_hd.clone(),
            });
        }
        fallback
    };

    let bucket_for = |height: u32| -> u8 {
        match quality.resolution {
            DiscoverResolution::Uhd4k => match height {
                2000.. => 0,
                1400..2000 => 1,
                900..1400 => 2,
                _ => 3,
            },
            DiscoverResolution::Hd1080p => match height {
                900..=1200 => 0,
                1400..=1600 => 1,
                2000.. => 2,
                _ => 3,
            },
        }
    };

    // If multiple links share the target resolution bucket or resolution/size is ambiguous, run
    // lightweight HTTP HEAD probes to discover exact `Content-Length` bytes so `Best Quality ON`
    // strictly wins the largest/highest-bitrate master (and `OFF` picks the lighter variant).
    if let Some(referer) = head_referer
        && candidates.len() >= 2
    {
        let best_bucket = candidates.iter().map(|c| bucket_for(c.height)).min().unwrap_or(3);
        let bucket_count = candidates
            .iter()
            .filter(|c| bucket_for(c.height) == best_bucket)
            .count();
        let has_ambiguous = candidates.iter().any(|c| c.area == 0);
        let bucket_missing_size = candidates
            .iter()
            .filter(|c| bucket_for(c.height) == best_bucket)
            .any(|c| c.bytes == 0);

        if (bucket_count > 1 && bucket_missing_size) || has_ambiguous {
            for c in &mut candidates {
                if (bucket_for(c.height) == best_bucket || c.area == 0)
                    && c.bytes == 0
                    && let Ok((len, _)) = probe_mp4_endpoint(&c.url, referer)
                    && len > 0
                {
                    c.bytes = len;
                }
            }
        }
    }

    candidates.sort_by_key(|c| {
        let bucket = bucket_for(c.height);
        if quality.best_quality {
            // Highest-bitrate / largest master stream inside the target resolution bucket.
            (bucket, std::cmp::Reverse(c.area), std::cmp::Reverse(c.bytes))
        } else {
            // Lighter, faster-downloading variant inside the target resolution bucket
            // (known smaller byte sizes first; unknown `0` ordered after known sizes).
            let light_bytes = if c.bytes == 0 { u64::MAX } else { c.bytes };
            (bucket, std::cmp::Reverse(c.area), std::cmp::Reverse(u64::MAX - light_bytes))
        }
    });

    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|c| seen.insert(c.url.clone()))
        .map(|c| (c.label, c.url))
        .collect()
}

/// Evict oldest cached thumbnails when `cache_dir` exceeds `max_files` or `max_bytes`
/// so `%APPDATA%\OurWallpaper\cache\discover` stays cleanly bounded over months of browsing.
fn evict_discover_cache_if_oversized(
    cache_dir: &Path,
    max_files: usize,
    target_files: usize,
    max_bytes: u64,
    target_bytes: u64,
) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
    let mut total_bytes = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = entry.metadata()
            && meta.is_file()
        {
            let len = meta.len();
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            total_bytes = total_bytes.saturating_add(len);
            files.push((modified, len, p));
        }
    }
    if files.len() <= max_files && total_bytes <= max_bytes {
        return;
    }
    files.sort_by_key(|a| a.0);
    let mut remaining_files = files.len();
    for (_, len, path) in files {
        if remaining_files <= target_files && total_bytes <= target_bytes {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            remaining_files = remaining_files.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

/// Remove old low-res (`240×135`) cached thumbnails once when upgrading to crisp `v2_` `640×360` cache,
/// and enforce disk cache size limits.
fn purge_legacy_lowres_discover_cache(cache_dir: &Path) {
    CACHE_PURGED_ONCE.get_or_init(|| {
        let Ok(entries) = std::fs::read_dir(cache_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file()
                && let Some(name) = p.file_name().and_then(|n| n.to_str())
                && !name.starts_with(THUMB_CACHE_PREFIX)
            {
                let _ = std::fs::remove_file(&p);
            }
        }
        evict_discover_cache_if_oversized(
            cache_dir,
            MAX_DISCOVER_CACHE_FILES,
            TARGET_DISCOVER_CACHE_FILES,
            MAX_DISCOVER_CACHE_BYTES,
            TARGET_DISCOVER_CACHE_BYTES,
        );
    });
}

/// Translate raw `ureq` transport / HTTP status errors into calm, human-friendly messages
/// so internal Rust debug strings never leak into user-facing UI banners.
pub fn friendly_network_error(err: &ureq::Error) -> String {
    match err {
        ureq::Error::StatusCode(429) => {
            "Catalog is temporarily rate-limited. Wait a moment and click Retry.".to_string()
        }
        ureq::Error::StatusCode(500..=599) => {
            "Wallpaper catalog is temporarily unavailable (server error). Please click Retry in a moment.".to_string()
        }
        ureq::Error::StatusCode(404) => {
            "This wallpaper or catalog page is no longer available.".to_string()
        }
        ureq::Error::StatusCode(code) => {
            format!("Catalog returned an unexpected response (HTTP {code}). Please try again.")
        }
        ureq::Error::Timeout(_) => {
            "Connection timed out. Check your internet connection and click Retry.".to_string()
        }
        ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => {
            "Unable to connect — you appear to be offline or the catalog is unreachable.".to_string()
        }
        ureq::Error::Tls(_) => {
            "Secure connection failed. Check your system clock or network proxy and try again.".to_string()
        }
        ureq::Error::Io(_) => {
            "Network connection was interrupted. Please check your connection and click Retry.".to_string()
        }
        _ => "Unable to reach the wallpaper catalog right now. Please check your connection and click Retry.".to_string(),
    }
}

/// Fetch a page of live wallpapers from `motionbgs.com` (category, search, or explicit `next_page_url`).
pub fn fetch_discover_page(url: &str) -> Result<DiscoverPage> {
    let agent = build_http_agent(20);
    let mut resp = match agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "text/html,application/xhtml+xml")
        .call()
    {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(404)) if url.contains("/search") => {
            return Ok(DiscoverPage {
                items: Vec::new(),
                next_page_url: None,
            });
        }
        Err(err) => {
            log::warn!("Discover catalog request failed ({url}): {err}");
            bail!("{}", friendly_network_error(&err));
        }
    };
    let html = resp
        .body_mut()
        .read_to_string()
        .map_err(|err| {
            log::warn!("Discover catalog response read failed ({url}): {err}");
            anyhow::anyhow!("Connection interrupted while loading wallpapers. Click Retry to try again.")
        })?;
    let page = parse_motionbgs_listing_html(&html);
    Ok(page)
}

/// Load a crisp `640×360` RGBA thumbnail from `%APPDATA%\OurWallpaper\cache\discover` (`v2_` cache)
/// or fetch the highest-res `960×540` preview from `motionbgs.com` and downscale with `Lanczos3`.
pub fn load_or_fetch_discover_thumbnail_rgba(id: &str, thumb_url: &str) -> Result<Vec<u8>> {
    let cache_dir = discover_cache_dir();
    purge_legacy_lowres_discover_cache(&cache_dir);

    let mut safe_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if safe_id.is_empty() {
        safe_id = crate::config::deterministic_file_wallpaper_id(thumb_url);
    }
    let cache_path = cache_dir.join(format!("{THUMB_CACHE_PREFIX}{safe_id}.jpg"));

    let raw_bytes = if cache_path.is_file() {
        std::fs::read(&cache_path).ok()
    } else {
        None
    };

    let bytes = match raw_bytes {
        Some(b) if b.len() >= 1024 => b,
        _ => {
            // Try crisp 960x540 poster first, falling back to 640x360 and then the original URL.
            let mut candidates = Vec::with_capacity(3);
            let url_960 = upgrade_motionbgs_thumb_url(thumb_url, "960x540");
            let url_640 = upgrade_motionbgs_thumb_url(thumb_url, "640x360");
            candidates.push(url_960);
            if !candidates.contains(&url_640) {
                candidates.push(url_640);
            }
            if !candidates.iter().any(|u| u == thumb_url) {
                candidates.push(thumb_url.to_string());
            }

            let agent = build_http_agent(15);
            let mut fetched = None;
            let mut last_err = String::new();
            for cand in candidates {
                match agent
                    .get(&cand)
                    .header("User-Agent", USER_AGENT)
                    .header("Referer", MOTIONBGS_BASE)
                    .call()
                {
                    Ok(mut resp) => {
                        let mut buf = Vec::with_capacity(64 * 1024);
                        if resp.body_mut().as_reader().read_to_end(&mut buf).is_ok()
                            && buf.len() >= 512
                        {
                            fetched = Some(buf);
                            break;
                        }
                    }
                    Err(e) => {
                        last_err = e.to_string();
                    }
                }
            }

            let buf = fetched.with_context(|| {
                format!("Failed to fetch high-res preview thumbnail ({thumb_url}): {last_err}")
            })?;

            if std::fs::create_dir_all(&cache_dir).is_ok() {
                let seq = CACHE_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
                let part = cache_dir.join(format!(
                    "{THUMB_CACHE_PREFIX}{safe_id}.{}.{seq}.part",
                    std::process::id()
                ));
                if std::fs::write(&part, &buf).is_ok() {
                    if std::fs::rename(&part, &cache_path).is_err() {
                        let _ = std::fs::remove_file(&part);
                    }
                    if seq.is_multiple_of(32) {
                        evict_discover_cache_if_oversized(
                            &cache_dir,
                            MAX_DISCOVER_CACHE_FILES,
                            TARGET_DISCOVER_CACHE_FILES,
                            MAX_DISCOVER_CACHE_BYTES,
                            TARGET_DISCOVER_CACHE_BYTES,
                        );
                    }
                }
            }
            buf
        }
    };

    let img = image::load_from_memory(&bytes).context("Failed to decode Discover thumbnail")?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        bail!("Empty Discover thumbnail image");
    }
    Ok(resize_rgba_cover(
        rgba.as_raw(),
        w,
        h,
        THUMB_WIDTH,
        THUMB_HEIGHT,
    ))
}

fn sanitize_filename_stem(raw: &str, fallback: &str) -> String {
    crate::config::sanitize_windows_filename(raw, fallback, 56)
}

/// Return the first non-existing ` (N)` sibling of `path` (e.g. `Name [discover_1] (2).mp4`).
fn unique_sibling_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or(Path::new("."));
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("wallpaper");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    for n in 2..1000u32 {
        let cand = parent.join(format!("{stem} ({n}).{ext}"));
        if !cand.exists() {
            return cand;
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    parent.join(format!("{stem} ({nanos:x}).{ext}"))
}

fn format_dl_progress(done: u64, total: u64, bytes_per_sec: f64) -> (f32, String) {
    let done_mb = done as f64 / (1024.0 * 1024.0);
    let mb_s = bytes_per_sec / (1024.0 * 1024.0);
    let speed_str = if mb_s >= 0.1 {
        format!(" · {mb_s:.1} MB/s")
    } else if bytes_per_sec > 0.0 {
        format!(" · {:.0} KB/s", bytes_per_sec / 1024.0)
    } else {
        String::new()
    };
    if total > 0 {
        let total_mb = total as f64 / (1024.0 * 1024.0);
        let frac = (done as f64 / total as f64).clamp(0.0, 1.0) as f32;
        let pct = (frac * 100.0).round().clamp(0.0, 100.0) as u32;
        (
            frac,
            format!("{done_mb:.1} / {total_mb:.1} MB ({pct}%){speed_str}"),
        )
    } else {
        (0.0, format!("{done_mb:.1} MB{speed_str}"))
    }
}

/// Probe `Content-Length` and `Accept-Ranges: bytes` via HTTP `HEAD`.
fn probe_mp4_endpoint(url: &str, referer: &str) -> Result<(u64, bool)> {
    let agent = build_http_agent(15);
    let resp = agent
        .head(url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", referer)
        .call()
        .with_context(|| format!("Failed to contact video stream ({url})"))?;
    let content_len = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let supports_ranges = resp
        .headers()
        .get("accept-ranges")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("bytes"));
    Ok((content_len, supports_ranges))
}

/// Cancel-responsive read helper using short 1s per-read socket timeouts so mid-stream
/// cancellation exits promptly (< 1s) even on stalled TCP servers, while allowing slow CDNs
/// up to `max_timeouts` consecutive 1s pauses.
fn read_chunk_cancellable<R: Read>(
    reader: &mut R,
    buf: &mut [u8],
    cancel: &AtomicBool,
    failed: Option<&AtomicBool>,
    max_timeouts: u32,
) -> std::io::Result<usize> {
    let mut timeouts = 0u32;
    loop {
        if cancel.load(Ordering::Relaxed) || failed.is_some_and(|f| f.load(Ordering::Relaxed)) {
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
                ) =>
            {
                if cancel.load(Ordering::Relaxed)
                    || failed.is_some_and(|f| f.load(Ordering::Relaxed))
                {
                    return Ok(0);
                }
                timeouts += 1;
                if timeouts >= max_timeouts {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }
    }
}

/// RAII cleanup guard ensuring temporary `.part` files are always deleted on cancel or error.
struct PartFileCleanupGuard<'a>(&'a Path);

impl Drop for PartFileCleanupGuard<'_> {
    fn drop(&mut self) {
        if self.0.exists() {
            let _ = std::fs::remove_file(self.0);
        }
    }
}

/// Download a direct `.mp4` using 4 parallel HTTP Range connections when supported,
/// falling back cleanly to single-stream `ureq` download. Returns `Ok(true)` if complete,
/// `Ok(false)` if cancelled.
fn download_mp4_fast<F>(
    url: &str,
    referer: &str,
    dest_part: &Path,
    cancel: &Arc<AtomicBool>,
    on_update: &mut F,
) -> Result<bool>
where
    F: FnMut(DownloadUpdate),
{
    if cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }
    let (total_bytes, supports_ranges) = probe_mp4_endpoint(url, referer).unwrap_or((0, false));
    if cancel.load(Ordering::Relaxed) {
        return Ok(false);
    }

    if supports_ranges && total_bytes >= MIN_PARALLEL_BYTES {
        match download_mp4_parallel(url, referer, dest_part, total_bytes, cancel, on_update) {
            Ok(done) => return Ok(done),
            Err(err) => {
                if cancel.load(Ordering::Relaxed) {
                    let _ = std::fs::remove_file(dest_part);
                    return Ok(false);
                }
                log::warn!("Parallel Range download fallback to single-stream ({err})");
                let _ = std::fs::remove_file(dest_part);
            }
        }
    }

    // Single-stream fallback (1s per-read timeout with retry keeps cancel latency <= 1s)
    let agent = build_http_agent(1);
    let mut resp = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", referer)
        .call()
        .map_err(|err| {
            log::warn!("Discover stream request failed ({url}): {err}");
            anyhow::anyhow!("{}", friendly_network_error(&err))
        })?;

    let stream_total = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(total_bytes);

    let mut reader = resp.body_mut().as_reader();
    let mut file = std::fs::File::create(dest_part)?;
    let mut buf = [0u8; 32 * 1024];
    let mut done = 0u64;
    let started = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(dest_part);
            return Ok(false);
        }
        let n = read_chunk_cancellable(&mut reader, &mut buf, cancel, None, 20)?;
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(dest_part);
            return Ok(false);
        }
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        done += n as u64;
        if last_emit.elapsed() >= Duration::from_millis(80) {
            let speed = done as f64 / started.elapsed().as_secs_f64().max(0.05);
            let (frac, msg) = format_dl_progress(done, stream_total, speed);
            on_update(DownloadUpdate::Progress {
                fraction: frac,
                message: msg,
            });
            last_emit = Instant::now();
        }
    }

    file.flush()?;
    let speed = done as f64 / started.elapsed().as_secs_f64().max(0.05);
    let (frac, msg) = format_dl_progress(done, stream_total.max(done), speed);
    on_update(DownloadUpdate::Progress {
        fraction: frac,
        message: msg,
    });
    Ok(true)
}

fn download_mp4_parallel<F>(
    url: &str,
    referer: &str,
    dest_part: &Path,
    total_bytes: u64,
    cancel: &Arc<AtomicBool>,
    on_update: &mut F,
) -> Result<bool>
where
    F: FnMut(DownloadUpdate),
{
    // Pre-allocate destination file so each parallel Range worker writes directly at its byte offset.
    {
        let f = std::fs::File::create(dest_part)?;
        f.set_len(total_bytes)?;
    }

    let chunk_size = total_bytes.div_ceil(PARALLEL_WORKERS as u64);
    let downloaded = Arc::new(AtomicU64::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let open_writers = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::with_capacity(PARALLEL_WORKERS);

    struct WriterGuard(Arc<AtomicUsize>);
    impl Drop for WriterGuard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Release);
        }
    }

    for idx in 0..PARALLEL_WORKERS {
        let start = idx as u64 * chunk_size;
        if start >= total_bytes {
            break;
        }
        let end = ((idx as u64 + 1) * chunk_size - 1).min(total_bytes - 1);
        let url_c = url.to_string();
        let ref_c = referer.to_string();
        let path_c = dest_part.to_path_buf();
        let dl_c = Arc::clone(&downloaded);
        let cancel_c = Arc::clone(cancel);
        let fail_c = Arc::clone(&failed);
        let writers_c = Arc::clone(&open_writers);

        handles.push(std::thread::spawn(move || -> Result<()> {
            let res: Result<()> = (|| {
                if cancel_c.load(Ordering::Relaxed) || fail_c.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let agent = build_http_agent(1);
                let mut resp = agent
                    .get(&url_c)
                    .header("User-Agent", USER_AGENT)
                    .header("Referer", &ref_c)
                    .header("Range", &format!("bytes={start}-{end}"))
                    .call()?;
                // Re-check cancel BEFORE opening `dest_part` so a CDN-throttled worker whose
                // headers arrive after cancellation never touches or locks the deleted `.part` file.
                if cancel_c.load(Ordering::Relaxed) || fail_c.load(Ordering::Relaxed) {
                    return Ok(());
                }
                if resp.status().as_u16() != 206 {
                    bail!("Server did not honor byte range request");
                }
                let mut reader = resp.body_mut().as_reader();
                writers_c.fetch_add(1, Ordering::AcqRel);
                let _writer_guard = WriterGuard(Arc::clone(&writers_c));
                if cancel_c.load(Ordering::Relaxed) || fail_c.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let mut file = std::fs::OpenOptions::new().write(true).open(&path_c)?;
                file.seek(SeekFrom::Start(start))?;
                let mut buf = [0u8; 32 * 1024];
                let mut written = 0u64;
                let expected = end - start + 1;

                while written < expected {
                    if cancel_c.load(Ordering::Relaxed) || fail_c.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    let to_read = (expected - written).min(buf.len() as u64) as usize;
                    let n = read_chunk_cancellable(
                        &mut reader,
                        &mut buf[..to_read],
                        &cancel_c,
                        Some(&fail_c),
                        15,
                    )?;
                    if n == 0 {
                        break;
                    }
                    file.write_all(&buf[..n])?;
                    written += n as u64;
                    dl_c.fetch_add(n as u64, Ordering::Relaxed);
                }
                file.flush()?;
                if written != expected && !cancel_c.load(Ordering::Relaxed) {
                    bail!("Incomplete chunk ({written}/{expected} bytes)");
                }
                Ok(())
            })();
            if res.is_err() {
                fail_c.store(true, Ordering::SeqCst);
            }
            res
        }));
    }

    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            // Wait only for workers that actually hold an open write handle on `dest_part`
            // (typically <50ms), never blocking on sibling workers still awaiting CDN response headers.
            let wait_deadline = Instant::now() + Duration::from_millis(1200);
            while open_writers.load(Ordering::Acquire) > 0 && Instant::now() < wait_deadline {
                std::thread::sleep(Duration::from_millis(15));
            }
            let _ = crate::config::remove_path_with_retry(dest_part, false);
            return Ok(false);
        }

        let done = downloaded.load(Ordering::Relaxed);
        let speed = done as f64 / started.elapsed().as_secs_f64().max(0.05);
        let (frac, msg) = format_dl_progress(done, total_bytes, speed);
        on_update(DownloadUpdate::Progress {
            fraction: frac,
            message: msg,
        });

        if handles.iter().all(|h| h.is_finished()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }

    let mut first_err: Option<anyhow::Error> = None;
    for h in handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) if first_err.is_none() => first_err = Some(e),
            Err(_) if first_err.is_none() => {
                first_err = Some(anyhow::anyhow!("Parallel download worker panicked"));
            }
            _ => {}
        }
    }

    if cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(dest_part);
        return Ok(false);
    }
    if let Some(err) = first_err {
        let _ = std::fs::remove_file(dest_part);
        return Err(err);
    }

    let done = downloaded.load(Ordering::Relaxed);
    let speed = done as f64 / started.elapsed().as_secs_f64().max(0.05);
    let (frac, msg) = format_dl_progress(done, total_bytes, speed);
    on_update(DownloadUpdate::Progress {
        fraction: frac,
        message: msg,
    });
    Ok(true)
}

/// Download a `Discover` live wallpaper directly into `out_dir`, auditing the detail page for the
/// highest-bitrate master `.mp4` link matching `quality`, verifying exact decoded pixel dimensions,
/// FPS, and size via Windows Media Foundation, and emitting `DownloadUpdate::Completed`.
pub fn download_discover_wallpaper<F>(
    item: &DiscoverItem,
    out_dir: &Path,
    quality: DiscoverQuality,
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

    crate::config::check_destination_writable_and_space(out_dir, 64 * 1024 * 1024)?;

    let stem = sanitize_filename_stem(&item.title, "Live_Wallpaper");
    let mut dest_path = out_dir.join(format!("{stem} [discover_{}].mp4", item.id));
    let part_path = out_dir.join(format!(".{stem}_discover_{}.part", item.id));
    let _ = std::fs::remove_file(&part_path);
    let _part_cleanup = PartFileCleanupGuard(&part_path);

    // Fetch the detail page briefly (~0.25s) to inspect all downloadable `.mp4` variants,
    // excluding preview loops and selecting the largest/highest-bitrate master for `BestTrue4k`.
    on_update(DownloadUpdate::Progress {
        fraction: 0.0,
        message: "Selecting best master stream...".to_string(),
    });
    let detail_links = build_http_agent(12)
        .get(&item.page_url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "text/html,application/xhtml+xml")
        .call()
        .ok()
        .and_then(|mut r| r.body_mut().read_to_string().ok())
        .map(|html| extract_detail_download_links(&html))
        .unwrap_or_default();

    let urls = resolve_download_url(&detail_links, item, quality);
    if urls.is_empty() {
        bail!("No downloadable video stream found for '{}'", item.title);
    }

    let mut last_err = String::new();
    for (tier_label, dl_url) in urls {
        if cancel.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&part_path);
            on_update(DownloadUpdate::Cancelled);
            return Ok(());
        }

        on_update(DownloadUpdate::Progress {
            fraction: 0.0,
            message: format!("Connecting ({tier_label})..."),
        });

        match download_mp4_fast(&dl_url, &item.page_url, &part_path, &cancel, &mut on_update) {
            Ok(false) => {
                let _ = std::fs::remove_file(&part_path);
                on_update(DownloadUpdate::Cancelled);
                return Ok(());
            }
            Ok(true) => {}
            Err(err) => {
                log::warn!("Discover download ({tier_label}) failed for {}: {err}", item.id);
                last_err = err.to_string();
                let _ = std::fs::remove_file(&part_path);
                continue;
            }
        }

        // Rename temporarily to `.mp4` so Media Foundation inspects container cleanly.
        // If an older copy is locked (e.g. it is the wallpaper currently playing on the desktop),
        // never fail the whole download: save next to it under a unique ` (2)`, ` (3)`... name.
        if dest_path.exists() {
            let _ = crate::config::remove_path_with_retry(&dest_path, false);
        }
        if dest_path.exists() {
            dest_path = unique_sibling_path(&dest_path);
        }
        std::fs::rename(&part_path, &dest_path)
            .with_context(|| format!("Failed to save {}", dest_path.display()))?;

        on_update(DownloadUpdate::Status("Verifying playback...".to_string()));
        let mut specs_res = probe_video_specs(&dest_path.to_string_lossy());
        if specs_res.is_err()
            && !cancel.load(Ordering::Relaxed)
            && find_ffmpeg_on_path().is_some()
            && let Some(fixed) = try_remux_or_transcode_with_ffmpeg(&dest_path, &cancel)
        {
            let check = probe_video_specs(&fixed.to_string_lossy());
            if check.is_ok() {
                let _ = std::fs::remove_file(&dest_path);
                let _ = std::fs::rename(&fixed, &dest_path);
                specs_res = check;
            } else {
                let _ = std::fs::remove_file(&fixed);
            }
        }

        if cancel.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&dest_path);
            let _ = std::fs::remove_file(&part_path);
            on_update(DownloadUpdate::Cancelled);
            return Ok(());
        }

        match specs_res {
            Ok(specs) => {
                let verified_badge = specs.formatted_badge_with_size();
                log::info!(
                    "Downloaded Discover wallpaper '{}' ({} | {:.1} Mbps via {}) -> {}",
                    item.title,
                    verified_badge,
                    specs.bitrate_mbps,
                    specs.decoder_desc,
                    dest_path.display()
                );
                on_update(DownloadUpdate::Status("Applying wallpaper...".to_string()));
                on_update(DownloadUpdate::Completed(DownloadedVideo {
                    title: item.title.clone(),
                    path: dest_path,
                    quality_label: verified_badge.clone(),
                    source_label: format!("{verified_badge} · Discover"),
                    kind: CustomWallpaperKind::YouTubeVideo,
                }));
                return Ok(());
            }
            Err(err) => {
                log::warn!(
                    "Discover stream ({tier_label}) failed decode verification: {err}"
                );
                last_err = err.to_string();
                let _ = std::fs::remove_file(&dest_path);
            }
        }
    }

    bail!("Could not download a playable stream for '{}' ({last_err}).", item.title)
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Automated CLI live verification (`ourwallpaper.exe --test-discover`):
/// 1. Fetches real listings across Discover categories (`Trending`, `Anime`, `Movies & TV`,
///    `Sci-Fi & Cyberpunk`, `Nature`, and `4K` filter), confirming >= 10 wallpapers each.
/// 2. Verifies crisp `640×360` Lanczos3 high-res thumbnail fetch & decode (`v2_` cache).
/// 3. Audits detail pages (`Ruiner Cyberpunk` & `Goku Mastered Ultra Instinct`) for true 4K links.
/// 4. Downloads 1 live 4K `.mp4` into a temp dir, reads REAL Media Foundation decoded pixel
///    dimensions, FPS, duration, file size, and bitrate (Mbps), and cleans up all temp files.
pub fn run_discover_live_test() -> Result<()> {
    println!("==========================================================================");
    println!("  OurWallpaper Live Discover Catalog & True 4K Download Verification");
    println!("==========================================================================");

    let test_routes = [
        ("Trending", DiscoverCategory::Trending.page_url_with_4k_filter(1, false)),
        ("4K Only (/4k/)", DiscoverCategory::Trending.page_url_with_4k_filter(1, true)),
        ("Anime", DiscoverCategory::Anime.page_url(1)),
        ("Movies & TV", DiscoverCategory::MoviesTv.page_url(1)),
        ("Sci-Fi & Cyberpunk", DiscoverCategory::SciFiCyberpunk.page_url(1)),
        ("Nature", DiscoverCategory::Nature.page_url(1)),
    ];

    let mut first_4k_item: Option<DiscoverItem> = None;
    for (idx, (label, url)) in test_routes.iter().enumerate() {
        let t0 = Instant::now();
        let page = fetch_discover_page(url)?;
        if page.items.len() < 10 {
            bail!(
                "Discover category '{label}' returned only {} items (expected >= 10)",
                page.items.len()
            );
        }
        println!(
            "[{}/{}] {:<20} : {} items in {:.2}s | sample='{}' ({}) | next_page={}",
            idx + 1,
            test_routes.len(),
            label,
            page.items.len(),
            t0.elapsed().as_secs_f64(),
            page.items[0].title,
            page.items[0].quality_badge,
            page.next_page_url.is_some()
        );
        if first_4k_item.is_none() {
            first_4k_item = page.items.iter().find(|i| i.has_4k).cloned();
        }
    }

    // Audit real detail pages (`Ruiner Cyberpunk` & `Goku Mastered Ultra Instinct`)
    for slug in ["/ruiner-cyberpunk", "/goku-mastered-ultra-instinct"] {
        let url = format!("{MOTIONBGS_BASE}{slug}");
        if let Ok(mut resp) = build_http_agent(12)
            .get(&url)
            .header("User-Agent", USER_AGENT)
            .call()
            && let Ok(html) = resp.body_mut().read_to_string()
        {
            let opts = extract_detail_download_links(&html);
            let summary: Vec<String> = opts
                .iter()
                .map(|o| {
                    format!(
                        "{} {}x{} ({})",
                        o.tier_label,
                        o.width,
                        o.height,
                        o.advertised_size.as_deref().unwrap_or("?")
                    )
                })
                .collect();
            println!("[Audit] {slug:<32} -> {}", summary.join(" | "));
        }
    }

    let sample = first_4k_item.context("No 4K Discover item available to test")?;

    // Verify high-res 640x360 Lanczos3 thumbnail fetch + decode
    let t_thumb = Instant::now();
    let thumb_rgba = load_or_fetch_discover_thumbnail_rgba(&sample.id, &sample.thumb_url)?;
    if thumb_rgba.len() != (THUMB_WIDTH * THUMB_HEIGHT * 4) as usize {
        bail!("Unexpected Discover thumbnail byte length: {}", thumb_rgba.len());
    }
    println!(
        "[Thumb] Decoded crisp {}x{} (Lanczos3) preview for '{}' in {:.2}s",
        THUMB_WIDTH,
        THUMB_HEIGHT,
        sample.title,
        t_thumb.elapsed().as_secs_f64()
    );

    // Live 4K download + real Media Foundation specs verification into temp dir (auto-cleaned)
    let temp_dir = std::env::temp_dir().join(format!(
        "ourwallpaper_discover_test_{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&temp_dir)?;
    let _guard = TempDirGuard(temp_dir.clone());

    let cancel = Arc::new(AtomicBool::new(false));
    let mut completed = None;
    let mut last_msg = String::new();
    let t_dl = Instant::now();
    download_discover_wallpaper(
        &sample,
        &temp_dir,
        DiscoverQuality::BEST_4K,
        cancel,
        |upd| match upd {
            DownloadUpdate::Progress { message, .. } => last_msg = message,
            DownloadUpdate::Status(s) => last_msg = s,
            DownloadUpdate::Completed(v) => completed = Some(v),
            _ => {}
        },
    )?;

    let vid = completed.with_context(|| format!("Download finished without video ({last_msg})"))?;
    let specs = probe_video_specs(&vid.path.to_string_lossy())?;
    let size_mb = specs.file_size_bytes as f64 / (1024.0 * 1024.0);
    let secs = t_dl.elapsed().as_secs_f64().max(0.05);
    println!(
        "[Live 4K MP4] PASS in {:.2}s ({:.1} MB @ {:.1} MB/s) | '{}' | Badge: '{}' | {:.1}s | {:.1} Mbps ({}) [temp cleaned]",
        secs,
        size_mb,
        size_mb / secs,
        vid.title,
        specs.formatted_badge_with_size(),
        specs.duration_secs,
        specs.bitrate_mbps,
        specs.decoder_desc
    );
    if specs.width < 3840 || specs.height < 2160 {
        bail!(
            "Expected genuine 3840x2160 4K stream for '{}', got {}x{}",
            vid.title,
            specs.width,
            specs.height
        );
    }
    let _ = std::fs::remove_file(&vid.path);

    println!("==========================================================================");
    println!("  DISCOVER LIVE VERIFICATION PASSED (Exit Code 0)");
    println!("==========================================================================");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_results_search_page_never_shows_unrelated_suggestions() {
        let no_results_html = r#"
        <html><body><main class=search><div><h1>No Results Found for 'zxqjklmnop9999'</h1>
        <p>Try a different search</p></div>
        <section class=mb-24><div class=tmb>
          <a title="Popular" href=/columbina-moongoddess><figure><picture>
            <img alt="c" src=/i/c/364x205/media/10478/columbina-moongoddess.3840x2160.jpg width=364>
          </picture></figure><span class=ttl>Columbina</span><span class=frm> 4K </span></a>
        </div></section></main></body></html>
        "#;
        let page = parse_motionbgs_listing_html(no_results_html);
        assert!(page.items.is_empty(), "suggestion grid must not be shown as search results");
        assert!(page.next_page_url.is_none());
    }

    #[test]
    fn formats_offline_dns_500_and_malformed_html_cleanly() {
        let offline = friendly_network_error(&ureq::Error::HostNotFound);
        assert!(offline.contains("offline") && !offline.contains("ureq"));
        let srv = friendly_network_error(&ureq::Error::StatusCode(503));
        assert!(srv.contains("server error") && !srv.contains("StatusCode"));
        let rate = friendly_network_error(&ureq::Error::StatusCode(429));
        assert!(rate.contains("rate-limited"));

        // Malformed / truncated / garbage HTML must never panic and returns empty cleanly
        for bad in [
            "",
            "<html><div class=tmb><a href=/broken",
            "<<<not html at all>>> \0 \u{FFFD}",
            "<main><div class=tmb><a href=\"/x\"><img src=\"/media/\"></a></div></main>",
        ] {
            let p = parse_motionbgs_listing_html(bad);
            assert!(p.items.is_empty());
        }
    }

    #[test]
    fn parses_motionbgs_listing_html_items_and_pagination() {
        let sample_html = r#"
        <main><section class=mb-24><div class=tmb>
          <a title="Columbina Moongoddess live wallpaper" href=/columbina-moongoddess>
            <figure><picture>
              <source srcset=/i/c/364x205/media/10478/columbina-moongoddess.3840x2160.jpg.webp type=image/webp>
              <img alt="columbina" src=/i/c/364x205/media/10478/columbina-moongoddess.3840x2160.jpg width=364>
            </picture></figure>
            <span class=ttl>Columbina &amp; Moon</span>
            <span class=frm> 4K </span>
          </a>
          <a title="Neon Drift live wallpaper" href="/neon-drift">
            <figure><picture>
              <img alt="neon" src="/i/c/364x205/media/9021/neon-drift.jpg" width="364">
            </picture></figure>
            <span class="ttl">Neon&#39;s Drift</span>
            <span class="frm"> HD </span>
          </a>
        </div>
        <section class=pag><a href=/tag:tv/2/> Next </a></section>
        </section></main>
        "#;

        let page = parse_motionbgs_listing_html(sample_html);
        assert_eq!(page.items.len(), 2);

        assert_eq!(page.items[0].id, "10478");
        assert_eq!(page.items[0].title, "Columbina & Moon");
        assert_eq!(page.items[0].quality_badge, "4K");
        assert!(page.items[0].has_4k);
        assert!(page.items[0].has_1080p);
        assert_eq!(
            page.items[0].download_url_4k.as_deref(),
            Some("https://motionbgs.com/dl/4k/10478/")
        );
        assert_eq!(
            page.items[0].thumb_url,
            "https://motionbgs.com/i/c/960x540/media/10478/columbina-moongoddess.3840x2160.jpg"
        );

        assert_eq!(page.items[1].id, "9021");
        assert_eq!(page.items[1].title, "Neon's Drift");
        assert_eq!(page.items[1].quality_badge, "1080p");
        assert!(!page.items[1].has_4k);
        assert!(page.items[1].has_1080p);
        assert_eq!(page.items[1].download_url_4k, None);

        assert!(page.items[0].has_4k);
        assert!(!page.items[1].has_4k);

        assert_eq!(
            page.next_page_url.as_deref(),
            Some("https://motionbgs.com/tag:tv/2/")
        );
    }

    #[test]
    fn selects_highest_bitrate_master_rejects_previews_and_respects_light_1080p() {
        let html = r#"
        <video><source src=/media/972/ruiner-cyberpunk.960x540.mp4 type=video/mp4></video>
        <a href=/media/972/ruiner-cyberpunk.960x540.mp4>Preview 960x540</a>
        <div class=download>
          <div><a href=/dl/4k/972-low rel=nofollow><div>4K Compressed (24.5Mb)</div><div>3840x2160 mp4 file</div></a></div>
          <div><a href=/dl/4k/972 rel=nofollow><div>4K Master (60.7Mb)</div><div>3840x2160 mp4 file</div></a></div>
          <div><a href=/dl/hd/972 rel=nofollow><div>HD Wallpaper (9.2Mb)</div><div>1920x1080 mp4 file</div></a></div>
        </div>
        "#;
        let links = extract_detail_download_links(html);
        // Must strictly exclude the 960x540 preview clip and rank the 60.7Mb 4K master above 24.5Mb 4K!
        assert_eq!(links.len(), 3);
        assert!(links.iter().all(|l| !l.url.contains("960x540")));
        assert_eq!(links[0].tier_label, "4K");
        assert_eq!(links[0].width, 3840);
        assert_eq!(links[0].height, 2160);
        assert_eq!(links[0].advertised_size.as_deref(), Some("60.7Mb"));
        assert_eq!(links[0].url, "https://motionbgs.com/dl/4k/972");
        assert!(links[0].advertised_bytes > links[1].advertised_bytes);

        let dummy_item = DiscoverItem {
            id: "972".into(),
            title: "Ruiner Cyberpunk".into(),
            quality_badge: "4K".into(),
            has_4k: true,
            has_2k: false,
            has_1080p: true,
            page_url: "https://motionbgs.com/ruiner-cyberpunk".into(),
            thumb_url: String::new(),
            preview_url: None,
            download_url_4k: Some("https://motionbgs.com/dl/4k/972/".into()),
            download_url_2k: None,
            download_url_hd: "https://motionbgs.com/dl/hd/972/".into(),
        };

        // Add a second lighter 1080p variant to verify Best Quality ON vs OFF independently on both 4K & 1080p
        let mut links_multi = links.clone();
        links_multi.push(DetailDownloadOption {
            tier_label: "1080p".into(),
            width: 1920,
            height: 1080,
            advertised_size: Some("4.1Mb".into()),
            advertised_bytes: 4_300_000,
            url: "https://motionbgs.com/dl/hd-light/972".into(),
        });

        let ordered_best_4k =
            order_download_candidates(&links_multi, &dummy_item, DiscoverQuality::BEST_4K);
        assert_eq!(ordered_best_4k[0].0, "4K");
        assert_eq!(ordered_best_4k[0].1, "https://motionbgs.com/dl/4k/972");

        let ordered_light_4k =
            order_download_candidates(&links_multi, &dummy_item, DiscoverQuality::LIGHT_4K);
        assert_eq!(ordered_light_4k[0].0, "4K");
        assert_eq!(ordered_light_4k[0].1, "https://motionbgs.com/dl/4k/972-low");

        let ordered_best_1080 =
            order_download_candidates(&links_multi, &dummy_item, DiscoverQuality::BEST_1080P);
        assert_eq!(ordered_best_1080[0].0, "1080p");
        assert_eq!(ordered_best_1080[0].1, "https://motionbgs.com/dl/hd/972");

        let ordered_light_1080 =
            order_download_candidates(&links_multi, &dummy_item, DiscoverQuality::LIGHT_1080P);
        assert_eq!(ordered_light_1080[0].0, "1080p");
        assert_eq!(ordered_light_1080[0].1, "https://motionbgs.com/dl/hd-light/972");

        // Strict 4K resolution filter must exclude 1080p-only cards while 1080p mode keeps all
        let mixed = vec![
            dummy_item.clone(),
            DiscoverItem {
                id: "501".into(),
                title: "Conch Street".into(),
                quality_badge: "1080p".into(),
                has_4k: false,
                has_2k: false,
                has_1080p: true,
                page_url: "https://motionbgs.com/conch-street".into(),
                thumb_url: String::new(),
                preview_url: None,
                download_url_4k: None,
                download_url_2k: None,
                download_url_hd: "https://motionbgs.com/dl/hd/501/".into(),
            },
        ];
        let strict_4k = filter_items_for_resolution(&mixed, DiscoverResolution::Uhd4k);
        assert_eq!(strict_4k.len(), 1);
        assert_eq!(strict_4k[0].title, "Ruiner Cyberpunk");
        let all_1080 = filter_items_for_resolution(&mixed, DiscoverResolution::Hd1080p);
        assert_eq!(all_1080.len(), 2);
    }

    #[test]
    fn builds_category_movies_tv_and_4k_only_urls_cleanly() {
        assert_eq!(DiscoverCategory::Trending.page_url(1), "https://motionbgs.com/");
        assert_eq!(
            DiscoverCategory::Trending.page_url_with_4k_filter(1, true),
            "https://motionbgs.com/4k/"
        );
        assert_eq!(
            DiscoverCategory::Trending.page_url_with_4k_filter(2, true),
            "https://motionbgs.com/4k/2/"
        );
        assert_eq!(DiscoverCategory::MoviesTv.page_url(1), "https://motionbgs.com/tag:tv/");
        assert_eq!(DiscoverCategory::MoviesTv.page_url(2), "https://motionbgs.com/tag:tv/2/");
        assert_eq!(search_url("cyberpunk city"), "https://motionbgs.com/search?q=cyberpunk+city");
    }

    #[test]
    fn classifies_true_4k_2k_and_1080p_ground_truth_badges_honestly() {
        let mk = |w, h, fps, mb: f64| crate::engine::video::VideoSpecs {
            width: w,
            height: h,
            fps,
            duration_secs: 15.0,
            file_size_bytes: (mb * 1024.0 * 1024.0) as u64,
            bitrate_mbps: 25.0,
            decoder_desc: "NV12".into(),
        };
        assert_eq!(
            mk(3840, 2160, 60, 54.0).formatted_badge_with_size(),
            "TRUE 4K · 3840×2160 · 60 FPS · 54.0 MB"
        );
        assert_eq!(
            mk(2560, 1440, 60, 28.5).formatted_badge_with_size(),
            "2K · 2560×1440 · 60 FPS · 28.5 MB"
        );
        assert_eq!(
            mk(1920, 1080, 30, 9.2).formatted_badge_with_size(),
            "1080p · 1920×1080 · 30 FPS · 9.2 MB"
        );
        assert_eq!(
            mk(1280, 720, 30, 4.1).formatted_badge_with_size(),
            "720p · 1280×720 · 30 FPS · 4.1 MB"
        );
    }

    #[test]
    fn evicts_oldest_discover_cache_files_and_decodes_unicode_entities_safely() {
        assert_eq!(
            decode_html_entities("кот &amp; 🌌 &#x27;ok&#x27;"),
            "кот & 🌌 'ok'"
        );
        assert_eq!(sanitize_filename_stem("CON", "fallback"), "_CON");

        let tmp = std::env::temp_dir().join(format!(
            "ourwallpaper_cache_evict_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let _guard = TempDirGuard(tmp.clone());
        for i in 0..8 {
            std::fs::write(tmp.join(format!("v2_{i}.jpg")), vec![0xAAu8; 2048]).unwrap();
        }
        evict_discover_cache_if_oversized(&tmp, 5, 3, 1024 * 1024, 1024 * 1024);
        let remaining = std::fs::read_dir(&tmp).unwrap().count();
        assert_eq!(remaining, 3);
    }

    #[test]
    fn preview_url_derivation_detail_extraction_and_preview_cache_eviction_work() {
        assert_eq!(
            derive_motionbgs_preview_url("https://motionbgs.com/media/1234/neon-samurai.640x360.jpg")
                .as_deref(),
            Some("https://motionbgs.com/media/1234/neon-samurai.960x540.mp4")
        );
        assert_eq!(
            derive_motionbgs_preview_url("https://motionbgs.com/media/5678/cyber-city.jpg")
                .as_deref(),
            Some("https://motionbgs.com/media/5678/cyber-city.960x540.mp4")
        );
        assert!(derive_motionbgs_preview_url("https://example.com/unrelated.png").is_none());

        let detail_html = r#"<video autoplay loop muted><source src="/media/999/rain-street.960x540.mp4" type="video/mp4"></video>"#;
        assert_eq!(
            extract_detail_preview_url(detail_html).as_deref(),
            Some("https://motionbgs.com/media/999/rain-street.960x540.mp4")
        );

        // Preview cache enforces both max_files and max_bytes and cleans stray .part files
        let tmp = std::env::temp_dir().join(format!(
            "ourwallpaper_preview_evict_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let _guard = TempDirGuard(tmp.clone());

        for i in 0..6 {
            std::fs::write(tmp.join(format!("p_{i}.mp4")), vec![0x11u8; 4096]).unwrap();
        }
        // Active in-flight .part file (<30s old) must be preserved, while .mp4 files respect the 12KB budget
        std::fs::write(tmp.join("p_inflight.part"), vec![0x22u8; 512]).unwrap();
        evict_preview_cache(&tmp, 4, 12 * 1024);

        let files: Vec<String> = std::fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(files.iter().any(|n| n == "p_inflight.part"));
        let mp4_count = files.iter().filter(|n| n.ends_with(".mp4")).count();
        assert!(mp4_count <= 3, "expected <= 3 mp4 files under 12KB budget, got {mp4_count}");
    }
}
