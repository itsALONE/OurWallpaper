use crate::config::{CustomWallpaperKind, app_data_dir};
use crate::engine::thumbnail::{THUMB_HEIGHT, THUMB_WIDTH, resize_rgba_cover};
use crate::engine::video::verify_video_decodes;
use crate::engine::youtube::{
    DownloadUpdate, DownloadedVideo, find_ffmpeg_on_path, try_remux_or_transcode_with_ffmpeg,
};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

const MOTIONBGS_BASE: &str = "https://motionbgs.com";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const PARALLEL_WORKERS: usize = 4;
const MIN_PARALLEL_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiscoverCategory {
    Trending,
    Anime,
    Gaming,
    SciFiCyberpunk,
    Cars,
    Nature,
    Abstract,
}

impl DiscoverCategory {
    pub const ALL: [DiscoverCategory; 7] = [
        Self::Trending,
        Self::Anime,
        Self::Gaming,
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
            Self::SciFiCyberpunk => "Sci-Fi & Cyberpunk",
            Self::Cars => "Cars",
            Self::Nature => "Nature",
            Self::Abstract => "Abstract",
        }
    }

    pub fn page_url(self, page: u32) -> String {
        let p = page.max(1);
        match self {
            Self::Trending => {
                if p == 1 {
                    format!("{MOTIONBGS_BASE}/")
                } else {
                    format!("{MOTIONBGS_BASE}/{p}/")
                }
            }
            Self::Anime => category_tag_url("anime", p),
            Self::Gaming => category_tag_url("games", p),
            Self::SciFiCyberpunk => category_tag_url("sci-fi", p),
            Self::Cars => category_tag_url("car", p),
            Self::Nature => category_tag_url("nature", p),
            Self::Abstract => category_tag_url("abstract", p),
        }
    }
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
    pub quality_badge: String,
    pub page_url: String,
    pub thumb_url: String,
    pub download_url_4k: Option<String>,
    pub download_url_hd: String,
}

impl DiscoverItem {
    /// Filename tag used to match already-installed Discover wallpapers in `My Wallpapers`.
    pub fn file_id_tag(&self) -> String {
        format!("[discover_{}]", self.id)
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
        let ch = input[i..].chars().next().unwrap();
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

/// Parse a `motionbgs.com` listing/category/search HTML page into structured wallpaper items
/// and an optional `next_page_url` for seamless pagination.
pub fn parse_motionbgs_listing_html(html: &str) -> DiscoverPage {
    let mut items = Vec::new();
    let mut seen_ids = HashSet::new();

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

        let raw_frm = extract_inner_span_text(block, "frm").unwrap_or("HD");
        let quality_badge = if raw_frm.eq_ignore_ascii_case("4k") || raw_thumb.contains("3840x2160")
        {
            "4K".to_string()
        } else {
            "HD".to_string()
        };

        let download_url_4k = if quality_badge == "4K" {
            Some(format!("{MOTIONBGS_BASE}/dl/4k/{media_id}/"))
        } else {
            None
        };
        let download_url_hd = format!("{MOTIONBGS_BASE}/dl/hd/{media_id}/");

        items.push(DiscoverItem {
            id: media_id,
            title,
            quality_badge,
            page_url: resolve_motionbgs_url(raw_href),
            thumb_url: resolve_motionbgs_url(raw_thumb),
            download_url_4k,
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

/// Extract direct `/dl/4k/<id>` and `/dl/hd/<id>` download URLs from a `motionbgs.com` detail page
/// (used as a safety fallback if a listing ever omits `/media/<id>/` in its thumbnail).
pub fn extract_detail_download_urls(html: &str) -> (Option<String>, Option<String>) {
    let mut url_4k = None;
    let mut url_hd = None;
    for prefix in ["/dl/4k/", "/dl/hd/"] {
        if let Some(pos) = html.find(prefix) {
            let after = &html[pos + prefix.len()..];
            let id: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !id.is_empty() {
                let full = format!("{MOTIONBGS_BASE}{prefix}{id}/");
                if prefix == "/dl/4k/" {
                    url_4k = Some(full);
                } else {
                    url_hd = Some(full);
                }
            }
        }
    }
    (url_4k, url_hd)
}

/// Fetch a page of live wallpapers from `motionbgs.com` (category, search, or explicit `next_page_url`).
pub fn fetch_discover_page(url: &str) -> Result<DiscoverPage> {
    let agent = build_http_agent(20);
    let mut resp = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "text/html,application/xhtml+xml")
        .call()
        .with_context(|| format!("Unable to reach Discover catalog ({url})"))?;
    let html = resp
        .body_mut()
        .read_to_string()
        .context("Failed to read Discover catalog response")?;
    let page = parse_motionbgs_listing_html(&html);
    Ok(page)
}

/// Load a `240×135` RGBA thumbnail from `%APPDATA%\OurWallpaper\cache\discover` or fetch & cache it.
pub fn load_or_fetch_discover_thumbnail_rgba(id: &str, thumb_url: &str) -> Result<Vec<u8>> {
    let cache_dir = discover_cache_dir();
    let safe_id: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let cache_path = cache_dir.join(format!("{safe_id}.jpg"));

    let raw_bytes = if cache_path.is_file() {
        std::fs::read(&cache_path).ok()
    } else {
        None
    };

    let bytes = match raw_bytes {
        Some(b) if b.len() >= 256 => b,
        _ => {
            let agent = build_http_agent(15);
            let mut resp = agent
                .get(thumb_url)
                .header("User-Agent", USER_AGENT)
                .header("Referer", MOTIONBGS_BASE)
                .call()
                .with_context(|| format!("Failed to fetch preview thumbnail ({thumb_url})"))?;
            let mut buf = Vec::with_capacity(32 * 1024);
            resp.body_mut().as_reader().read_to_end(&mut buf)?;
            if buf.len() >= 256 && std::fs::create_dir_all(&cache_dir).is_ok() {
                let part = cache_dir.join(format!("{safe_id}.part"));
                if std::fs::write(&part, &buf).is_ok() {
                    let _ = std::fs::rename(&part, &cache_path);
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
    let mut out = String::new();
    for ch in raw.trim().chars() {
        let bad = matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || ch.is_control();
        out.push(if bad { ' ' } else { ch });
    }
    let collapsed: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed: String = collapsed
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .chars()
        .take(56)
        .collect();
    let clean = trimmed.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if clean.is_empty() {
        fallback.to_string()
    } else {
        clean.to_string()
    }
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
    let (total_bytes, supports_ranges) = probe_mp4_endpoint(url, referer).unwrap_or((0, false));

    if supports_ranges && total_bytes >= MIN_PARALLEL_BYTES {
        match download_mp4_parallel(url, referer, dest_part, total_bytes, cancel, on_update) {
            Ok(done) => return Ok(done),
            Err(err) => {
                log::warn!("Parallel Range download fallback to single-stream ({err})");
                let _ = std::fs::remove_file(dest_part);
            }
        }
    }

    // Single-stream fallback
    let agent = build_http_agent(60);
    let mut resp = agent
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", referer)
        .call()
        .context("Failed to start wallpaper download")?;

    let stream_total = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(total_bytes);

    let mut reader = resp.body_mut().as_reader();
    let mut file = std::fs::File::create(dest_part)?;
    let mut buf = [0u8; 64 * 1024];
    let mut done = 0u64;
    let started = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(file);
            let _ = std::fs::remove_file(dest_part);
            return Ok(false);
        }
        let n = reader.read(&mut buf)?;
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
    let mut handles = Vec::with_capacity(PARALLEL_WORKERS);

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

        handles.push(std::thread::spawn(move || -> Result<()> {
            let agent = build_http_agent(45);
            let mut resp = agent
                .get(&url_c)
                .header("User-Agent", USER_AGENT)
                .header("Referer", &ref_c)
                .header("Range", &format!("bytes={start}-{end}"))
                .call()?;
            if resp.status().as_u16() != 206 {
                fail_c.store(true, Ordering::SeqCst);
                bail!("Server did not honor byte range request");
            }
            let mut reader = resp.body_mut().as_reader();
            let mut file = std::fs::OpenOptions::new().write(true).open(&path_c)?;
            file.seek(SeekFrom::Start(start))?;
            let mut buf = [0u8; 64 * 1024];
            let mut written = 0u64;
            let expected = end - start + 1;

            while written < expected {
                if cancel_c.load(Ordering::Relaxed) || fail_c.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let to_read = (expected - written).min(buf.len() as u64) as usize;
                let n = reader.read(&mut buf[..to_read])?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n])?;
                written += n as u64;
                dl_c.fetch_add(n as u64, Ordering::Relaxed);
            }
            file.flush()?;
            if written != expected && !cancel_c.load(Ordering::Relaxed) {
                fail_c.store(true, Ordering::SeqCst);
                bail!("Incomplete chunk ({written}/{expected} bytes)");
            }
            Ok(())
        }));
    }

    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            for h in handles {
                let _ = h.join();
            }
            let _ = std::fs::remove_file(dest_part);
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

/// Download a `Discover` live wallpaper directly into `out_dir`, verify Windows Media Foundation
/// playback on frame 0, and emit `DownloadUpdate::Completed`.
pub fn download_discover_wallpaper<F>(
    item: &DiscoverItem,
    out_dir: &Path,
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

    let stem = sanitize_filename_stem(&item.title, "Live_Wallpaper");
    let dest_path = out_dir.join(format!("{stem} [discover_{}].mp4", item.id));
    let part_path = out_dir.join(format!(".{stem}_discover_{}.part", item.id));
    let _ = std::fs::remove_file(&part_path);

    // Try 4K first when available, automatically falling back to HD if needed.
    let mut urls: Vec<(&str, String)> = Vec::new();
    if let Some(ref u4k) = item.download_url_4k
        && !u4k.is_empty()
    {
        urls.push(("4K", u4k.clone()));
    }
    if !item.download_url_hd.is_empty() {
        urls.push(("HD", item.download_url_hd.clone()));
    }
    if urls.is_empty()
        && let Ok(mut resp) = build_http_agent(15)
            .get(&item.page_url)
            .header("User-Agent", USER_AGENT)
            .call()
        && let Ok(html) = resp.body_mut().read_to_string()
    {
        let (u4k, uhd) = extract_detail_download_urls(&html);
        if let Some(u) = u4k {
            urls.push(("4K", u));
        }
        if let Some(u) = uhd {
            urls.push(("HD", u));
        }
    }

    let mut last_err = String::new();
    for (tier_label, dl_url) in urls {
        on_update(DownloadUpdate::Progress {
            fraction: 0.0,
            message: format!("Connecting ({tier_label})..."),
        });

        match download_mp4_fast(&dl_url, &item.page_url, &part_path, &cancel, &mut on_update) {
            Ok(false) => {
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

        // Rename temporarily to `.mp4` so Media Foundation inspects container cleanly
        if dest_path.exists() {
            let _ = std::fs::remove_file(&dest_path);
        }
        std::fs::rename(&part_path, &dest_path)
            .with_context(|| format!("Failed to save {}", dest_path.display()))?;

        on_update(DownloadUpdate::Status("Verifying playback...".to_string()));
        let mut decode_res = verify_video_decodes(&dest_path.to_string_lossy());
        if decode_res.is_err()
            && find_ffmpeg_on_path().is_some()
            && let Some(fixed) = try_remux_or_transcode_with_ffmpeg(&dest_path, &cancel)
        {
            let check = verify_video_decodes(&fixed.to_string_lossy());
            if check.is_ok() {
                let _ = std::fs::remove_file(&dest_path);
                let _ = std::fs::rename(&fixed, &dest_path);
                decode_res = check;
            } else {
                let _ = std::fs::remove_file(&fixed);
            }
        }

        match decode_res {
            Ok((w, h, desc)) => {
                log::info!(
                    "Downloaded Discover wallpaper '{}' ({}x{} via {}) -> {}",
                    item.title,
                    w,
                    h,
                    desc,
                    dest_path.display()
                );
                on_update(DownloadUpdate::Status("Applying wallpaper...".to_string()));
                on_update(DownloadUpdate::Completed(DownloadedVideo {
                    title: item.title.clone(),
                    path: dest_path,
                    quality_label: format!("{w}×{h}"),
                    source_label: format!("{tier_label} Live · Discover"),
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
/// 1. Fetches real listings across multiple Discover categories (`Trending`, `Anime`, `Sci-Fi & Cyberpunk`, `Nature`),
///    confirming >= 10 wallpapers per category and pagination URLs.
/// 2. Verifies real thumbnail download & RGBA decode.
/// 3. Downloads 1 live `.mp4` wallpaper into a temp dir, verifies Media Foundation frame-0 decode,
///    and cleans up all temporary files.
pub fn run_discover_live_test() -> Result<()> {
    println!("==========================================================================");
    println!("  OurWallpaper Live Discover Catalog & 4K Download Verification");
    println!("==========================================================================");

    let test_cats = [
        DiscoverCategory::Trending,
        DiscoverCategory::Anime,
        DiscoverCategory::SciFiCyberpunk,
        DiscoverCategory::Nature,
    ];

    let mut first_item: Option<DiscoverItem> = None;
    for (idx, cat) in test_cats.iter().enumerate() {
        let t0 = Instant::now();
        let url = cat.page_url(1);
        let page = fetch_discover_page(&url)?;
        if page.items.len() < 10 {
            bail!(
                "Discover category '{}' returned only {} items (expected >= 10)",
                cat.label(),
                page.items.len()
            );
        }
        println!(
            "[{}/4] {:<20} : {} items in {:.2}s | sample='{}' ({}) | next_page={}",
            idx + 1,
            cat.label(),
            page.items.len(),
            t0.elapsed().as_secs_f64(),
            page.items[0].title,
            page.items[0].quality_badge,
            page.next_page_url.is_some()
        );
        if first_item.is_none() {
            // Prefer an HD or 4K item for quick live download verification
            first_item = page
                .items
                .iter()
                .find(|i| i.quality_badge == "4K")
                .or_else(|| page.items.first())
                .cloned();
        }
    }

    let sample = first_item.context("No Discover item available to test")?;

    // Verify thumbnail fetch + decode
    let t_thumb = Instant::now();
    let thumb_rgba = load_or_fetch_discover_thumbnail_rgba(&sample.id, &sample.thumb_url)?;
    if thumb_rgba.len() != (THUMB_WIDTH * THUMB_HEIGHT * 4) as usize {
        bail!("Unexpected Discover thumbnail byte length: {}", thumb_rgba.len());
    }
    println!(
        "[Thumb] Decoded {}x{} preview for '{}' in {:.2}s",
        THUMB_WIDTH,
        THUMB_HEIGHT,
        sample.title,
        t_thumb.elapsed().as_secs_f64()
    );

    // Live download + Media Foundation decode into temp dir (auto-cleaned)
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
    download_discover_wallpaper(&sample, &temp_dir, cancel, |upd| match upd {
        DownloadUpdate::Progress { message, .. } => last_msg = message,
        DownloadUpdate::Status(s) => last_msg = s,
        DownloadUpdate::Completed(v) => completed = Some(v),
        _ => {}
    })?;

    let vid = completed.with_context(|| format!("Download finished without video ({last_msg})"))?;
    let size_mb = std::fs::metadata(&vid.path)
        .map(|m| m.len() as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);
    let secs = t_dl.elapsed().as_secs_f64().max(0.05);
    println!(
        "[Live MP4] PASS in {:.2}s ({:.1} MB @ {:.1} MB/s) | '{}' ({}) [temp cleaned]",
        secs,
        size_mb,
        size_mb / secs,
        vid.title,
        vid.quality_label
    );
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
        <section class=pag><a href=/tag:anime/2/> Next </a></section>
        </section></main>
        "#;

        let page = parse_motionbgs_listing_html(sample_html);
        assert_eq!(page.items.len(), 2);

        assert_eq!(page.items[0].id, "10478");
        assert_eq!(page.items[0].title, "Columbina & Moon");
        assert_eq!(page.items[0].quality_badge, "4K");
        assert_eq!(
            page.items[0].download_url_4k.as_deref(),
            Some("https://motionbgs.com/dl/4k/10478/")
        );
        assert_eq!(
            page.items[0].download_url_hd,
            "https://motionbgs.com/dl/hd/10478/"
        );
        assert_eq!(
            page.items[0].thumb_url,
            "https://motionbgs.com/i/c/364x205/media/10478/columbina-moongoddess.3840x2160.jpg"
        );

        assert_eq!(page.items[1].id, "9021");
        assert_eq!(page.items[1].title, "Neon's Drift");
        assert_eq!(page.items[1].quality_badge, "HD");
        assert_eq!(page.items[1].download_url_4k, None);

        assert_eq!(
            page.next_page_url.as_deref(),
            Some("https://motionbgs.com/tag:anime/2/")
        );
    }

    #[test]
    fn extracts_detail_page_mp4_download_urls() {
        let html = r#"<a href=/dl/4k/10478>4K</a> <a href="/dl/hd/10478">HD</a>"#;
        let (u4k, uhd) = extract_detail_download_urls(html);
        assert_eq!(u4k.as_deref(), Some("https://motionbgs.com/dl/4k/10478/"));
        assert_eq!(uhd.as_deref(), Some("https://motionbgs.com/dl/hd/10478/"));
    }

    #[test]
    fn builds_category_and_search_urls_cleanly() {
        assert_eq!(DiscoverCategory::Trending.page_url(1), "https://motionbgs.com/");
        assert_eq!(DiscoverCategory::Trending.page_url(2), "https://motionbgs.com/2/");
        assert_eq!(DiscoverCategory::Anime.page_url(1), "https://motionbgs.com/tag:anime/");
        assert_eq!(DiscoverCategory::Anime.page_url(3), "https://motionbgs.com/tag:anime/3/");
        assert_eq!(search_url("cyberpunk city"), "https://motionbgs.com/search?q=cyberpunk+city");
    }
}
