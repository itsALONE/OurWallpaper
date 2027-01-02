use crate::engine::egress::{IMAGE_ACCEPT, MediaRequest, VIDEO_ACCEPT};
use crate::config::{CustomCatalogSource, CustomWallpaperKind, app_data_dir};
use crate::engine::net_accel::{
    AccelDownloadOptions, browser_media_headers, download_url_accelerated, origin_referer_for_url,
};
use crate::engine::thumbnail::{THUMB_HEIGHT, THUMB_WIDTH, resize_rgba_cover};
use crate::engine::video::probe_video_specs;
use crate::engine::youtube::{
    DownloadUpdate, DownloadedVideo, find_ffmpeg_on_path, try_remux_or_transcode_with_ffmpeg,
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const REMOTE_CATALOG_URL: &str =
    "https://raw.githubusercontent.com/itsALONE/OurWallpaper/main/catalog.json";
const EMBEDDED_CATALOG_JSON: &str = include_str!("../../catalog.json");
const CATALOG_CACHE_TTL: Duration = Duration::from_secs(300);
const CATALOG_FETCH_TIMEOUT_SECS: u64 = 6;
const MAX_CUSTOM_CATALOG_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CUSTOM_CATALOG_ITEMS: usize = 500;
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const THUMB_CACHE_PREFIX: &str = "v4_";
const MAX_DISCOVER_CACHE_FILES: usize = 250;
const TARGET_DISCOVER_CACHE_FILES: usize = 180;
const MAX_DISCOVER_CACHE_BYTES: u64 = 40 * 1024 * 1024;
const TARGET_DISCOVER_CACHE_BYTES: u64 = 30 * 1024 * 1024;
const MAX_PREVIEW_CACHE_FILES: usize = 40;
const MAX_PREVIEW_CACHE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_PREVIEW_CLIP_BYTES: u64 = 6 * 1024 * 1024;

type CatalogCache = Mutex<Option<(Instant, Vec<DiscoverItem>)>>;
type CustomCatalogCache = Mutex<std::collections::HashMap<String, (Instant, Vec<DiscoverItem>)>>;

static CACHE_PURGED_ONCE: OnceLock<()> = OnceLock::new();
static CACHE_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static CATALOG_MEM_CACHE: OnceLock<CatalogCache> = OnceLock::new();
static CUSTOM_CATALOG_CACHE: OnceLock<CustomCatalogCache> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscoverCategory {
    All,
    Nature,
    Cars,
    MoviesTv,
    SpaceSciFi,
    Gaming,
    Abstract,
}

impl DiscoverCategory {
    pub const ALL: [DiscoverCategory; 7] = [
        Self::All,
        Self::Nature,
        Self::Cars,
        Self::MoviesTv,
        Self::SpaceSciFi,
        Self::Gaming,
        Self::Abstract,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Nature => "Nature",
            Self::Cars => "Cars",
            Self::MoviesTv => "Movies & TV",
            Self::SpaceSciFi => "Space & Sci-Fi",
            Self::Gaming => "Gaming",
            Self::Abstract => "Abstract",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Nature => "nature",
            Self::Cars => "cars",
            Self::MoviesTv => "movies-tv",
            Self::SpaceSciFi => "space-scifi",
            Self::Gaming => "gaming",
            Self::Abstract => "abstract",
        }
    }

    fn from_slug(slug: &str) -> Self {
        match slug.trim().to_ascii_lowercase().as_str() {
            "nature" => Self::Nature,
            "cars" | "car" => Self::Cars,
            "movies-tv" | "movies & tv" | "movies" | "tv" => Self::MoviesTv,
            "space-scifi" | "space & sci-fi" | "space" | "sci-fi" | "scifi" => Self::SpaceSciFi,
            "gaming" | "games" => Self::Gaming,
            "abstract" => Self::Abstract,
            _ => Self::All,
        }
    }

    pub fn matches_category_label(self, raw_category: &str) -> bool {
        if self == Self::All {
            return true;
        }
        Self::from_slug(raw_category) == self
    }

    pub fn page_url(self, page: u32) -> String {
        self.page_url_with_4k_filter(page, false)
    }

    /// Build the internal curated catalog query URL for a category and optional strict 4K filter.
    pub fn page_url_with_4k_filter(self, _page: u32, only_4k: bool) -> String {
        let f = if only_4k { "1" } else { "0" };
        format!("catalog://category/{}?only_4k={f}", self.slug())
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
            Self::Uhd4k => {
                "Show strictly 4K-capable wallpapers and download 4K (3840×2160) streams"
            }
            Self::Hd1080p => "Show all wallpapers and download 1080p (1920×1080) streams",
        }
    }

    pub fn is_4k(self) -> bool {
        matches!(self, Self::Uhd4k)
    }
}

/// Complete Discover download quality target combining the resolution choice (`4K` | `1080p`)
/// with the independent `Best Quality` bitrate preference (`ON` = highest-bitrate master,
/// `OFF` = lighter / faster variant for the chosen resolution when available).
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
/// - `DiscoverResolution::Uhd4k`: keeps ONLY genuine 4K-capable entries (`item.has_4k`).
/// - `DiscoverResolution::Hd1080p`: keeps all matching entries (every entry offers 1080p).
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

/// Effective file size in MB for `item` under the active `resolution` (`4K` vs `1080p`).
/// Strictly reports the size for the selected tier (`0.0` if unknown) without cross-tier leakage.
pub fn item_size_mb_for_resolution(item: &DiscoverItem, resolution: DiscoverResolution) -> f32 {
    if resolution.is_4k() {
        if item.has_4k && item.size_4k_mb > 0.0 {
            item.size_4k_mb
        } else {
            0.0
        }
    } else if item.size_1080p_mb > 0.0 {
        item.size_1080p_mb
    } else {
        0.0
    }
}

/// Sort order for the `Discover` gallery (`Sort` pill).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum DiscoverSortMode {
    #[default]
    Default,
    SizeDesc,
    SizeAsc,
}

impl DiscoverSortMode {
    pub const ALL: [DiscoverSortMode; 3] = [Self::Default, Self::SizeDesc, Self::SizeAsc];

    pub fn menu_label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::SizeDesc => "Size: Largest → Smallest",
            Self::SizeAsc => "Size: Smallest → Largest",
        }
    }

    pub fn pill_label(self) -> &'static str {
        match self {
            Self::Default => "Sort: Default",
            Self::SizeDesc => "Sort: Largest",
            Self::SizeAsc => "Sort: Smallest",
        }
    }
}

/// Optional custom `Min – Max MB` file-size range filter for `Discover`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DiscoverSizeRange {
    pub min_mb: Option<f32>,
    pub max_mb: Option<f32>,
}

fn fmt_mb_compact(v: f32) -> String {
    let rounded = (v * 10.0).round() / 10.0;
    if (rounded - rounded.round()).abs() < 0.05 {
        format!("{}", rounded.round() as u64)
    } else {
        format!("{rounded:.1}")
    }
}

impl DiscoverSizeRange {
    pub fn parse_mb_input(raw: &str) -> Option<f32> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        trimmed
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.1 && *v <= 100_000.0)
    }

    pub fn from_inputs(min_raw: &str, max_raw: &str) -> Self {
        Self {
            min_mb: Self::parse_mb_input(min_raw),
            max_mb: Self::parse_mb_input(max_raw),
        }
    }

    pub fn normalized(self) -> Self {
        let lo = self.min_mb.filter(|v| v.is_finite() && *v > 0.0);
        let hi = self.max_mb.filter(|v| v.is_finite() && *v > 0.0);
        match (lo, hi) {
            (Some(a), Some(b)) if a > b => Self {
                min_mb: Some(b),
                max_mb: Some(a),
            },
            _ => Self {
                min_mb: lo,
                max_mb: hi,
            },
        }
    }

    pub fn is_active(self) -> bool {
        let n = self.normalized();
        n.min_mb.is_some() || n.max_mb.is_some()
    }

    pub fn matches(self, size_mb: f32) -> bool {
        let n = self.normalized();
        if n.min_mb.is_none() && n.max_mb.is_none() {
            return true;
        }
        if !size_mb.is_finite() || size_mb <= 0.0 {
            // Unknown (0 MB) never falsely blocks a max-only cap, while explicit min bounds require known size.
            return n.min_mb.is_none();
        }
        n.min_mb.is_none_or(|lo| size_mb >= lo - 0.05)
            && n.max_mb.is_none_or(|hi| size_mb <= hi + 0.05)
    }

    pub fn pill_label(self) -> String {
        let n = self.normalized();
        match (n.min_mb, n.max_mb) {
            (None, None) => "Size: Any".to_string(),
            (Some(lo), Some(hi)) => {
                format!("Size: {}–{} MB", fmt_mb_compact(lo), fmt_mb_compact(hi))
            }
            (Some(lo), None) => format!("Size: ≥ {} MB", fmt_mb_compact(lo)),
            (None, Some(hi)) => format!("Size: ≤ {} MB", fmt_mb_compact(hi)),
        }
    }
}

/// Filter Discover items by a custom `Min – Max MB` range under the active `resolution`.
pub fn filter_items_for_size_range(
    items: &[DiscoverItem],
    resolution: DiscoverResolution,
    range: DiscoverSizeRange,
) -> Vec<DiscoverItem> {
    if !range.is_active() {
        return items.to_vec();
    }
    items
        .iter()
        .filter(|it| range.matches(item_size_mb_for_resolution(it, resolution)))
        .cloned()
        .collect()
}

/// Sort Discover items stably by effective file size (`Largest → Smallest` or `Smallest → Largest`),
/// keeping any unknown (`0 MB`) entries cleanly at the end.
pub fn sort_discover_items(
    items: &mut [DiscoverItem],
    resolution: DiscoverResolution,
    sort_mode: DiscoverSortMode,
) {
    match sort_mode {
        DiscoverSortMode::Default => {}
        DiscoverSortMode::SizeDesc => {
            items.sort_by(|a, b| {
                let sa = item_size_mb_for_resolution(a, resolution);
                let sb = item_size_mb_for_resolution(b, resolution);
                let ka = sa > 0.0;
                let kb = sb > 0.0;
                kb.cmp(&ka).then_with(|| sb.total_cmp(&sa))
            });
        }
        DiscoverSortMode::SizeAsc => {
            items.sort_by(|a, b| {
                let sa = item_size_mb_for_resolution(a, resolution);
                let sb = item_size_mb_for_resolution(b, resolution);
                let ka = sa > 0.0;
                let kb = sb > 0.0;
                kb.cmp(&ka).then_with(|| sa.total_cmp(&sb))
            });
        }
    }
}

/// Filter Discover items by `max_download_size_mb` (`None` = Unlimited).
/// Items whose size is unknown (`<= 0.0`) remain visible until probed.
#[cfg_attr(not(test), allow(dead_code))]
pub fn filter_items_for_max_size(
    items: &[DiscoverItem],
    resolution: DiscoverResolution,
    max_download_size_mb: Option<u64>,
) -> Vec<DiscoverItem> {
    filter_items_for_size_range(
        items,
        resolution,
        DiscoverSizeRange {
            min_mb: None,
            max_mb: max_download_size_mb.filter(|&m| m > 0).map(|m| m as f32),
        },
    )
}

pub fn search_url(query: &str) -> String {
    let encoded = url_encode_query(query.trim());
    format!("catalog://search?q={encoded}")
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

fn url_decode_query(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex_s) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    && let Ok(val) = u8::from_str_radix(hex_s, 16)
                {
                    out.push(val);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

#[derive(Debug, Clone, Deserialize)]
struct CatalogDocument {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    wallpapers: Vec<CatalogEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct CatalogEntry {
    id: String,
    title: String,
    category: String,
    thumbnail_url: String,
    #[serde(default)]
    preview_url: Option<String>,
    #[serde(default)]
    video_url_4k: Option<String>,
    video_url_1080p: String,
    #[serde(default)]
    video_url_4k_light: Option<String>,
    #[serde(default)]
    video_url_1080p_light: Option<String>,
    #[serde(default = "default_fps")]
    fps: u32,
    #[serde(default)]
    duration_sec: u32,
    #[serde(default)]
    size_4k_mb: f32,
    #[serde(default)]
    size_1080p_mb: f32,
    #[serde(default)]
    is_4k: bool,
}

fn has_mp4_header(path: &Path) -> bool {
    let mut prefix = [0; 12];
    std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut prefix)).is_ok()
        && &prefix[4..8] == b"ftyp"
}

fn verify_mp4(path: &Path) -> Result<crate::engine::video::VideoSpecs> {
    anyhow::ensure!(has_mp4_header(path), "Invalid MP4 response");
    probe_staged_video(path)
}

fn default_fps() -> u32 {
    30
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiscoverItem {
    pub id: String,
    pub title: String,
    pub category: String,
    /// Honest highest advertised resolution tier (`4K` or `1080p`).
    pub quality_badge: String,
    pub has_4k: bool,
    pub has_2k: bool,
    pub has_1080p: bool,
    pub fps: u32,
    pub duration_sec: u32,
    pub size_4k_mb: f32,
    pub size_1080p_mb: f32,
    pub page_url: String,
    pub thumb_url: String,
    /// Lightweight muted MP4 preview loop URL (~0.3–1.6 MB) for sustained-hover previews.
    pub preview_url: Option<String>,
    pub download_url_4k: Option<String>,
    pub download_url_4k_light: Option<String>,
    pub download_url_hd: String,
    pub download_url_hd_light: Option<String>,
}

impl DiscoverItem {
    /// Filename tag used to match already-installed Discover wallpapers in `My Wallpapers`.
    pub fn file_id_tag(&self) -> String {
        let safe: String = self
            .id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(48)
            .collect();
        let clean = if safe.is_empty() { "item" } else { safe.as_str() };
        format!("[discover_{clean}]")
    }

    fn from_catalog_entry(entry: CatalogEntry) -> Option<Self> {
        let id = entry.id.trim().to_string();
        let title = entry.title.trim().to_string();
        let thumb_url = entry.thumbnail_url.trim().to_string();
        let hd_url = entry.video_url_1080p.trim().to_string();
        let valid = |url: &str| url.starts_with("https://") && crate::engine::egress::valid_link(url);
        if id.is_empty() || id.len() > 128
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || title.is_empty() || !valid(&thumb_url) || !valid(&hd_url)
            || [&entry.preview_url, &entry.video_url_4k, &entry.video_url_4k_light, &entry.video_url_1080p_light]
                .into_iter().flatten().any(|u| !u.trim().is_empty() && !valid(u.trim()))
        {
            return None;
        }
        let dl_4k = entry
            .video_url_4k
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty());
        let has_4k = entry.is_4k && dl_4k.is_some();
        let quality_badge = if has_4k {
            "4K".to_string()
        } else {
            "1080p".to_string()
        };
        Some(Self {
            id,
            title,
            category: entry.category.trim().to_string(),
            quality_badge,
            has_4k,
            has_2k: false,
            has_1080p: true,
            fps: entry.fps.clamp(1, 240),
            duration_sec: entry.duration_sec,
            size_4k_mb: entry.size_4k_mb.max(0.0),
            size_1080p_mb: entry.size_1080p_mb.max(0.0),
            page_url: "https://github.com/itsALONE/OurWallpaper".to_string(),
            thumb_url,
            preview_url: entry
                .preview_url
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty()),
            download_url_4k: dl_4k,
            download_url_4k_light: entry
                .video_url_4k_light
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty()),
            download_url_hd: hd_url,
            download_url_hd_light: entry
                .video_url_1080p_light
                .map(|u| u.trim().to_string())
                .filter(|u| !u.is_empty()),
        })
    }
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

// Never charge in-flight transfers to the completed cache. Windows can
// retain the creation timestamp until the writer closes its handle. Allow
// more than the full 180 s request deadline before cleaning abandoned parts.
fn is_cache_transfer(path: &Path) -> bool {
    if !matches!(path.extension().and_then(|e| e.to_str()), Some("part" | "tmp")) {
        return false;
    }
    if std::fs::symlink_metadata(path).is_ok_and(|m| {
        m.is_file() && m.modified().ok().and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(3600))
    }) {
        let _ = std::fs::remove_file(path);
    }
    true
}

/// Evict oldest cached preview clips whenever the preview cache exceeds file or byte limits.
pub fn evict_preview_cache(dir: &Path, max_files: usize, max_bytes: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total_bytes: u64 = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() || is_cache_transfer(&p) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let len = meta.len();
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(len);
        files.push((p, len, mtime));
    }
    if files.len() <= max_files && total_bytes <= max_bytes {
        return;
    }
    files.sort_by_key(|(_, _, t)| *t);
    let mut remaining_files = files.len();
    for (p, len, _) in files {
        if remaining_files <= max_files && total_bytes <= max_bytes {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            remaining_files = remaining_files.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

/// Stream a lightweight `<= 6 MB` hover preview `.mp4` clip into `%APPDATA%\OurWallpaper\cache\previews`
/// with instant cancellation and automatic 25 MB / 40-file LRU eviction.
pub fn fetch_or_cached_preview_clip(
    id: &str,
    preview_url: &str,
    _page_url: &str,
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

    let seq = CACHE_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let part = cache_dir.join(format!("p_{safe_id}_{}_{seq}.part", std::process::id()));
    let _part_guard = PartFileCleanupGuard(&part);
    let agent = build_http_agent(4);
    let referer = origin_referer_for_url(preview_url)
        .unwrap_or_else(|| "https://motionbgs.com/".to_string());

    let resp = agent
        .get(preview_url)
        .header("User-Agent", USER_AGENT)
        .header("Accept-Language", "en-US,en;q=0.9")
        .header("Referer", &referer)
        .media_call(id, VIDEO_ACCEPT)
        .map_err(|err| anyhow::anyhow!("{}", friendly_network_error(&err)))?;
    let ct = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let ct_looks_video = ct.is_empty() || ct.starts_with("video/") || ct.contains("octet-stream");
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
    let mut header_probe = Vec::with_capacity(64);
    let mut written: u64 = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            bail!("Preview cancelled");
        }
        let n = read_chunk_cancellable(&mut reader, &mut buf, cancel, None, 4)?;
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            bail!("Preview cancelled");
        }
        if n == 0 {
            break;
        }
        if header_probe.len() < 64 {
            let take = (64 - header_probe.len()).min(n);
            header_probe.extend_from_slice(&buf[..take]);
        }
        written = written.saturating_add(n as u64);
        if written > MAX_PREVIEW_CLIP_BYTES {
            drop(file);
            bail!("Preview clip exceeded 6 MB safety ceiling");
        }
        file.write_all(&buf[..n])?;
    }
    file.flush()?;
    drop(file);
    let has_mp4_magic = header_probe.windows(4).any(|w| w == b"ftyp");
    if written < 8192 || !ct_looks_video || !has_mp4_magic {
        bail!("Preview clip was not a valid video");
    }

    if let Err(err) = std::fs::rename(&part, &target) {
        let _ = std::fs::remove_file(&target);
        if std::fs::rename(&part, &target).is_err() {
            return Err(err.into());
        }
    }
    evict_preview_cache(&cache_dir, MAX_PREVIEW_CACHE_FILES, MAX_PREVIEW_CACHE_BYTES);
    Ok(target)
}

fn build_http_agent_with_timeouts(
    connect_secs: u64,
    recv_secs: u64,
    read_timeout_secs: u64,
) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    crate::engine::egress::agent(ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(Duration::from_secs(connect_secs.max(1))))
        .timeout_recv_response(Some(Duration::from_secs(recv_secs.max(1))))
        .timeout_per_read(Some(Duration::from_secs(read_timeout_secs.max(1))))
        .max_redirects(8)
        .proxy(None)
        .timeout_resolve(Some(Duration::from_secs(8)))
        .timeout_global(Some(Duration::from_secs(180)))
        .build(), false)
}

fn build_http_agent(read_timeout_secs: u64) -> ureq::Agent {
    build_http_agent_with_timeouts(12, 18, read_timeout_secs)
}

/// Convert low-level `ureq::Error` into calm, user-friendly messaging (never exposing raw Rust debug dumps)
/// that clearly distinguishes dead source links (`404`/`410`) from host/network blocks (`403`/`429`).
pub fn friendly_network_error(err: &ureq::Error) -> String {
    match err {
        ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => {
            "No internet connection — unable to reach wallpaper server.".to_string()
        }
        ureq::Error::Timeout(_) => {
            "Wallpaper server timed out. Please check your connection and try again.".to_string()
        }
        ureq::Error::StatusCode(403) => {
            "The remote host denied or blocked access to this download (HTTP 403). Wait a moment, try 1080p/another quality, or check if a firewall/VPN is blocking the host.".into()
        }
        ureq::Error::StatusCode(code @ (404 | 410)) => {
            format!("This source link is dead and no longer available on the server (HTTP {code}). Refresh Discover or choose another wallpaper.")
        }
        ureq::Error::StatusCode(429) => {
            "The remote host is temporarily rate-limiting requests (HTTP 429). Wait a moment before retrying.".into()
        }
        ureq::Error::StatusCode(code @ 500..=599) => {
            format!("Wallpaper server error (HTTP {code}). Please retry in a few minutes.")
        }
        ureq::Error::StatusCode(code) => {
            format!("The remote host returned HTTP {code}. Refresh the listing and retry.")
        }
        ureq::Error::Io(io_err) => {
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) || crate::engine::net_accel::per_read_timeout(io_err)
            {
                "Connection timed out while transferring data. Please try again.".to_string()
            } else {
                "Network connection interrupted. Please check your internet and retry.".to_string()
            }
        }
        _ => "Unable to reach wallpaper server. Please check your internet connection and retry."
            .to_string(),
    }
}

/// Returns `true` when a video title clearly belongs to non-wallpaper content such as
/// PC builds, hardware reviews, benchmarks, tutorials, unboxings, podcasts, or commentary
/// (e.g. `"Building a ₹50,000 PC for 4K Editing & Gaming"`).
pub fn is_non_wallpaper_video_title(title: &str) -> bool {
    let lower = title.to_lowercase();
    let trimmed = lower.trim();
    if trimmed.is_empty() {
        return true;
    }

    const REJECT_PHRASES: &[&str] = &[
        "pc build",
        "gaming pc",
        "budget pc",
        "editing pc",
        "custom pc",
        "build a pc",
        "building a ",
        "building my ",
        "for 4k editing",
        "video editing",
        "unboxing",
        "benchmark",
        "fps test",
        "stress test",
        "speed test",
        "camera test",
        "microphone test",
        "mic test",
        "rtx 30",
        "rtx 40",
        "rtx 50",
        "rx 6",
        "rx 7",
        "rx 9",
        "ryzen ",
        "intel core",
        "geforce ",
        "radeon ",
        "motherboard",
        "graphics card",
        "power supply",
        "ssd review",
        "monitor review",
        "laptop review",
        "phone review",
        "honest review",
        "full review",
        "in-depth review",
        "hands-on",
        "hands on",
        "first impressions",
        "buying guide",
        "before you buy",
        "should you buy",
        "is it worth",
        "worth buying",
        "worth it?",
        "tier list",
        "how to ",
        "tutorial",
        "step by step",
        "step-by-step",
        "setup tour",
        "desk tour",
        "room tour",
        "pc tour",
        "vlog",
        "podcast",
        "interview",
        "reacts to",
        "reaction",
        "ending explained",
        "story explained",
        "trailer breakdown",
        "let's play",
        "lets play",
        "walkthrough",
        "playthrough",
        "full gameplay",
        "boss guide",
        "build guide",
        "beginner guide",
        "beginners guide",
        "tips and tricks",
        "patch notes",
        "funny moments",
        "memes",
        "#shorts",
        "top 10 ",
        "top 5 ",
        "best budget",
        "under $",
        "under ₹",
        "under €",
        "under £",
    ];

    if REJECT_PHRASES.iter().any(|p| trimmed.contains(p)) {
        return true;
    }

    // Price-tagged hardware/tech videos (e.g. "$1,500 Gaming Setup", "₹50,000 PC", "500$ Laptop")
    let has_price_tag = trimmed.contains('₹')
        || trimmed.contains('€')
        || trimmed.contains('£')
        || trimmed
            .as_bytes()
            .windows(2)
            .any(|w| (w[0] == b'$' && w[1].is_ascii_digit()) || (w[0].is_ascii_digit() && w[1] == b'$'));
    if has_price_tag {
        const TECH_WORDS: &[&str] = &[
            "pc", "build", "laptop", "gpu", "cpu", "monitor", "editing", "gaming", "setup",
            "budget", "camera", "phone", "iphone", "macbook", "ipad", "tablet", "keyboard",
            "mouse", "headset", "hardware", "upgrade",
        ];
        if TECH_WORDS.iter().any(|w| trimmed.contains(w)) {
            return true;
        }
    }

    false
}

/// Parse a `catalog.json` document into `(schema_version, items)`.
fn parse_catalog_document(json_str: &str) -> Result<(u32, Vec<DiscoverItem>)> {
    let doc: CatalogDocument =
        serde_json::from_str(json_str).context("Invalid catalog.json format")?;
    let items: Vec<DiscoverItem> = doc
        .wallpapers
        .into_iter()
        .filter_map(DiscoverItem::from_catalog_entry)
        .filter(|it| !is_non_wallpaper_video_title(&it.title))
        .collect();
    if items.is_empty() {
        bail!("Catalog JSON contained no valid wallpaper entries");
    }
    Ok((doc.version, items))
}

/// Parse a `catalog.json` document into validated `DiscoverItem` entries.
pub fn parse_catalog_json(json_str: &str) -> Result<Vec<DiscoverItem>> {
    parse_catalog_document(json_str).map(|(_, items)| items)
}

/// Strictly validate a user-supplied community `catalog.json` URL:
/// requires `https://`, <= 2048 chars, and public non-SSRF destination via `egress::valid_link`.
pub fn validate_custom_catalog_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("Catalog URL cannot be empty.");
    }
    if trimmed.len() > 2048 {
        bail!("Catalog URL is too long (max 2048 characters).");
    }
    if !trimmed.starts_with("https://") {
        bail!("Custom catalog URLs must use HTTPS (https://...).");
    }
    if !crate::engine::egress::valid_link(trimmed) {
        bail!("Only public HTTPS web addresses are allowed for custom catalogs.");
    }
    Ok(trimmed.to_string())
}

/// Parse an external community `catalog.json` feed with strict item-count cap (`<= 500`),
/// per-entry HTTPS/SSRF validation, and deterministic ID namespacing so external items
/// never collide with built-in catalog IDs.
pub fn parse_custom_catalog_json(json_str: &str, source_url: &str) -> Result<Vec<DiscoverItem>> {
    let doc: CatalogDocument =
        serde_json::from_str(json_str).context("Invalid community catalog.json format")?;
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in source_url.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let ns = format!("ext_{:08x}_", (hash & 0xffff_ffff) as u32);
    let mut items = Vec::new();
    for entry in doc.wallpapers.into_iter().take(MAX_CUSTOM_CATALOG_ITEMS) {
        if let Some(mut item) = DiscoverItem::from_catalog_entry(entry)
            && !is_non_wallpaper_video_title(&item.title)
        {
            let suffix: String = item.id.chars().take(36).collect();
            item.id = format!("{ns}{suffix}");
            items.push(item);
        }
    }
    if items.is_empty() {
        bail!("Community catalog contained no valid HTTPS wallpaper entries.");
    }
    Ok(items)
}

/// Fetch one validated community `catalog.json` feed over SSRF-protected HTTPS (bounded to 2 MiB)
/// with a 5-minute in-memory cache.
pub fn fetch_custom_catalog_items(url: &str) -> Result<Vec<DiscoverItem>> {
    let clean = validate_custom_catalog_url(url)?;
    let cache = CUSTOM_CATALOG_CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some((fetched_at, items)) = guard.get(&clean)
        && fetched_at.elapsed() < CATALOG_CACHE_TTL
    {
        return Ok(items.clone());
    }
    let agent = build_http_agent_with_timeouts(
        CATALOG_FETCH_TIMEOUT_SECS,
        CATALOG_FETCH_TIMEOUT_SECS,
        CATALOG_FETCH_TIMEOUT_SECS,
    );
    let mut resp = agent
        .get(&clean)
        .header("User-Agent", USER_AGENT)
        .media_call("custom_catalog", "application/json")
        .map_err(|err| anyhow::anyhow!("{}", friendly_network_error(&err)))?;
    let body = resp
        .body_mut()
        .with_config()
        .limit(MAX_CUSTOM_CATALOG_BYTES)
        .read_to_string()
        .context("Community catalog exceeded 2 MiB limit or was unreadable.")?;
    let items = parse_custom_catalog_json(&body, &clean)?;
    if let Ok(mut guard) = cache.lock() {
        guard.insert(clean, (Instant::now(), items.clone()));
    }
    Ok(items)
}

/// Load the built-in curated catalog plus all enabled user-added community `catalog.json` feeds,
/// deduplicating by stream URL while keeping any failing external feed non-fatal.
pub fn load_combined_catalog(custom_sources: &[CustomCatalogSource]) -> Vec<DiscoverItem> {
    let mut combined = load_curated_catalog();
    if custom_sources.is_empty() {
        return combined;
    }
    let mut seen_urls: std::collections::HashSet<String> = combined
        .iter()
        .map(|it| it.download_url_hd.to_ascii_lowercase())
        .collect();
    for src in custom_sources.iter().filter(|s| s.enabled) {
        match fetch_custom_catalog_items(&src.url) {
            Ok(extra) => {
                for item in extra {
                    if seen_urls.insert(item.download_url_hd.to_ascii_lowercase()) {
                        combined.push(item);
                    }
                }
            }
            Err(err) => {
                log::warn!("Custom catalog '{}' failed to load: {err}", src.name);
            }
        }
    }
    combined
}

/// Load the embedded zero-latency offline curated catalog compiled into the binary.
#[cfg(test)]
pub fn embedded_catalog_items() -> Vec<DiscoverItem> {
    parse_catalog_json(EMBEDDED_CATALOG_JSON).unwrap_or_default()
}

fn select_preferred_catalog(
    remote: Option<(u32, Vec<DiscoverItem>)>,
    embedded: (u32, Vec<DiscoverItem>),
) -> (bool, Vec<DiscoverItem>) {
    if let Some((r_ver, r_items)) = remote
        && !r_items.is_empty()
        && r_ver >= embedded.0
    {
        return (true, r_items);
    }
    (false, embedded.1)
}

/// Load the curated catalog from GitHub (`REMOTE_CATALOG_URL`, 6s timeout) with an in-memory
/// 5-minute cache, falling back seamlessly to the embedded `catalog.json` when offline or when
/// a cached remote file has an older catalog schema version than the binary's embedded catalog.
pub fn load_curated_catalog() -> Vec<DiscoverItem> {
    let cache = CATALOG_MEM_CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((fetched_at, ref cached)) = *guard
        && fetched_at.elapsed() < CATALOG_CACHE_TTL
        && !cached.is_empty()
    {
        return cached.clone();
    }

    let embedded = parse_catalog_document(EMBEDDED_CATALOG_JSON).unwrap_or((0, Vec::new()));
    let agent = build_http_agent_with_timeouts(
        CATALOG_FETCH_TIMEOUT_SECS,
        CATALOG_FETCH_TIMEOUT_SECS,
        CATALOG_FETCH_TIMEOUT_SECS,
    );
    let remote = agent
        .get(REMOTE_CATALOG_URL)
        .header("User-Agent", USER_AGENT)
        .media_call("catalog", "application/json")
        .ok()
        .and_then(|mut resp| resp.body_mut().with_config().limit(4 * 1024 * 1024).read_to_string().ok())
        .and_then(|body| parse_catalog_document(&body).ok());

    let (used_remote, items) = select_preferred_catalog(remote, embedded);
    if used_remote {
        log::info!(
            "Loaded live curated Discover catalog ({} wallpapers) from GitHub",
            items.len()
        );
    } else {
        log::info!(
            "Using embedded curated Discover catalog ({} wallpapers)",
            items.len()
        );
    }

    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), items.clone()));
    }
    items
}

/// Filter curated catalog items by query across title, category, and quality badge (Unicode safe).
pub fn filter_catalog_by_query(items: &[DiscoverItem], query: &str) -> Vec<DiscoverItem> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    if terms.is_empty() {
        return items.to_vec();
    }
    items
        .iter()
        .filter(|item| {
            let hay = format!(
                "{} {} {}",
                item.title.to_lowercase(),
                item.category.to_lowercase(),
                item.quality_badge.to_lowercase()
            );
            terms.iter().all(|term| hay.contains(term))
        })
        .cloned()
        .collect()
}

/// Fetch a Discover catalog page:
/// - `catalog://category/<slug>?only_4k=<0|1>` queries the live+embedded curated catalog.
/// - `catalog://search?q=<encoded>` filters the curated catalog by search terms.
/// - Any explicit `http://` / `https://` URL fetches JSON directly (preserving clean offline
///   error reporting for external endpoints and resilience tests).
pub fn fetch_discover_page(url: &str) -> Result<DiscoverPage> {
    fetch_discover_page_with_catalogs(url, &[])
}

pub fn fetch_discover_page_with_catalogs(
    url: &str,
    custom_sources: &[CustomCatalogSource],
) -> Result<DiscoverPage> {
    if let Some(rest) = url.strip_prefix("catalog://category/") {
        let (slug, query_part) = rest.split_once('?').unwrap_or((rest, ""));
        let only_4k = query_part
            .split('&')
            .any(|kv| kv == "only_4k=1" || kv == "only_4k=true");
        let cat = DiscoverCategory::from_slug(slug);
        let all = load_combined_catalog(custom_sources);
        let items: Vec<DiscoverItem> = all
            .into_iter()
            .filter(|it| cat.matches_category_label(&it.category))
            .filter(|it| !only_4k || it.has_4k)
            .collect();
        return Ok(DiscoverPage {
            items,
            next_page_url: None,
        });
    }

    if let Some(rest) = url.strip_prefix("catalog://search") {
        let q_raw = rest
            .split_once("q=")
            .map(|(_, v)| v.split('&').next().unwrap_or(""))
            .unwrap_or("");
        let query = url_decode_query(q_raw);
        let all = load_combined_catalog(custom_sources);
        let items = filter_catalog_by_query(&all, &query);
        return Ok(DiscoverPage {
            items,
            next_page_url: None,
        });
    }

    // Explicit external HTTP/HTTPS JSON endpoint (used by tests & custom catalog URLs)
    let agent = build_http_agent(10);
    let mut resp = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .media_call("catalog", "application/json")
        .map_err(|err| {
            log::warn!("Discover catalog request failed: {}", friendly_network_error(&err));
            anyhow::anyhow!("{}", friendly_network_error(&err))
        })?;
    let body = resp
        .body_mut().with_config().limit(4 * 1024 * 1024)
        .read_to_string()
        .context("Wallpaper catalog response was unreadable. Please retry.")?;
    let items = parse_catalog_json(&body)
        .context("Wallpaper catalog returned an unexpected format. Please retry.")?;
    Ok(DiscoverPage {
        items,
        next_page_url: None,
    })
}

/// Ordered `(tier_label, stream_url)` candidates for a curated `DiscoverItem` honoring the
/// `[ 4K ] [ 1080p ] | [ Best Quality ]` controls.
pub fn order_curated_download_candidates(
    item: &DiscoverItem,
    quality: DiscoverQuality,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut push_unique = |tier: &str, url: &str| {
        let u = url.trim();
        if !u.is_empty() && !out.iter().any(|(_, existing)| existing == u) {
            out.push((tier.to_string(), u.to_string()));
        }
    };

    if quality.resolution.is_4k() {
        if quality.best_quality {
            if let Some(ref u) = item.download_url_4k {
                push_unique("4K", u);
            }
            if let Some(ref u) = item.download_url_4k_light {
                push_unique("4K", u);
            }
        } else {
            if let Some(ref u) = item.download_url_4k_light {
                push_unique("4K", u);
            }
            if let Some(ref u) = item.download_url_4k {
                push_unique("4K", u);
            }
        }
        push_unique("1080p", &item.download_url_hd);
    } else {
        if quality.best_quality {
            push_unique("1080p", &item.download_url_hd);
            if let Some(ref u) = item.download_url_hd_light {
                push_unique("1080p", u);
            }
        } else {
            if let Some(ref u) = item.download_url_hd_light {
                push_unique("1080p", u);
            }
            push_unique("1080p", &item.download_url_hd);
        }
        if let Some(ref u) = item.download_url_4k {
            push_unique("4K", u);
        }
    }

    out
}

/// Remove legacy blurry `240x135` / `v2_` cached thumbnails once per session so every Discover
/// card renders crisp `640x360` Lanczos3 previews cleanly.
fn purge_legacy_discover_thumbs_once(cache_dir: &Path) {
    CACHE_PURGED_ONCE.get_or_init(|| {
        if let Ok(entries) = std::fs::read_dir(cache_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if let Some(name) = p.file_name().and_then(|n| n.to_str())
                    && name.ends_with(".jpg")
                    && !name.starts_with(THUMB_CACHE_PREFIX)
                {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    });
}

/// Evict oldest cached thumbnails when the Discover cache exceeds configured file or byte caps.
fn evict_discover_cache_if_needed(
    cache_dir: &Path,
    max_files: usize,
    target_files: usize,
    max_bytes: u64,
    target_bytes: u64,
) {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, std::time::SystemTime, u64)> = Vec::new();
    let mut total_bytes: u64 = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() || is_cache_transfer(&p) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let len = meta.len();
        let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        total_bytes = total_bytes.saturating_add(len);
        files.push((p, modified, len));
    }
    if files.len() <= max_files && total_bytes <= max_bytes {
        return;
    }
    files.sort_by_key(|(_, m, _)| *m);
    let mut remaining_count = files.len();
    for (p, _, len) in files {
        if remaining_count <= target_files && total_bytes <= target_bytes {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            remaining_count = remaining_count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(len);
        }
    }
}

/// Fetch & cache a crisp `640x360` Lanczos3 thumbnail in `%APPDATA%\OurWallpaper\cache\discover`,
/// returning exact RGBA pixels (`THUMB_WIDTH * THUMB_HEIGHT * 4` bytes).
pub fn load_or_fetch_discover_thumbnail_rgba(id: &str, thumb_url: &str) -> Result<Vec<u8>> {
    let cache_dir = discover_cache_dir();
    let _ = std::fs::create_dir_all(&cache_dir);
    purge_legacy_discover_thumbs_once(&cache_dir);

    let safe_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let cache_file = cache_dir.join(format!("{THUMB_CACHE_PREFIX}{safe_id}.jpg"));

    if let Ok(bytes) = crate::engine::local_files::read_small(&cache_file, 10 * 1024 * 1024)
        && bytes.len() > 256
    {
        if let Ok(img) = crate::engine::thumbnail::decode_limited(&bytes, 16 * 1024 * 1024) {
            let decoded = img.to_rgba8();
            let (w, h) = decoded.dimensions();
            return Ok(resize_rgba_cover(
                decoded.as_raw(),
                w,
                h,
                THUMB_WIDTH,
                THUMB_HEIGHT,
            ));
        }
        // Corrupt cached thumbnail on disk -> evict and re-fetch cleanly.
        let _ = std::fs::remove_file(&cache_file);
    }

    let agent = build_http_agent(12);
    let referer = origin_referer_for_url(thumb_url)
        .unwrap_or_else(|| "https://motionbgs.com/".to_string());
    let mut buf = Vec::new();
    let mut last_fetch_err: Option<anyhow::Error> = None;
    for attempt in 0..2u8 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(250));
        }
        buf.clear();
        let call = agent
            .get(thumb_url)
            .header("User-Agent", USER_AGENT)
            .header("Accept-Language", "en-US,en;q=0.9")
            .header("Referer", &referer)
            .media_call(id, IMAGE_ACCEPT);
        match call {
            Ok(mut resp) => {
                if let Err(err) = resp
                    .body_mut()
                    .as_reader()
                    .take(10 * 1024 * 1024 + 1)
                    .read_to_end(&mut buf)
                {
                    last_fetch_err = Some(err.into());
                    continue;
                }
                last_fetch_err = None;
                break;
            }
            Err(err @ ureq::Error::StatusCode(404 | 410)) => {
                return Err(anyhow::anyhow!("{}", friendly_network_error(&err)));
            }
            Err(err) => {
                last_fetch_err = Some(anyhow::anyhow!("{}", friendly_network_error(&err)));
            }
        }
    }
    if let Some(err) = last_fetch_err {
        return Err(err);
    }
    if buf.len() > 10 * 1024 * 1024 {
        bail!("Thumbnail exceeded 10 MB");
    }
    if buf.len() <= 256 {
        bail!("Empty thumbnail response");
    }

    let decoded = crate::engine::thumbnail::decode_limited(&buf, 16 * 1024 * 1024)
        .context("Failed to decode Discover thumbnail")?
        .to_rgba8();

    let seq = CACHE_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = cache_dir.join(format!(
        "{THUMB_CACHE_PREFIX}{safe_id}.{}.{seq}.tmp",
        std::process::id()
    ));
    if std::fs::write(&tmp, &buf).is_ok() {
        if std::fs::rename(&tmp, &cache_file).is_err() {
            let _ = std::fs::remove_file(&tmp);
        } else if seq.is_multiple_of(32) {
            evict_discover_cache_if_needed(
                &cache_dir,
                MAX_DISCOVER_CACHE_FILES,
                TARGET_DISCOVER_CACHE_FILES,
                MAX_DISCOVER_CACHE_BYTES,
                TARGET_DISCOVER_CACHE_BYTES,
            );
        }
    }

    let (w, h) = decoded.dimensions();
    Ok(resize_rgba_cover(
        decoded.as_raw(),
        w,
        h,
        THUMB_WIDTH,
        THUMB_HEIGHT,
    ))
}

// Some single-track DASH exports (e.g. mbgs_2858) have a full-duration
// edit with a tiny composition offset. MF immediately signals end-of-stream.
// Only consider a single video track, no cuts, no rate change, no audio.
// Return the type field of the edit box, never a byte pattern inside mdat.
fn dash_edit_offset(bytes: &[u8]) -> Option<usize> {
    fn u32_at(b: &[u8], i: usize) -> Option<u32> {
        Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
    }
    fn atom(b: &[u8]) -> Option<&[u8]> {
        b.get(..u32_at(b, 0)? as usize).filter(|a| a.len() >= 8)
    }
    fn child<'a>(parent: &'a [u8], name: &[u8; 4]) -> Option<&'a [u8]> {
        let mut rest = parent.get(8..)?;
        let mut found = None;
        while !rest.is_empty() {
            let entry = atom(rest)?;
            if &entry[4..8] == name && found.replace(entry).is_some() {
                return None;
            }
            rest = &rest[entry.len()..];
        }
        found
    }
    let brand = atom(bytes)?;
    if brand.get(4..12)? != b"ftypdash" {
        return None;
    }
    let movie = atom(&bytes[brand.len()..])?;
    if &movie[4..8] != b"moov" {
        return None;
    }
    child(movie, b"mvex")?;
    let clock = child(movie, b"mvhd")?;
    let track = child(movie, b"trak")?;
    let media = child(track, b"mdia")?;
    let times = child(media, b"mdhd")?;
    let edit = child(track, b"edts")?;
    let list = child(edit, b"elst")?;
    let duration = u32_at(list, 16)?;
    let offset = u32_at(list, 20)?;
    if child(media, b"hdlr")?.get(16..20)? != b"vide"
        || edit.len() != 36 || list.len() != 28
        || u32_at(list, 8)? != 0 || u32_at(list, 12)? != 1
        || u32_at(list, 24)? != 65536 || *times.get(8)? != 0 || *clock.get(8)? != 0
        || u32_at(clock, 20)? != u32_at(times, 20)? || duration != u32_at(clock, 24)?
        || duration == 0 || duration != u32_at(times, 24)?
        || offset == 0 || offset > u32_at(times, 20)? / 15
    {
        return None;
    }
    Some(edit.as_ptr() as usize - bytes.as_ptr() as usize + 4)
}

// Only called for a private, unpublished staging file. Neutralizing the
// optional edit in place keeps every fragment offset and encoded frame intact.
fn probe_staged_video(path: &Path) -> Result<crate::engine::video::VideoSpecs> {
    use std::io::{Seek, SeekFrom};
    let original = probe_video_specs(&path.to_string_lossy());
    if original.is_ok() {
        return original;
    }
    let mut header = Vec::new();
    std::fs::File::open(path)?.take(64 * 1024).read_to_end(&mut header)?;
    let Some(offset) = dash_edit_offset(&header) else { return original };
    let set_type = |kind: &[u8; 4]| -> Result<()> {
        let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
        file.seek(SeekFrom::Start(offset as u64))?;
        file.write_all(kind)?;
        Ok(())
    };
    set_type(b"free")?;
    let result = probe_video_specs(&path.to_string_lossy());
    if result.is_err() {
        set_type(b"edts")?;
    }
    result
}

fn sanitize_filename_stem(raw: &str, fallback: &str) -> String {
    crate::config::sanitize_windows_filename(raw, fallback, 56)
}

/// Check cancellation between bounded reads, including on stalled connections.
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
                ) || crate::engine::net_accel::per_read_timeout(&err) =>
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

/// Download a curated `DiscoverItem` directly into `dest_dir` honoring the `[ 4K ] [ 1080p ] | [ Best Quality ]`
/// controls, 8-connection Range acceleration, optional `speed_limit_kbps` cap, and Media Foundation decode verification.
#[allow(clippy::too_many_arguments)]
pub fn download_discover_wallpaper<F>(
    item: &DiscoverItem,
    dest_dir: &Path,
    quality: DiscoverQuality,
    max_download_size_mb: Option<u64>,
    speed_limit_kbps: u64,
    cancel: Arc<AtomicBool>,
    mut on_update: F,
) -> Result<()>
where
    F: FnMut(DownloadUpdate),
{
    let max_bytes = max_download_size_mb
        .filter(|&mb| mb > 0)
        .map(|mb| mb.saturating_mul(1024 * 1024));
    if let Some(limit_mb) = max_download_size_mb.filter(|&m| m > 0) {
        let est_mb = item_size_mb_for_resolution(item, quality.resolution);
        if est_mb > limit_mb as f32 + 0.05 {
            bail!(
                "'{}' ({est_mb:.1} MB) exceeds your Max Download Size limit ({limit_mb} MB). Increase or remove the limit in Settings.",
                item.title
            );
        }
    }

    crate::config::check_destination_writable_and_space(dest_dir, 32 * 1024 * 1024)?;

    on_update(DownloadUpdate::Status("Preparing download...".to_string()));
    let candidates = order_curated_download_candidates(item, quality);
    if candidates.is_empty() {
        bail!("No downloadable video streams were found for '{}'", item.title);
    }

    let stem = sanitize_filename_stem(&item.title, "Wallpaper");
    let tag = item.file_id_tag();
    let staging = crate::engine::youtube::new_download_folder(dest_dir)?;
    let part_path = staging.0.join("stream.part");
    let media = staging.0.join("stream.mp4");
    let mut selected = None;
    let mut last_err: Option<anyhow::Error> = None;

    for (tier_lbl, dl_url) in &candidates {
        if cancel.load(Ordering::Relaxed) {
            on_update(DownloadUpdate::Cancelled);
            return Ok(());
        }
        on_update(DownloadUpdate::Status(format!(
            "Downloading {tier_lbl}..."
        )));
        let headers = browser_media_headers(dl_url, None);
        let opts = AccelDownloadOptions {
            wallpaper_id: &item.id,
            url: dl_url,
            dest_part: &part_path,
            headers: &headers,
            known_total_bytes: 0,
            max_bytes,
            speed_limit_kbps,
            progress_prefix: Some(tier_lbl.as_str()),
        };
        match download_url_accelerated(&opts, &cancel, &mut on_update) {
            Ok(true) => {
                if cancel.load(Ordering::Relaxed) {
                    on_update(DownloadUpdate::Cancelled);
                    return Ok(());
                }
                // A 200 response can still contain an error page or a codec the
                // portable install cannot decode. Verify before replacing any file.
                std::fs::rename(&part_path, &media)?;
                on_update(DownloadUpdate::Status("Verifying video playback...".into()));
                let mut usable = media.clone();
                let mut checked = verify_mp4(&media);
                if checked.is_err() && has_mp4_header(&media)
                    && !cancel.load(Ordering::Relaxed) && find_ffmpeg_on_path().is_some()
                {
                    on_update(DownloadUpdate::Status("Optimizing video compatibility...".into()));
                    if let Some(fixed) = try_remux_or_transcode_with_ffmpeg(&media, &cancel) {
                        checked = verify_mp4(&fixed);
                        usable = fixed;
                    }
                }
                match checked {
                    Ok(specs) => {
                        selected = Some((usable, specs));
                        break;
                    }
                    Err(_) => {
                        log::warn!("Discover wallpaper={} tier={tier_lbl} failed media validation", item.id);
                        last_err = Some(anyhow::anyhow!("Windows could not play this file. Try another quality or wallpaper."));
                        std::fs::remove_file(&media)?;
                    }
                }
            }
            Ok(false) => {
                on_update(DownloadUpdate::Cancelled);
                return Ok(());
            }
            Err(err) => {
                let msg = err.to_string();
                if msg.contains("Max Download Size limit") {
                    return Err(err);
                }
                log::warn!("Discover wallpaper={} tier={tier_lbl} failed: {err}", item.id);
                last_err = Some(err);
            }
        }
    }

    if cancel.load(Ordering::Relaxed) {
        on_update(DownloadUpdate::Cancelled);
        return Ok(());
    }
    let Some((verified, specs)) = selected else {
        return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("No playable stream available.")));
    };
    let name = format!("{stem} {tag}.mp4");
    let target_path = super::youtube::publish_video_as(&verified, dest_dir, Path::new(&name))?;

    let badge = specs.formatted_badge_with_size();
    log::info!(
        "Downloaded curated Discover wallpaper '{}' ({} | {:.1} Mbps via {}) -> {}",
        item.title,
        badge,
        specs.bitrate_mbps,
        specs.decoder_desc,
        target_path.display()
    );

    on_update(DownloadUpdate::Completed(DownloadedVideo {
        title: item.title.clone(),
        path: target_path,
        kind: CustomWallpaperKind::Video,
        quality_label: badge,
        source_label: "Discover Catalog".to_string(),
    }));
    Ok(())
}

/// Automated CLI verification (`--test-discover`):
/// Verifies all 7 curated categories, strict 4K vs 1080p filtering, empty gibberish search,
/// crisp 640x360 Lanczos3 thumbnail decode, and a real live 4K MP4 download + Media Foundation decode.
pub fn run_discover_live_test() -> Result<()> {
    println!("==========================================================================");
    println!("  OurWallpaper Curated Royalty-Free Discover Catalog & 4K Verification");
    println!("==========================================================================");

    // 1. Check all 7 curated categories
    for (idx, cat) in DiscoverCategory::ALL.iter().enumerate() {
        let t0 = Instant::now();
        let page = fetch_discover_page(&cat.page_url_with_4k_filter(1, false))
            .with_context(|| format!("Category '{}' failed", cat.label()))?;
        let count_4k = filter_items_for_resolution(&page.items, DiscoverResolution::Uhd4k).len();
        let sample = page
            .items
            .first()
            .map(|i| format!("'{}' ({})", i.title, i.quality_badge))
            .unwrap_or_else(|| "<empty>".to_string());
        println!(
            "[{}/{}] {:<14} : {:>2} total ({:>2} 4K) in {:.2}s | sample={}",
            idx + 1,
            DiscoverCategory::ALL.len(),
            cat.label(),
            page.items.len(),
            count_4k,
            t0.elapsed().as_secs_f32(),
            sample
        );
        if page.items.is_empty() {
            bail!("Curated category '{}' returned 0 items!", cat.label());
        }
    }

    // 2. Verify gibberish search cleanly returns 0 items
    let empty_search = fetch_discover_page(&search_url("zxqjklmnop9999"))?;
    if !empty_search.items.is_empty() {
        bail!(
            "Gibberish search unexpectedly returned {} items",
            empty_search.items.len()
        );
    }
    println!("[Search] Gibberish query cleanly returned 0 items");

    // 3. Pick a real 4K curated wallpaper (prefer compact ~21 MB 4K clip for fast live CI test)
    let all_4k = fetch_discover_page(&DiscoverCategory::All.page_url_with_4k_filter(1, true))?;
    let test_item = all_4k
        .items
        .iter()
        .min_by(|a, b| a.size_4k_mb.total_cmp(&b.size_4k_mb))
        .cloned()
        .context("No 4K wallpapers found in curated catalog")?;

    // 4. Decode crisp 640x360 thumbnail
    let t_thumb = Instant::now();
    let rgba = load_or_fetch_discover_thumbnail_rgba(&test_item.id, &test_item.thumb_url)?;
    assert_eq!(rgba.len(), (THUMB_WIDTH * THUMB_HEIGHT * 4) as usize);
    println!(
        "[Thumb] Decoded crisp {}x{} (Lanczos3) preview for '{}' in {:.2}s",
        THUMB_WIDTH,
        THUMB_HEIGHT,
        test_item.title,
        t_thumb.elapsed().as_secs_f32()
    );

    // 5. Live 4K MP4 download + real Media Foundation decode verification (temp cleaned)
    let tmp_dir = std::env::temp_dir().join(format!(
        "ourwallpaper_discover_test_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir)?;

    let t_dl = Instant::now();
    let mut completed: Option<DownloadedVideo> = None;
    let res = download_discover_wallpaper(
        &test_item,
        &tmp_dir,
        DiscoverQuality::BEST_4K,
        None,
        0,
        Arc::new(AtomicBool::new(false)),
        |upd| {
            if let DownloadUpdate::Completed(v) = upd {
                completed = Some(v);
            }
        },
    );
    let elapsed = t_dl.elapsed().as_secs_f64().max(0.05);

    let outcome = (|| -> Result<()> {
        res?;
        let dl = completed.context("4K download did not emit Completed event")?;
        let specs = probe_video_specs(&dl.path.to_string_lossy())?;
        if specs.width < 3840 || specs.height < 2160 {
            bail!(
                "Expected TRUE 4K (3840x2160) from curated catalog, got {}x{}",
                specs.width,
                specs.height
            );
        }
        let mb = specs.file_size_bytes as f64 / (1024.0 * 1024.0);
        println!(
            "[Live 4K MP4] PASS in {:.2}s ({:.1} MB @ {:.1} MB/s) | '{}' | Badge: '{}' | {:.1}s | {:.1} Mbps ({}) [temp cleaned]",
            elapsed,
            mb,
            mb / elapsed,
            dl.title,
            dl.quality_label,
            specs.duration_secs,
            specs.bitrate_mbps,
            specs.decoder_desc
        );
        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&tmp_dir);
    outcome?;

    println!("==========================================================================");
    println!("  DISCOVER LIVE VERIFICATION PASSED (Exit Code 0)");
    println!("==========================================================================");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_catalog_ids_and_non_public_media_endpoints() {
        let doc: serde_json::Value = serde_json::from_str(EMBEDDED_CATALOG_JSON).unwrap();
        let mut entry = doc["wallpapers"][0].clone();
        for field in ["thumbnail_url", "preview_url", "video_url_1080p",
                      "video_url_1080p_light", "video_url_4k", "video_url_4k_light"] {
            for bad in ["http://cdn.example.org/file", "https://127.0.0.1/file",
                        "file:///video.mp4", "https://user@cdn.example.org/file"] {
                let mut row = entry.clone();
                row[field] = bad.into();
                assert!(DiscoverItem::from_catalog_entry(serde_json::from_value(row).unwrap()).is_none());
            }
        }
        entry["id"] = "../outside".into();
        assert!(DiscoverItem::from_catalog_entry(serde_json::from_value(entry).unwrap()).is_none());
    }

    #[test]
    fn success_status_with_error_page_or_truncated_video_is_not_playable() {
        let root = crate::engine::youtube::new_download_folder(&std::env::temp_dir()).unwrap();
        let path = root.0.join("stream.mp4");
        for body in [b"<html>access denied</html>".as_slice(), b"\0\0\0\x18ftypisom"] {
            std::fs::write(&path, body).unwrap();
            assert!(verify_mp4(&path).is_err());
        }
    }

    #[test]
    fn fragmented_video_recovery_preserves_offsets_and_rejects_edits_or_audio() {
        fn atom(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            [((data.len() + 8) as u32).to_be_bytes().as_slice(), kind, data].concat()
        }
        let words = |values: &[u32]| values.iter().flat_map(|v| v.to_be_bytes()).collect::<Vec<_>>();
        let edit = atom(b"edts", &atom(b"elst", &words(&[0, 1, 325120, 512, 65536])));
        let times = atom(b"mdhd", &words(&[0, 0, 0, 15360, 325120]));
        let handler = atom(b"hdlr", b"12345678vide");
        let media = atom(b"mdia", &[times, handler].concat());
        let track = atom(b"trak", &[edit, media].concat());
        let file = |tracks: Vec<u8>| {
            let clock = atom(b"mvhd", &words(&[0, 0, 0, 15360, 325120]));
            let movie = atom(b"moov", &[clock, atom(b"mvex", &[]), tracks].concat());
            [atom(b"ftyp", b"dash"), movie, atom(b"mdat", b"edts")].concat()
        };
        let mut bytes = file(track.clone());
        let pos = dash_edit_offset(&bytes).unwrap();
        assert_eq!(&bytes[pos..pos+4], b"edts");
        assert!(dash_edit_offset(&file(track.repeat(2))).is_none());
        assert!(dash_edit_offset(&bytes[..pos+3]).is_none());
        bytes[pos+19] = 2;
        assert!(dash_edit_offset(&bytes).is_none());
        bytes[pos+19] = 1;
        bytes[pos+23] = 1;
        assert!(dash_edit_offset(&bytes).is_none());
        bytes[pos+23] = 0;
        let h = bytes.windows(4).position(|v| v == b"vide").unwrap();
        bytes[h..h+4].copy_from_slice(b"soun");
        assert!(dash_edit_offset(&bytes).is_none());
    }

    #[test]
    fn simultaneous_discover_publications_preserve_the_existing_wallpaper() {
        let work = super::super::youtube::new_download_folder(&std::env::temp_dir()).unwrap();
        let library = &work.0;
        let name = Path::new("Sky [discover_42].mp4");
        std::fs::write(library.join(name), b"original").unwrap();
        std::thread::scope(|scope| {
            for asset in ["a", "b"] {
                scope.spawn(move || {
                    let staged = library.join(asset);
                    std::fs::write(&staged, asset).unwrap();
                    let path = super::super::youtube::publish_video_as(&staged, library, name).unwrap();
                    assert_eq!(std::fs::read_to_string(path).unwrap(), asset);
                });
            }
        });
        assert_eq!(std::fs::read(library.join(name)).unwrap(), b"original");
        assert_eq!(std::fs::read_dir(library).unwrap().count(), 3);
    }

    #[test]
    fn eviction_cannot_unlink_a_slow_preview_during_its_request_deadline() {
        use std::time::SystemTime;
        let cache = crate::engine::youtube::new_download_folder(&std::env::temp_dir()).unwrap();
        let active = cache.0.join("p_active.part");
        let old = cache.0.join("p_abandoned.part");
        let finished = cache.0.join("finished.mp4");
        let set_age = |path: &Path, age| {
            std::fs::File::create(path).unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(age)).unwrap();
        };
        set_age(&active, 90);
        set_age(&old, 7200);
        set_age(&finished, 5);
        evict_preview_cache(&cache.0, 0, 0);
        assert!(!old.exists() && !finished.exists());
        std::fs::rename(active, finished).expect("in-flight preview must still be publishable");
    }

    #[test]
    fn denied_and_missing_downloads_have_distinct_recovery_advice() {
        for (status, hint) in [(403, "denied"), (404, "no longer"), (503, "retry")] {
            let message = friendly_network_error(&ureq::Error::StatusCode(status));
            assert!(message.contains(&status.to_string()) && message.contains(hint), "{message}");
        }
    }

    #[test]
    #[ignore = "live HTTP Range & header audit across all curated catalog.json entries"]
    fn live_catalog_http_audit() -> Result<()> {
        let items = parse_catalog_json(EMBEDDED_CATALOG_JSON)?;
        let doc: CatalogDocument = serde_json::from_str(EMBEDDED_CATALOG_JSON)?;
        assert_eq!(items.len(), doc.wallpapers.len(), "Catalog entry rejected");

        #[derive(Default, Debug)]
        struct AuditCounts {
            ok_200_206: usize,
            err_403: usize,
            err_404: usize,
            err_429: usize,
            err_other: usize,
        }

        let counts = Mutex::new(AuditCounts::default());
        let failures = Mutex::new(Vec::<String>::new());
        let next = std::sync::atomic::AtomicUsize::new(0);

        let record = |kind: &str, id: &str, url: &str, res: std::result::Result<(u16, bool), ureq::Error>| {
            let mut c = counts.lock().unwrap();
            match res {
                Ok((code @ (200 | 206), true)) => {
                    let _ = code;
                    c.ok_200_206 += 1;
                }
                Ok((code, magic_ok)) => {
                    c.err_other += 1;
                    failures.lock().unwrap().push(format!(
                        "{id} [{kind}] unexpected status={code} magic_ok={magic_ok} url={url}"
                    ));
                }
                Err(ureq::Error::StatusCode(403)) => {
                    c.err_403 += 1;
                    failures.lock().unwrap().push(format!("{id} [{kind}] HTTP 403 url={url}"));
                }
                Err(ureq::Error::StatusCode(404 | 410)) => {
                    c.err_404 += 1;
                    failures.lock().unwrap().push(format!("{id} [{kind}] HTTP 404 url={url}"));
                }
                Err(ureq::Error::StatusCode(429)) => {
                    c.err_429 += 1;
                    failures.lock().unwrap().push(format!("{id} [{kind}] HTTP 429 url={url}"));
                }
                Err(e) => {
                    c.err_other += 1;
                    failures.lock().unwrap().push(format!("{id} [{kind}] ERR {e} url={url}"));
                }
            }
        };

        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    let agent = build_http_agent(12);
                    while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let referer = origin_referer_for_url(&item.download_url_hd)
                            .unwrap_or_else(|| "https://motionbgs.com/".to_string());
                        // 1. Thumbnail GET
                        let thumb_res = (|| -> std::result::Result<(u16, bool), ureq::Error> {
                            let mut r = agent
                                .get(&item.thumb_url)
                                .header("User-Agent", USER_AGENT)
                                .header("Accept-Language", "en-US,en;q=0.9")
                                .header("Referer", &referer)
                                .media_call(&item.id, IMAGE_ACCEPT)?;
                            let code = r.status().as_u16();
                            let mut head = [0u8; 16];
                            let n = r.body_mut().as_reader().read(&mut head).unwrap_or(0);
                            let is_img = n >= 4
                                && (head.starts_with(&[0xFF, 0xD8, 0xFF])
                                    || head.starts_with(b"\x89PNG")
                                    || &head[0..4] == b"RIFF");
                            Ok((code, is_img))
                        })();
                        record("thumb", &item.id, &item.thumb_url, thumb_res);

                        // 2. Preview Range GET
                        if let Some(ref purl) = item.preview_url {
                            let prev_res = (|| -> std::result::Result<(u16, bool), ureq::Error> {
                                let mut r = agent
                                    .get(purl)
                                    .header("User-Agent", USER_AGENT)
                                    .header("Accept-Language", "en-US,en;q=0.9")
                                    .header("Referer", &referer)
                                    .header("Range", "bytes=0-31")
                                    .media_call(&item.id, VIDEO_ACCEPT)?;
                                let code = r.status().as_u16();
                                let mut head = [0u8; 32];
                                let n = r.body_mut().as_reader().read(&mut head).unwrap_or(0);
                                let is_mp4 = n >= 12 && head[..n].windows(4).any(|w| w == b"ftyp");
                                Ok((code, is_mp4))
                            })();
                            record("preview", &item.id, purl, prev_res);
                        }

                        // 3. 1080p stream Range GET
                        let hd_res = (|| -> std::result::Result<(u16, bool), ureq::Error> {
                            let mut r = agent
                                .get(&item.download_url_hd)
                                .header("User-Agent", USER_AGENT)
                                .header("Accept-Language", "en-US,en;q=0.9")
                                .header("Referer", &referer)
                                .header("Range", "bytes=0-31")
                                .media_call(&item.id, VIDEO_ACCEPT)?;
                            let code = r.status().as_u16();
                            let mut head = [0u8; 32];
                            let n = r.body_mut().as_reader().read(&mut head).unwrap_or(0);
                            let is_mp4 = n >= 12 && head[..n].windows(4).any(|w| w == b"ftyp");
                            Ok((code, is_mp4))
                        })();
                        record("1080p", &item.id, &item.download_url_hd, hd_res);

                        // 4. 4K stream Range GET
                        if let Some(ref u4k) = item.download_url_4k {
                            let uhd_res = (|| -> std::result::Result<(u16, bool), ureq::Error> {
                                let mut r = agent
                                    .get(u4k)
                                    .header("User-Agent", USER_AGENT)
                                    .header("Accept-Language", "en-US,en;q=0.9")
                                    .header("Referer", &referer)
                                    .header("Range", "bytes=0-31")
                                    .media_call(&item.id, VIDEO_ACCEPT)?;
                                let code = r.status().as_u16();
                                let mut head = [0u8; 32];
                                let n = r.body_mut().as_reader().read(&mut head).unwrap_or(0);
                                let is_mp4 = n >= 12 && head[..n].windows(4).any(|w| w == b"ftyp");
                                Ok((code, is_mp4))
                            })();
                            record("4K", &item.id, u4k, uhd_res);
                        }
                    }
                });
            }
        });

        let c = counts.into_inner().unwrap();
        let f = failures.into_inner().unwrap();
        println!(
            "CATALOG UREQ HTTP AUDIT: ok_200_206={}, 403={}, 404={}, 429={}, other={}",
            c.ok_200_206, c.err_403, c.err_404, c.err_429, c.err_other
        );
        for line in &f {
            println!("  FAIL: {line}");
        }
        assert!(f.is_empty(), "Catalog HTTP audit had {} failures: {f:?}", f.len());
        Ok(())
    }

    // Use an isolated APPDATA/LOCALAPPDATA and a clean cache. This transfers
    // full videos (several GB). For portable coverage omit FFmpeg from PATH.
    #[test]
    #[ignore = "live CDN and Windows decoder; Personal requires OW_CATALOG pointing to Public catalog.json"]
    fn live_catalog_health() -> Result<()> {
        let items = parse_catalog_json(EMBEDDED_CATALOG_JSON)?;
        let doc: CatalogDocument = serde_json::from_str(EMBEDDED_CATALOG_JSON)?;
        assert_eq!(items.len(), doc.wallpapers.len(), "Catalog entry rejected");
        // Optional comma-separated list for rechecking just failed IDs.
        let items = if let Ok(filter) = std::env::var("OW_LIVE_IDS") {
            let ids: Vec<_> = filter.split(',').collect();
            let subset: Vec<_> = items.into_iter().filter(|it| ids.contains(&it.id.as_str())).collect();
            assert_eq!(subset.len(), ids.len());
            subset
        } else {
            items
        };
        assert!(!items.is_empty());
        let next = std::sync::atomic::AtomicUsize::new(0);
        let failures = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    let mut gpu = crate::engine::renderer::HeadlessVideoUploader::new().unwrap();
                    while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
                        match check_download(item, &mut gpu) {
                            Ok(results) => println!("CHECK {} OK {results:?}", item.id),
                            Err(e) => {
                                println!("CHECK {} FAILED {e:#}", item.id);
                                failures.lock().unwrap().push(item.id.clone());
                            }
                        }
                    }
                });
            }
        });
        let failures = failures.into_inner().unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        Ok(())
    }

    fn check_download(
        item: &DiscoverItem,
        gpu: &mut crate::engine::renderer::HeadlessVideoUploader,
    ) -> Result<Vec<String>> {
        let cancel = Arc::new(AtomicBool::new(false));
        let root = crate::engine::youtube::new_download_folder(&std::env::temp_dir())?;
        let valid = |s: &str| s.starts_with("https://") && crate::engine::egress::valid_link(s);
        assert!(valid(&item.thumb_url) && valid(&item.download_url_hd));
        assert!(item.download_url_4k.as_deref().is_none_or(valid));
        assert!(!load_or_fetch_discover_thumbnail_rgba(&item.id, &item.thumb_url)?.is_empty());
        if let Some(url) = &item.preview_url {
            assert!(valid(url));
            let clip = fetch_or_cached_preview_clip(&item.id, url, &item.page_url, &cancel)?;
            probe_video_specs(&clip.to_string_lossy())?;
        }
        let mut results = Vec::new();
        for quality in [DiscoverQuality::BEST_4K, DiscoverQuality::BEST_1080P] {
            if quality.resolution.is_4k() && !item.has_4k {
                continue;
            }
            let mut completed = None;
            download_discover_wallpaper(item, &root.0, quality, None, 0, cancel.clone(), |event| {
                if let DownloadUpdate::Completed(video) = event {
                    completed = Some(video);
                }
            })?;
            let video = completed.context("No verified file delivered")?;
            let path = video.path;
            crate::daemon::validate_wallpaper_asset(&path, &video.kind)
                .map_err(anyhow::Error::msg)?;
            let mut prefix = [0; 12];
            std::fs::File::open(&path)?.read_exact(&mut prefix)?;
            anyhow::ensure!(&prefix[4..8] == b"ftyp", "Expected ISO media");
            let decoder = crate::engine::video::VideoDecoder::start(path.to_string_lossy().into_owned());
            let mut frame = crate::engine::video::VideoFrameBuffer::default();
            let deadline = Instant::now() + Duration::from_secs(15);
            let mut seq = 0;
            while !decoder.take_if_newer(&mut seq, &mut frame) {
                if let Some(error) = decoder.last_error() { bail!("{error}"); }
                anyhow::ensure!(Instant::now() < deadline, "First frame timed out");
                std::thread::sleep(Duration::from_millis(10));
            }
            gpu.upload(&frame);
            gpu.clear_textures();
            results.push(format!("{}x{}", frame.width, frame.height));
            drop(decoder);
            std::fs::remove_file(path)?;
        }
        Ok(results)
    }


    #[test]
    fn embedded_curated_catalog_covers_all_categories_with_valid_urls_and_strict_4k_filter() {
        let items = embedded_catalog_items();
        assert!(
            (80..=95).contains(&items.len()),
            "Expected 80-95 curated entries, got {}",
            items.len()
        );

        // Strict family-friendly / zero-female-character blocklist must never match any title or category
        let blocked = [
            "girl", "woman", "female", "waifu", "anime", "goddess", "lady", "queen", "princess",
            "bikini", "sexy", "cute", "maid", "witch", "bride", "cosplay", "harley", "catwoman",
            "wonder woman", "black widow", "scarlet", "wednesday", "ellie", "lara", "tifa",
            "ciri", "yennefer", "jinx", "lucy", "marin", "frieren", "nezuko", "makima", "hinata",
        ];

        // Every category (All + 6 thematic categories) must have 15 vetted entries (90 total)
        for cat in DiscoverCategory::ALL {
            let matches: Vec<_> = items
                .iter()
                .filter(|it| cat.matches_category_label(&it.category))
                .collect();
            if cat == DiscoverCategory::All {
                assert_eq!(matches.len(), items.len());
            } else {
                assert_eq!(
                    matches.len(),
                    15,
                    "Curated category '{}' expected 15 items, got {}",
                    cat.label(),
                    matches.len()
                );
            }
        }

        // Every item must have valid HTTPS thumbnail + preview + 1080p stream + 4K stream when is_4k == true
        let mut seen_ids = std::collections::HashSet::new();
        let is_valid_video_endpoint =
            |u: &str| u.starts_with("https://") && (u.ends_with(".mp4") || u.contains("/dl/"));
        for it in &items {
            assert!(seen_ids.insert(it.id.clone()), "Duplicate ID '{}'", it.id);
            let low = format!("{} {}", it.title.to_lowercase(), it.category.to_lowercase());
            for bad in blocked {
                assert!(
                    !low.contains(bad),
                    "Blocked keyword '{bad}' matched curated item '{}'",
                    it.title
                );
            }
            assert!(it.thumb_url.starts_with("https://"));
            let prev = it.preview_url.as_deref().unwrap_or("");
            assert!(
                prev.starts_with("https://") && prev.ends_with(".mp4"),
                "Missing hover preview URL on '{}'",
                it.title
            );
            assert!(
                is_valid_video_endpoint(&it.download_url_hd),
                "Invalid HD stream URL '{}' on '{}'",
                it.download_url_hd,
                it.title
            );
            if it.has_4k {
                let u4k = it.download_url_4k.as_deref().unwrap_or("");
                assert!(
                    is_valid_video_endpoint(u4k),
                    "Invalid 4K stream URL '{u4k}' on '{}'",
                    it.title
                );
                assert!(it.size_4k_mb > 0.0);
            }
            assert!(it.size_1080p_mb > 0.0);
            assert!(it.fps >= 24);
            assert!(it.duration_sec > 0);
        }

        // Strict 4K filter keeps ONLY has_4k items while 1080p mode keeps all items
        let only_4k = filter_items_for_resolution(&items, DiscoverResolution::Uhd4k);
        let all_hd = filter_items_for_resolution(&items, DiscoverResolution::Hd1080p);
        assert_eq!(all_hd.len(), items.len());
        assert!(only_4k.iter().all(|it| it.has_4k));
        assert!(only_4k.len() >= 80);
        assert!(only_4k.len() < all_hd.len());

        // Movies & TV must never contain off-theme nature/travel/architecture filler
        let movies_filler = [
            "desert", "canyon", "cathedral", "fortress", "helicopter", "temple", "citadel",
            "fireplace", "campfire", "volcano",
        ];
        for it in items
            .iter()
            .filter(|i| DiscoverCategory::MoviesTv.matches_category_label(&i.category))
        {
            let tl = it.title.to_lowercase();
            for bad in movies_filler {
                assert!(
                    !tl.contains(bad),
                    "Off-theme filler keyword '{bad}' found in Movies & TV item '{}'",
                    it.title
                );
            }
        }

        // Stale remote catalog (v4) must never downgrade a newer embedded catalog (v5),
        // while remote >= embedded upgrades cleanly.
        let (emb_ver, emb_items) = parse_catalog_document(EMBEDDED_CATALOG_JSON).unwrap();
        assert!(emb_ver >= 5);
        let (used_old, chosen_old) = select_preferred_catalog(
            Some((emb_ver - 1, vec![emb_items[0].clone()])),
            (emb_ver, emb_items.clone()),
        );
        assert!(!used_old);
        assert_eq!(chosen_old.len(), emb_items.len());
        let (used_new, chosen_new) = select_preferred_catalog(
            Some((emb_ver, vec![emb_items[0].clone()])),
            (emb_ver, emb_items),
        );
        assert!(used_new);
        assert_eq!(chosen_new.len(), 1);
    }

    #[test]
    fn curated_search_and_download_quality_ordering_work_accurately() {
        let items = embedded_catalog_items();
        let aurora = filter_catalog_by_query(&items, "aurora");
        assert!(!aurora.is_empty());
        let gibberish = filter_catalog_by_query(&items, "zxqjklmnop9999");
        assert!(gibberish.is_empty());

        // Real-time Max Size filter respects resolution-specific sizes and keeps Unlimited intact
        let unlimited = filter_items_for_max_size(&items, DiscoverResolution::Uhd4k, None);
        assert_eq!(unlimited.len(), items.len());
        let under_50 = filter_items_for_max_size(&items, DiscoverResolution::Uhd4k, Some(50));
        assert!(!under_50.is_empty());
        assert!(under_50.iter().all(|it| {
            let sz = item_size_mb_for_resolution(it, DiscoverResolution::Uhd4k);
            sz <= 0.0 || sz <= 50.05
        }));
        let under_500 = filter_items_for_max_size(&items, DiscoverResolution::Uhd4k, Some(500));
        assert!(under_500.len() >= under_50.len());

        let sample = DiscoverItem {
            id: "test_1".into(),
            title: "Test Scene".into(),
            category: "Space".into(),
            quality_badge: "4K".into(),
            has_4k: true,
            has_2k: false,
            has_1080p: true,
            fps: 30,
            duration_sec: 12,
            size_4k_mb: 50.0,
            size_1080p_mb: 25.0,
            page_url: String::new(),
            thumb_url: "https://example.com/t.jpg".into(),
            preview_url: Some("https://example.com/p.mp4".into()),
            download_url_4k: Some("https://example.com/4k-master.mp4".into()),
            download_url_4k_light: Some("https://example.com/4k-light.mp4".into()),
            download_url_hd: "https://example.com/1080-master.mp4".into(),
            download_url_hd_light: Some("https://example.com/1080-light.mp4".into()),
        };

        let best_4k = order_curated_download_candidates(&sample, DiscoverQuality::BEST_4K);
        assert_eq!(best_4k[0], ("4K".into(), "https://example.com/4k-master.mp4".into()));

        let light_4k = order_curated_download_candidates(&sample, DiscoverQuality::LIGHT_4K);
        assert_eq!(light_4k[0], ("4K".into(), "https://example.com/4k-light.mp4".into()));

        let best_1080 = order_curated_download_candidates(&sample, DiscoverQuality::BEST_1080P);
        assert_eq!(best_1080[0], ("1080p".into(), "https://example.com/1080-master.mp4".into()));

        let light_1080 = order_curated_download_candidates(&sample, DiscoverQuality::LIGHT_1080P);
        assert_eq!(light_1080[0], ("1080p".into(), "https://example.com/1080-light.mp4".into()));
    }

    #[test]
    fn formats_offline_dns_500_and_malformed_json_cleanly() {
        for err in [
            ureq::Error::HostNotFound,
            ureq::Error::ConnectionFailed,
            ureq::Error::StatusCode(500),
            ureq::Error::StatusCode(503),
            ureq::Error::StatusCode(429),
            ureq::Error::StatusCode(404),
        ] {
            let msg = friendly_network_error(&err);
            assert!(!msg.is_empty());
            assert!(!msg.contains("ureq"), "Leaked ureq debug in '{msg}'");
            assert!(!msg.contains("StatusCode("), "Leaked enum debug in '{msg}'");
        }
        assert!(parse_catalog_json("{not valid json").is_err());
        assert!(parse_catalog_json(r#"{"wallpapers":[]}"#).is_err());
    }

    #[test]
    fn evicts_oldest_discover_and_preview_cache_files_safely() {
        let dir = std::env::temp_dir().join(format!(
            "ourwallpaper_discover_evict_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        for i in 0..8u32 {
            let p = dir.join(format!("v3_item_{i}.jpg"));
            std::fs::write(&p, vec![0xABu8; 512]).unwrap();
            std::thread::sleep(Duration::from_millis(12));
        }
        evict_discover_cache_if_needed(&dir, 5, 3, u64::MAX, u64::MAX);
        let remaining: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(remaining.len(), 3);
        assert!(remaining.contains(&"v3_item_7.jpg".to_string()));
        assert!(!remaining.contains(&"v3_item_0.jpg".to_string()));

        let pdir = dir.join("previews");
        std::fs::create_dir_all(&pdir).unwrap();
        for i in 0..5u32 {
            std::fs::write(pdir.join(format!("p_{i}.mp4")), vec![0x55u8; 2048]).unwrap();
            std::thread::sleep(Duration::from_millis(12));
        }
        evict_preview_cache(&pdir, 2, 1024 * 1024);
        let prem: Vec<String> = std::fs::read_dir(&pdir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(prem.len(), 2);
        assert!(prem.contains(&"p_4.mp4".to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_true_4k_2k_and_1080p_ground_truth_badges_honestly() {
        use crate::config::verified_tier_label_from_dims;
        use crate::engine::video::VideoSpecs;
        assert_eq!(verified_tier_label_from_dims(3840, 2160), "TRUE 4K");
        assert_eq!(verified_tier_label_from_dims(2560, 1440), "2K");
        assert_eq!(verified_tier_label_from_dims(1920, 1080), "1080p");

        let s4k = VideoSpecs {
            width: 3840,
            height: 2160,
            fps: 30,
            duration_secs: 7.0,
            file_size_bytes: 34_812_723,
            bitrate_mbps: 39.8,
            decoder_desc: "NV12".into(),
        };
        assert!(s4k.formatted_badge_with_size().starts_with("TRUE 4K · 3840×2160 · 30 FPS"));
        let s1080 = VideoSpecs {
            width: 1920,
            height: 1080,
            fps: 24,
            duration_secs: 15.0,
            file_size_bytes: 22_000_000,
            bitrate_mbps: 11.7,
            decoder_desc: "NV12".into(),
        };
        let b1080 = s1080.formatted_badge_with_size();
        assert!(b1080.starts_with("1080p · 1920×1080 · 24 FPS"));
        assert!(!b1080.contains("4K"));
    }

    #[test]
    fn max_size_filter_allows_unknown_zero_mb_and_enforces_exact_caps() {
        let mk = |id: &str, s4k: f32, shd: f32| DiscoverItem {
            id: id.to_string(),
            title: id.to_string(),
            category: "Nature".to_string(),
            quality_badge: "4K".to_string(),
            has_4k: true,
            has_2k: false,
            has_1080p: true,
            fps: 60,
            duration_sec: 10,
            size_4k_mb: s4k,
            size_1080p_mb: shd,
            page_url: "https://example.com".to_string(),
            thumb_url: "https://example.com/t.jpg".to_string(),
            preview_url: None,
            download_url_4k: Some("https://example.com/4k.mp4".to_string()),
            download_url_4k_light: None,
            download_url_hd: "https://example.com/hd.mp4".to_string(),
            download_url_hd_light: None,
        };
        let items = vec![
            mk("unknown", 0.0, 0.0),
            mk("small", 24.5, 9.2),
            mk("exact50", 50.0, 18.0),
            mk("big72", 72.3, 35.0),
        ];

        // 0 MB unknown metadata must NEVER be falsely blocked under a 50 MB cap.
        let under_50_4k = filter_items_for_max_size(&items, DiscoverResolution::Uhd4k, Some(50));
        let ids_4k: Vec<&str> = under_50_4k.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids_4k, vec!["unknown", "small", "exact50"]);

        // Switching to 1080p includes `big72` because its 1080p stream is 35 MB (<= 50 MB).
        let under_50_hd = filter_items_for_max_size(&items, DiscoverResolution::Hd1080p, Some(50));
        assert_eq!(under_50_hd.len(), 4);

        // `Some(0)` or `None` behaves identically as Unlimited.
        assert_eq!(
            filter_items_for_max_size(&items, DiscoverResolution::Uhd4k, Some(0)).len(),
            4
        );
        assert_eq!(
            filter_items_for_max_size(&items, DiscoverResolution::Uhd4k, None).len(),
            4
        );
    }

    #[test]
    fn custom_min_max_mb_range_and_size_sorting_work_accurately() {
        let mk = |id: &str, s4k: f32, shd: f32| DiscoverItem {
            id: id.to_string(),
            title: id.to_string(),
            category: "Space & Sci-Fi".to_string(),
            quality_badge: "4K".to_string(),
            has_4k: true,
            has_2k: false,
            has_1080p: true,
            fps: 60,
            duration_sec: 10,
            size_4k_mb: s4k,
            size_1080p_mb: shd,
            page_url: "https://example.com".to_string(),
            thumb_url: "https://example.com/t.jpg".to_string(),
            preview_url: None,
            download_url_4k: Some("https://example.com/4k.mp4".to_string()),
            download_url_4k_light: None,
            download_url_hd: "https://example.com/hd.mp4".to_string(),
            download_url_hd_light: None,
        };
        let items = vec![
            mk("tiny_8", 8.0, 4.0),
            mk("mid_15", 15.0, 7.0),
            mk("edge_20", 20.0, 9.0),
            mk("big_140", 140.0, 45.0),
            mk("huge_420", 420.0, 120.0),
            mk("giant_750", 750.0, 220.0),
            mk("unknown_0", 0.0, 0.0),
        ];

        // 1. Custom 10..=20 MB range
        let r_10_20 = DiscoverSizeRange::from_inputs("10", "20");
        assert_eq!(r_10_20.pill_label(), "Size: 10–20 MB");
        let f_10_20 = filter_items_for_size_range(&items, DiscoverResolution::Uhd4k, r_10_20);
        let ids_10_20: Vec<&str> = f_10_20.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids_10_20, vec!["mid_15", "edge_20"]);

        // 2. Custom 300..=600 MB range (even if typed reversed as 600..300)
        let r_300_600 = DiscoverSizeRange::from_inputs("600", "300");
        assert_eq!(r_300_600.pill_label(), "Size: 300–600 MB");
        let f_300_600 = filter_items_for_size_range(&items, DiscoverResolution::Uhd4k, r_300_600);
        let ids_300_600: Vec<&str> = f_300_600.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids_300_600, vec!["huge_420"]);

        // 3. Single-sided open-ended min bound (Min: 100, Max: empty)
        let r_min100 = DiscoverSizeRange::from_inputs("100", "");
        assert_eq!(r_min100.pill_label(), "Size: ≥ 100 MB");
        let f_min100 = filter_items_for_size_range(&items, DiscoverResolution::Uhd4k, r_min100);
        let ids_min100: Vec<&str> = f_min100.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids_min100, vec!["big_140", "huge_420", "giant_750"]);

        // 4. Single-sided open-ended max bound (Min: empty, Max: 25) keeps unknown_0 safely
        let r_max25 = DiscoverSizeRange::from_inputs("", "25");
        assert_eq!(r_max25.pill_label(), "Size: ≤ 25 MB");
        let f_max25 = filter_items_for_size_range(&items, DiscoverResolution::Uhd4k, r_max25);
        let ids_max25: Vec<&str> = f_max25.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids_max25, vec!["tiny_8", "mid_15", "edge_20", "unknown_0"]);

        // 5. Empty range label
        assert_eq!(DiscoverSizeRange::default().pill_label(), "Size: Any");

        // 6. Descending sort (Largest -> Smallest, unknown_0 last)
        let mut desc = items.clone();
        sort_discover_items(&mut desc, DiscoverResolution::Uhd4k, DiscoverSortMode::SizeDesc);
        let desc_ids: Vec<&str> = desc.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            desc_ids,
            vec!["giant_750", "huge_420", "big_140", "edge_20", "mid_15", "tiny_8", "unknown_0"]
        );

        // 7. Ascending sort (Smallest -> Largest, unknown_0 last)
        let mut asc = items.clone();
        sort_discover_items(&mut asc, DiscoverResolution::Uhd4k, DiscoverSortMode::SizeAsc);
        let asc_ids: Vec<&str> = asc.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(
            asc_ids,
            vec!["tiny_8", "mid_15", "edge_20", "big_140", "huge_420", "giant_750", "unknown_0"]
        );

        // 8. Default preserves original order verbatim
        let mut orig = items.clone();
        sort_discover_items(&mut orig, DiscoverResolution::Uhd4k, DiscoverSortMode::Default);
        assert_eq!(
            orig.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
            items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>()
        );

        // 9. Strict per-tier size lookup never leaks 1080p size into 4K tier (or vice versa)
        let hd_only = mk("hd_only", 0.0, 18.5);
        assert_eq!(
            item_size_mb_for_resolution(&hd_only, DiscoverResolution::Uhd4k),
            0.0
        );
        assert_eq!(
            item_size_mb_for_resolution(&hd_only, DiscoverResolution::Hd1080p),
            18.5
        );
        // Sub-0.1 MB inputs do not activate bogus 0-MB ranges
        assert_eq!(DiscoverSizeRange::from_inputs("0", "0.01"), DiscoverSizeRange::default());
    }

    #[test]
    fn non_wallpaper_video_title_filter_blocks_pc_builds_and_keeps_curated_wallpapers() {
        for bad in [
            "Building a ₹50,000 PC for 4K Editing & Gaming",
            "$1,500 Gaming PC Build 2026 - RTX 5070 Benchmark",
            "Top 10 Best Budget Gaming Monitors Under $300",
            "Cyberpunk 2077 Full Gameplay Walkthrough Part 1 (4K 60fps)",
            "How to Make a 4K Live Wallpaper Tutorial",
            "iPhone 17 Pro Max 4K 60fps Camera Test & Honest Review",
            "My Minimalist Desk Tour & Setup Tour 2026",
        ] {
            assert!(
                is_non_wallpaper_video_title(bad),
                "Expected non-wallpaper video to be rejected: {bad}"
            );
        }

        for good in [
            "Alps & Dolomites 4K 60fps Aerial Drone Scenic Loop",
            "Cyberpunk Neon Rainy Street 4K Live Wallpaper",
            "Elden Ring Erdtree Golden Sky 4K Ambient Loop",
            "Porsche 911 GT3 RS Night Rain Drift 4K 60fps",
            "Interstellar Gargantua Black Hole Space 4K",
            "Abstract Liquid Gold Fluid Motion 4K 60fps",
        ] {
            assert!(
                !is_non_wallpaper_video_title(good),
                "Expected genuine wallpaper to be allowed: {good}"
            );
        }

        // Every single curated Public catalog wallpaper must pass with zero false positives.
        let curated = embedded_catalog_items();
        assert_eq!(curated.len(), 90, "No curated catalog item should be falsely filtered out");
    }

    #[test]
    fn custom_catalog_urls_enforce_https_ssrf_and_bounded_parsing() {
        for bad in [
            "",
            "http://example.org/catalog.json",
            "https://127.0.0.1/catalog.json",
            "https://localhost/catalog.json",
            "https://192.168.1.50/catalog.json",
            "https://10.0.0.1/catalog.json",
            "https://user:pass@example.org/catalog.json",
            "file:///C:/catalog.json",
        ] {
            assert!(validate_custom_catalog_url(bad).is_err(), "Should reject {bad}");
        }
        assert_eq!(
            validate_custom_catalog_url("  https://example.org/community/catalog.json  ").unwrap(),
            "https://example.org/community/catalog.json"
        );

        let sample = r#"{
            "version": 1,
            "wallpapers": [
                {
                    "id": "neon_city",
                    "title": "Neon City Rain 4K",
                    "category": "abstract",
                    "thumbnail_url": "https://cdn.example.org/thumb.jpg",
                    "video_url_4k": "https://cdn.example.org/4k.mp4",
                    "video_url_1080p": "https://cdn.example.org/1080p.mp4",
                    "fps": 60,
                    "is_4k": true
                },
                {
                    "id": "ssrf_bad",
                    "title": "Bad Local",
                    "category": "abstract",
                    "thumbnail_url": "http://127.0.0.1/thumb.jpg",
                    "video_url_1080p": "https://cdn.example.org/1080p.mp4"
                }
            ]
        }"#;
        let parsed =
            parse_custom_catalog_json(sample, "https://example.org/community/catalog.json")
                .unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].id.starts_with("ext_"));
        assert_eq!(parsed[0].title, "Neon City Rain 4K");
        assert!(parsed[0].has_4k);
    }
}
