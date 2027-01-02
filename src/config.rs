use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

pub const DEFAULT_WALLPAPER_ID: &str = "starfield_nebula";
pub const CURRENT_CONFIG_VERSION: u32 = 2;

const RETIRED_BUILTIN_IDS: &[&str] = &[
    "aurora_veil",
    "neon_plasma",
    "cyber_horizon",
    "reactive_ripples",
    "obsidian_crystal_3d",
];

/// Honest ground-truth resolution tier derived strictly from decoded physical pixel dimensions:
/// - `width >= 3840 || height >= 2160` -> `"TRUE 4K"`
/// - `width >= 2560 || height >= 1440` -> `"2K"`
/// - otherwise -> `"{height}p"` (e.g. `"1080p"`, `"720p"`, `"540p"`)
pub fn verified_tier_label_from_dims(width: u32, height: u32) -> String {
    if width >= 3840 || height >= 2160 {
        "TRUE 4K".to_string()
    } else if width >= 2560 || height >= 1440 {
        "2K".to_string()
    } else {
        format!("{}p", height.max(1))
    }
}

pub const MIN_BRIGHTNESS: f32 = 0.30;
pub const MAX_BRIGHTNESS: f32 = 1.00;
pub const MIN_CONTRAST: f32 = 0.50;
pub const MAX_CONTRAST: f32 = 1.50;
pub const MIN_SATURATION: f32 = 0.00;
pub const MAX_SATURATION: f32 = 2.00;
pub const MIN_BLUR: f32 = 0.0;
pub const MAX_BLUR: f32 = 10.0;
pub const MIN_SHARPENING: f32 = 0.0;
pub const MAX_SHARPENING: f32 = 1.0;
pub const MIN_PLAYBACK_SPEED: f32 = 0.25;
pub const MAX_PLAYBACK_SPEED: f32 = 2.00;
pub const MIN_TRIM_START: f32 = 0.0;
pub const MAX_TRIM_START: f32 = 0.90;
pub const MIN_TRIM_END: f32 = 0.10;
pub const MAX_TRIM_END: f32 = 1.00;
pub const MIN_TRIM_GAP: f32 = 0.05;
pub const MIN_FPS_CAP: u32 = 15;
pub const MAX_FPS_CAP: u32 = 240;
pub const MAX_PLAYLISTS: usize = 32;
pub const MAX_PLAYLIST_ITEMS: usize = 500;
pub const MAX_CUSTOM_CATALOGS: usize = 16;

/// Enforce safe normalized trim bounds: `start` in `0.0..=0.90`, `end` in `0.10..=1.0`,
/// and `end - start >= 0.05`.
pub fn sanitize_trim_bounds(start_pct: f32, end_pct: f32) -> (f32, f32) {
    let mut s = if start_pct.is_finite() {
        start_pct.clamp(MIN_TRIM_START, MAX_TRIM_START)
    } else {
        0.0
    };
    let mut e = if end_pct.is_finite() {
        end_pct.clamp(MIN_TRIM_END, MAX_TRIM_END)
    } else {
        1.0
    };
    if e - s < MIN_TRIM_GAP {
        if s + MIN_TRIM_GAP <= MAX_TRIM_END {
            e = (s + MIN_TRIM_GAP).clamp(MIN_TRIM_END, MAX_TRIM_END);
        } else {
            e = MAX_TRIM_END;
            s = (e - MIN_TRIM_GAP).clamp(MIN_TRIM_START, MAX_TRIM_START);
        }
        if e - s < MIN_TRIM_GAP {
            s = (e - MIN_TRIM_GAP).clamp(MIN_TRIM_START, MAX_TRIM_START);
        }
    }
    (s, e)
}

pub const MAX_APP_RULES: usize = 64;

/// Normalize a user-supplied executable rule entry (e.g. `"C:\\Program Files\\Blender\\blender.exe"`,
/// `"obs64"`, or `"Adobe Premiere Pro.exe"`) into a clean lowercase `.exe` filename.
pub fn normalize_app_rule_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    if trimmed.is_empty() {
        return None;
    }
    // A title may contain punctuation or path separators. Never treat it as a path.
    if let Some(title) = raw.trim().strip_prefix("title:") {
        let title = title.trim().to_lowercase();
        return ((3..=120).contains(&title.chars().count())
            && !title.chars().any(char::is_control))
        .then(|| format!("title:{title}"));
    }
    let file_part = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    if file_part.is_empty() || file_part.len() > 120 {
        return None;
    }
    if file_part
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return None;
    }
    let lower = file_part.to_ascii_lowercase();
    if lower == ".exe" || lower.trim_matches('.').is_empty() {
        return None;
    }
    if !lower.ends_with(".exe") && lower.len() + 4 > 120 {
        return None;
    }
    if lower.ends_with(".exe") {
        Some(lower)
    } else {
        Some(format!("{lower}.exe"))
    }
}

/// Normalize and deduplicate a list of executable names case-insensitively (capped at 64 entries).
pub fn sanitize_app_rule_list(items: &mut Vec<String>) -> bool {
    let mut seen = HashSet::new();
    let mut cleaned = Vec::with_capacity(items.len().min(MAX_APP_RULES));
    for raw in items.iter() {
        if let Some(norm) = normalize_app_rule_name(raw)
            && seen.insert(norm.clone())
        {
            cleaned.push(norm);
            if cleaned.len() >= MAX_APP_RULES {
                break;
            }
        }
    }
    if cleaned != *items {
        *items = cleaned;
        true
    } else {
        false
    }
}

/// Validate that a candidate static desktop wallpaper sync path is a safe, existing PNG file
/// with no traversal components and valid 8-byte PNG signature.
pub fn validate_static_frame_path(path: &Path) -> Result<()> {
    use std::path::Component;
    if path.as_os_str().is_empty() {
        anyhow::bail!("Static frame path cannot be empty");
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        anyhow::bail!("Static frame path must not contain parent-directory traversal");
    }
    let is_png = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if !is_png {
        anyhow::bail!("Static frame path must end with .png");
    }
    let mut f = std::fs::File::open(path)
        .with_context(|| format!("Opening static frame '{}'", path.display()))?;
    let mut sig = [0u8; 8];
    use std::io::Read;
    f.read_exact(&mut sig)
        .with_context(|| format!("Reading PNG header of '{}'", path.display()))?;
    if &sig != b"\x89PNG\r\n\x1a\n" {
        anyhow::bail!("Static frame '{}' is not a valid PNG image", path.display());
    }
    Ok(())
}

/// `0` stays Unlimited; any other value is clamped into `MIN_FPS_CAP..=MAX_FPS_CAP`.
pub fn sanitize_fps_cap(fps: u32) -> u32 {
    if fps == 0 {
        0
    } else {
        fps.clamp(MIN_FPS_CAP, MAX_FPS_CAP)
    }
}

/// Whitelist optional `--cookies-from-browser` profiles so untrusted `config.toml` values
/// can never inject arbitrary CLI flags into `yt-dlp`.
pub fn sanitize_cookies_browser(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "edge" => "edge".to_string(),
        "chrome" => "chrome".to_string(),
        "brave" => "brave".to_string(),
        "firefox" => "firefox".to_string(),
        "opera" => "opera".to_string(),
        _ => String::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorLayout {
    /// One spanning canvas across the entire virtual desktop.
    SpanAll,
    /// Independent wallpaper surface per monitor.
    #[default]
    PerMonitor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseMode {
    #[default]
    Fullscreen,
    Maximized,
    AlwaysRun,
}

impl PauseMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Fullscreen => "Pause on Fullscreen",
            Self::Maximized => "Pause on Maximized",
            Self::AlwaysRun => "Always Run",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoScaling {
    #[default]
    Fill,
    Fit,
    Stretch,
}

impl VideoScaling {
    pub fn as_u32(self) -> u32 {
        match self {
            Self::Fill => 0,
            Self::Fit => 1,
            Self::Stretch => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Fill => "Fill / Crop",
            Self::Fit => "Fit (Letterbox)",
            Self::Stretch => "Stretch",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Fill => "Fill",
            Self::Fit => "Fit",
            Self::Stretch => "Stretch",
        }
    }
}

/// Source-space fractions with the origin at the top left. The same point
/// remains selected when a different monitor changes the visible crop.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Framing {
    pub x: f32,
    pub y: f32,
    pub zoom: f32,
}

impl Default for Framing {
    fn default() -> Self {
        Self { x: 0.5, y: 0.5, zoom: 1.0 }
    }
}

impl Framing {
    pub fn sanitized(self) -> Self {
        let bounded = |v: f32, min, max, fallback| {
            if v.is_finite() { v.clamp(min, max) } else { fallback }
        };
        Self {
            x: bounded(self.x, 0.0, 1.0, 0.5),
            y: bounded(self.y, 0.0, 1.0, 0.5),
            zoom: bounded(self.zoom, 1.0, 2.5, 1.0),
        }
    }

    pub fn uniform(self) -> [f32; 4] {
        [self.x, self.y, self.zoom, 0.0]
    }
}

/// Lightweight GPU live motion overlays rendered directly inside `shaders/video_blit.wgsl`
/// for static 4K/8K image wallpapers (`0% GPU` when paused/covered).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StillMotionFx {
    #[default]
    Off,
    SubtleParallax,
    EmbersParallax,
    RainParallax,
    CinematicGlow,
}

impl StillMotionFx {
    pub const ALL: [StillMotionFx; 5] = [
        Self::Off,
        Self::SubtleParallax,
        Self::EmbersParallax,
        Self::RainParallax,
        Self::CinematicGlow,
    ];

    pub fn shader_code(self) -> f32 {
        match self {
            Self::Off => 0.0,
            Self::SubtleParallax => 1.0,
            Self::EmbersParallax => 2.0,
            Self::RainParallax => 3.0,
            Self::CinematicGlow => 4.0,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::SubtleParallax => "Subtle Parallax",
            Self::EmbersParallax => "Embers + Parallax",
            Self::RainParallax => "Rain + Parallax",
            Self::CinematicGlow => "Cinematic Glow",
        }
    }
}

/// Real GPU tail-to-start loop crossfade duration for video wallpapers (zero re-encoding).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopCrossfade {
    #[default]
    Off,
    HalfSec,
    OneSec,
    TwoSec,
}

impl LoopCrossfade {
    pub const ALL: [LoopCrossfade; 4] = [
        Self::Off,
        Self::HalfSec,
        Self::OneSec,
        Self::TwoSec,
    ];

    pub fn millis(self) -> u64 {
        match self {
            Self::Off => 0,
            Self::HalfSec => 500,
            Self::OneSec => 1000,
            Self::TwoSec => 2000,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::HalfSec => "0.5s",
            Self::OneSec => "1.0s",
            Self::TwoSec => "2.0s",
        }
    }
}

/// Smart Focus Blur / Dim configuration: softly blurs and/or dims the wallpaper on displays
/// that have visible non-desktop application windows open, restoring full clarity when desktop is clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FocusBlurConfig {
    pub enabled: bool,
    /// Additional GPU blur radius (0..=10 px, default 4).
    pub blur_strength: u8,
    /// Additional dimming percentage (0..=60 %, default 20).
    pub dim_percent: u8,
}

impl Default for FocusBlurConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            blur_strength: 4,
            dim_percent: 20,
        }
    }
}

impl FocusBlurConfig {
    pub fn sanitized(mut self) -> Self {
        self.blur_strength = self.blur_strength.min(10);
        self.dim_percent = self.dim_percent.min(60);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OledIdleAction {
    /// Smoothly dim displays down to 15% luminance while idle.
    Dim,
    /// Smoothly fade all the way to pure OLED `#000000` black while idle.
    #[default]
    PureBlack,
}

impl OledIdleAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dim => "Soft Dim (15%)",
            Self::PureBlack => "Pure Black (#000000)",
        }
    }
}

/// OLED Idle Auto-Dim / Pure Black shield complementing `oled_pixel_shift`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OledIdleConfig {
    pub enabled: bool,
    /// Minutes of keyboard/mouse inactivity before fading (5..=30, default 10).
    pub timeout_mins: u16,
    pub action: OledIdleAction,
}

impl Default for OledIdleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            timeout_mins: 10,
            action: OledIdleAction::PureBlack,
        }
    }
}

impl OledIdleConfig {
    pub fn sanitized(mut self) -> Self {
        self.timeout_mins = self.timeout_mins.clamp(5, 30);
        self
    }
}

/// User-defined named Smart Playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedPlaylist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub wallpaper_ids: Vec<String>,
}

fn default_true() -> bool {
    true
}

/// User-added external community `catalog.json` feed (strictly HTTPS + SSRF-protected via `egress.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomCatalogSource {
    pub name: String,
    pub url: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// Per-wallpaper saved rendering properties (`Brightness`, `Contrast`, `Saturation`, `Blur`,
/// GPU Mastering (`Debanding`, `CAS Sharpening`, `Anime Clean-Sharp`), static `Live Motion FX`,
/// `Playback Speed`, `Fit Mode`, and video `Trim Start/End` + `Loop Crossfade`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WallpaperTuning {
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub blur: f32,
    #[serde(default)]
    pub debanding: bool,
    #[serde(default)]
    pub sharpening: f32,
    #[serde(default)]
    pub anime_clean_sharp: bool,
    #[serde(default)]
    pub still_motion_fx: StillMotionFx,
    pub playback_speed: f32,
    pub fit_mode: VideoScaling,
    #[serde(default)]
    pub framing: Framing,
    pub trim_start_pct: f32,
    pub trim_end_pct: f32,
    pub smooth_loop: bool,
    #[serde(default)]
    pub loop_crossfade: LoopCrossfade,
}

impl Default for WallpaperTuning {
    fn default() -> Self {
        Self {
            brightness: 1.0,
            contrast: 1.0,
            saturation: 1.0,
            blur: 0.0,
            debanding: false,
            sharpening: 0.0,
            anime_clean_sharp: false,
            still_motion_fx: StillMotionFx::Off,
            playback_speed: 1.0,
            fit_mode: VideoScaling::Fill,
            framing: Framing::default(),
            trim_start_pct: 0.0,
            trim_end_pct: 1.0,
            smooth_loop: false,
            loop_crossfade: LoopCrossfade::Off,
        }
    }
}

impl WallpaperTuning {
    pub fn sanitized(mut self) -> Self {
        self.brightness = if self.brightness.is_finite() {
            self.brightness.clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS)
        } else {
            1.0
        };
        self.contrast = if self.contrast.is_finite() {
            self.contrast.clamp(MIN_CONTRAST, MAX_CONTRAST)
        } else {
            1.0
        };
        self.saturation = if self.saturation.is_finite() {
            self.saturation.clamp(MIN_SATURATION, MAX_SATURATION)
        } else {
            1.0
        };
        self.blur = if self.blur.is_finite() {
            self.blur.clamp(MIN_BLUR, MAX_BLUR)
        } else {
            0.0
        };
        self.sharpening = if self.sharpening.is_finite() {
            self.sharpening.clamp(MIN_SHARPENING, MAX_SHARPENING)
        } else {
            0.0
        };
        self.playback_speed = if self.playback_speed.is_finite() {
            self.playback_speed
                .clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED)
        } else {
            1.0
        };
        let (ts, te) = sanitize_trim_bounds(self.trim_start_pct, self.trim_end_pct);
        self.framing = self.framing.sanitized();
        self.trim_start_pct = ts;
        self.trim_end_pct = te;
        // Keep legacy `smooth_loop: true` seamlessly mapped to `0.5s` real GPU loop crossfade.
        if self.smooth_loop && self.loop_crossfade == LoopCrossfade::Off {
            self.loop_crossfade = LoopCrossfade::HalfSec;
        }
        self.smooth_loop = self.loop_crossfade != LoopCrossfade::Off;
        self
    }

    pub fn effective_loop_crossfade_ms(&self) -> u64 {
        if self.loop_crossfade != LoopCrossfade::Off {
            self.loop_crossfade.millis()
        } else if self.smooth_loop {
            LoopCrossfade::HalfSec.millis()
        } else {
            0
        }
    }

    pub fn has_visual_adjustments(&self) -> bool {
        (self.contrast - 1.0).abs() >= 0.005
            || (self.saturation - 1.0).abs() >= 0.005
            || self.blur >= 0.05
            || self.debanding
            || self.sharpening >= 0.005
            || self.anime_clean_sharp
            || self.still_motion_fx != StillMotionFx::Off
    }

    pub fn has_trim_or_smooth_loop(&self) -> bool {
        self.trim_start_pct >= 0.005
            || self.trim_end_pct <= 0.995
            || self.effective_loop_crossfade_ms() > 0
    }

    pub fn reset_visual_adjustments(&mut self) {
        self.contrast = 1.0;
        self.saturation = 1.0;
        self.blur = 0.0;
        self.debanding = false;
        self.sharpening = 0.0;
        self.anime_clean_sharp = false;
        self.still_motion_fx = StillMotionFx::Off;
    }

    pub fn reset_trim_and_loop(&mut self) {
        self.trim_start_pct = 0.0;
        self.trim_end_pct = 1.0;
        self.smooth_loop = false;
        self.loop_crossfade = LoopCrossfade::Off;
    }

    pub fn approx_eq(&self, other: &Self) -> bool {
        (self.brightness - other.brightness).abs() < 0.005
            && (self.contrast - other.contrast).abs() < 0.005
            && (self.saturation - other.saturation).abs() < 0.005
            && (self.blur - other.blur).abs() < 0.05
            && self.debanding == other.debanding
            && (self.sharpening - other.sharpening).abs() < 0.005
            && self.anime_clean_sharp == other.anime_clean_sharp
            && self.still_motion_fx == other.still_motion_fx
            && (self.playback_speed - other.playback_speed).abs() < 0.005
            && self.fit_mode == other.fit_mode
            && self.framing == other.framing
            && (self.trim_start_pct - other.trim_start_pct).abs() < 0.002
            && (self.trim_end_pct - other.trim_end_pct).abs() < 0.002
            && self.effective_loop_crossfade_ms() == other.effective_loop_crossfade_ms()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaylistSource {
    /// Cycles through Favorites when non-empty; otherwise falls back to My Wallpapers.
    #[default]
    FavoritesOrMyWallpapers,
    /// Cycles through all user wallpapers in My Wallpapers.
    MyWallpapers,
}

impl PlaylistSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::FavoritesOrMyWallpapers => "Favorites (fallback: My Wallpapers)",
            Self::MyWallpapers => "All My Wallpapers",
        }
    }
}

/// Sanitize auto-cycle playlist interval (`0` = Off; otherwise clamped to `1..=1440` minutes).
pub fn sanitize_playlist_interval(mins: u32) -> u32 {
    if mins == 0 {
        0
    } else {
        mins.clamp(1, 1440)
    }
}

/// Pure daemon-side playlist rotation timer that respects Smart Auto-Pause and never cycles while paused.
#[derive(Debug, Clone)]
pub struct PlaylistCycler {
    last_switch: Instant,
    shuffle_state: u64,
}

impl Default for PlaylistCycler {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaylistCycler {
    pub fn new() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15)
            ^ 0xA5A5_5A5A_1234_5678;
        Self {
            last_switch: Instant::now(),
            shuffle_state: if seed == 0 { 1 } else { seed },
        }
    }

    #[cfg(test)]
    pub fn with_start(start: Instant) -> Self {
        Self {
            last_switch: start,
            shuffle_state: 0x5EED_CAFE_BABE_1337,
        }
    }

    pub fn reset(&mut self, now: Instant) {
        self.last_switch = now;
    }

    fn next_rand(&mut self) -> u64 {
        let mut x = self.shuffle_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.shuffle_state = if x == 0 { 1 } else { x };
        self.shuffle_state
    }

    /// Pick the next wallpaper immediately (used by `On Startup` rotation or manual Next).
    pub fn pick_next(&mut self, config: &AppConfig) -> Option<String> {
        if config.playlist_shuffle {
            let candidates = config.playlist_candidates();
            let others: Vec<&String> = candidates
                .iter()
                .filter(|id| id.as_str() != config.active_wallpaper.as_str())
                .collect();
            if !others.is_empty() {
                let idx = (self.next_rand() as usize) % others.len();
                return Some(others[idx].clone());
            }
            return None;
        }
        config.next_playlist_wallpaper_id()
    }

    /// Return the next candidate wallpaper ID if the auto-cycle interval has elapsed and the
    /// engine is NOT paused; returns `None` while paused, disabled, or when < 2 items exist.
    pub fn next_due_at(
        &mut self,
        config: &AppConfig,
        is_paused: bool,
        now: Instant,
    ) -> Option<String> {
        let interval = sanitize_playlist_interval(config.playlist_interval_mins);
        if interval == 0 || is_paused {
            return None;
        }
        let target = Duration::from_secs(interval as u64 * 60);
        if now.saturating_duration_since(self.last_switch) < target {
            return None;
        }
        let next = self.pick_next(config)?;
        self.last_switch = now;
        Some(next)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomWallpaperKind {
    Image,
    Video,
    YouTubeVideo,
    /// Native `wgpu` 3D `.glb` / `.gltf` model.
    Scene3D,
    /// Interactive HTML5 / WebGL / Three.js 3D scene hosted in Windows 11 WebView2 (`index.html`).
    Web3D,
    /// Multi-layer 2.5D/3D depth-parallax scene rendered in `wgpu` (`ourwallpaper_parallax.json`).
    Parallax3D,
}

impl CustomWallpaperKind {
    pub fn is_video(&self) -> bool {
        matches!(self, Self::Video | Self::YouTubeVideo)
    }

    pub fn is_3d(&self) -> bool {
        matches!(self, Self::Scene3D | Self::Web3D | Self::Parallax3D)
    }

    pub fn badge_label(&self) -> &'static str {
        match self {
            Self::Image => "IMAGE",
            Self::Video | Self::YouTubeVideo => "VIDEO",
            Self::Scene3D | Self::Parallax3D => "3D",
            Self::Web3D => "3D WEB",
        }
    }
}

pub fn infer_wallpaper_kind_from_path(path: &Path, from_url: bool) -> CustomWallpaperKind {
    if path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("ourwallpaper_parallax.json"))
    {
        return CustomWallpaperKind::Parallax3D;
    }
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png" | "jpg" | "jpeg" | "webp") => CustomWallpaperKind::Image,
        Some("glb" | "gltf") => CustomWallpaperKind::Scene3D,
        Some("html" | "htm") => CustomWallpaperKind::Web3D,
        _ if from_url => CustomWallpaperKind::YouTubeVideo,
        _ => CustomWallpaperKind::Video,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomWallpaper {
    pub id: String,
    pub name: String,
    pub kind: CustomWallpaperKind,
    /// Path on disk to the video file or 3D scene entry.
    pub path: String,
    #[serde(default)]
    pub description: String,
    /// Verified decoded pixel width read directly from Windows Media Foundation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_width: Option<u32>,
    /// Verified decoded pixel height read directly from Windows Media Foundation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_height: Option<u32>,
    /// Verified frame rate (rounded FPS) read directly from Windows Media Foundation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_fps: Option<u32>,
    /// File size on disk in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_size_bytes: Option<u64>,
}

impl CustomWallpaper {
    /// Honest card pill badge (`TRUE 4K`, `2K`, `1080p`, `720p`, etc.) strictly from real decoded dimensions.
    pub fn verified_tier_tag(&self) -> Option<String> {
        let (w, h) = (self.video_width?, self.video_height?);
        if w == 0 || h == 0 {
            return None;
        }
        Some(verified_tier_label_from_dims(w, h))
    }

    /// Ground-truth resolution + FPS badge, e.g. `TRUE 4K · 3840×2160 · 60 FPS` or `1080p · 1920×1080 · 30 FPS`.
    pub fn verified_specs_badge(&self) -> Option<String> {
        let (w, h) = (self.video_width?, self.video_height?);
        if w == 0 || h == 0 {
            return None;
        }
        let tier = verified_tier_label_from_dims(w, h);
        if let Some(fps) = self.video_fps.filter(|&f| f > 0) {
            Some(format!("{tier} · {w}×{h} · {fps} FPS"))
        } else {
            Some(format!("{tier} · {w}×{h}"))
        }
    }

    /// Full specs summary including file size (when known) for the Right Active Wallpaper Inspector,
    /// e.g. `TRUE 4K · 3840×2160 · 30 FPS · 54.0 MB`.
    pub fn verified_specs_with_size(&self) -> Option<String> {
        let base = self.verified_specs_badge()?;
        if let Some(bytes) = self.file_size_bytes.filter(|&b| b > 0) {
            let mb = bytes as f64 / (1024.0 * 1024.0);
            Some(format!("{base} · {mb:.1} MB"))
        } else {
            Some(base)
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GpuPreference {
    #[default]
    Auto,
    LowPower,
    HighPerformance,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    // A recovery session may run, but must never persist its fallback defaults.
    // Carry this guard across telemetry for offline Studio saves. Normal
    // configs never serialize it and recovery snapshots cannot be saved.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) recovery_only: bool,
    #[serde(default)]
    pub clock: crate::engine::clock::ClockConfig,
    #[serde(default)]
    pub transition: crate::automation::Transition,
    #[serde(default)]
    pub transition_style: crate::automation::TransitionStyle,
    #[serde(default)]
    pub schedule: crate::automation::Schedule,
    #[serde(default)]
    pub stats: crate::engine::stats::Stats,
    // Before per-display widgets the HUD followed clock.all_displays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stats_all_displays: Option<bool>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub display_clocks: HashMap<String, crate::engine::clock::ClockConfig>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub display_stats: HashMap<String, crate::engine::stats::Stats>,
    #[serde(default)]
    pub shortcuts: crate::automation::Shortcuts,
    /// Internal schema version used for one-time safe defaults migration (e.g. legacy 30 -> 60 FPS).
    pub config_version: u32,
    pub active_wallpaper: String,
    pub monitor_layout: MonitorLayout,
    /// Optional per-monitor overrides keyed by Windows monitor device name (e.g. `\\.\DISPLAY1`).
    pub per_monitor_wallpapers: HashMap<String, String>,
    /// Target FPS cap (0 = Unlimited; default = 60).
    pub fps_cap: u32,
    pub pause_mode: PauseMode,
    /// Keep uncovered displays playing while a fullscreen or maximized window covers another one.
    #[serde(default)]
    pub keep_other_displays_running: bool,
    /// Pause rendering & free VRAM automatically when running on laptop Battery or Windows Power Saver.
    pub pause_on_battery: bool,
    #[serde(default)]
    pub gpu_preference: GpuPreference,
    #[serde(default)]
    pub oled_pixel_shift: bool,
    #[serde(default)]
    pub oled_idle: OledIdleConfig,
    #[serde(default)]
    pub focus_blur: FocusBlurConfig,
    pub mouse_reactive: bool,
    pub video_scaling: VideoScaling,
    /// Global wallpaper brightness multiplier (`0.30`..=`1.00`, default `1.00`).
    pub brightness: f32,
    /// Live playback speed multiplier (`0.25`..=`2.00`, default `1.00`) for videos and built-in shaders.
    pub playback_speed: f32,
    /// Optional custom download/storage directory for video wallpapers.
    pub wallpapers_dir: Option<String>,
    /// Per-wallpaper saved visual properties (`brightness`, `playback_speed`, `fit_mode`).
    pub wallpaper_overrides: HashMap<String, WallpaperTuning>,
    /// Ordered list of user-favorited wallpaper IDs.
    pub favorites: Vec<String>,
    /// Auto-cycle playlist rotation interval in minutes (`0` = Off, `15`, `30`, `60`, `1440` = Daily).
    pub playlist_interval_mins: u32,
    /// Pool of wallpapers used by the auto-cycle playlist when `active_playlist_id` is `None`.
    pub playlist_source: PlaylistSource,
    /// User-created named Smart Playlists.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub playlists: Vec<NamedPlaylist>,
    /// Selected named playlist ID for rotation (`None` uses `playlist_source`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_playlist_id: Option<String>,
    /// Shuffle playlist rotation order instead of sequential cycling.
    #[serde(default)]
    pub playlist_shuffle: bool,
    /// Automatically advance/shuffle to the next playlist wallpaper when OurWallpaper starts.
    #[serde(default)]
    pub playlist_on_startup: bool,
    /// External community `catalog.json` feed URLs added by the user (HTTPS + SSRF-checked).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_catalog_urls: Vec<CustomCatalogSource>,
    /// Opt-in hands-free background GitHub Releases auto-update (default `false`).
    pub auto_update: bool,
    /// Opt-in automatic sync of a static PNG desktop frame via `SPI_SETDESKWALLPAPER` on wallpaper
    /// switch so Windows boot, lock-screen unlock, and monitor wake show zero old-wallpaper flash.
    pub sync_static_wallpaper: bool,
    /// Executable names (case-insensitive, e.g. `blender.exe`, `obs64.exe`) that trigger automatic
    /// pause even while running in windowed mode.
    pub pause_apps: Vec<String>,
    /// Executable names excluded from fullscreen/maximized automatic pause.
    pub never_pause_apps: Vec<String>,
    /// Optional download size cap in megabytes (`None` = Unlimited). Synced between Discover & Settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_download_size_mb: Option<u64>,
    /// Optional download speed limit in KB/s (`0` = Unlimited).
    #[serde(default)]
    pub download_speed_limit_kbps: u64,
    /// True when `download_speed_limit_kbps` was calibrated by the `Auto 80%` throughput probe.
    #[serde(default)]
    pub download_speed_auto_80: bool,
    /// Last measured steady-state line speed (in Mbps) reported by `Auto 80%`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_speed_measured_mbps: Option<u32>,
    /// Optional browser profile for `--cookies-from-browser` on YouTube (`""` = Off, or
    /// `"edge"`, `"chrome"`, `"brave"`, `"firefox"`, `"opera"`). Helps when YouTube flags an IP/VPN.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub youtube_cookies_browser: String,
    pub custom_wallpapers: Vec<CustomWallpaper>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            recovery_only: false,
            clock: Default::default(),
            transition: Default::default(),
            transition_style: Default::default(),
            schedule: Default::default(),
            stats: Default::default(),
            stats_all_displays: None,
            display_clocks: HashMap::new(),
            display_stats: HashMap::new(),
            shortcuts: Default::default(),
            config_version: CURRENT_CONFIG_VERSION,
            active_wallpaper: DEFAULT_WALLPAPER_ID.to_string(),
            monitor_layout: MonitorLayout::PerMonitor,
            per_monitor_wallpapers: HashMap::new(),
            fps_cap: 60,
            pause_mode: PauseMode::Fullscreen,
            keep_other_displays_running: false,
            pause_on_battery: true,
            gpu_preference: GpuPreference::Auto,
            oled_pixel_shift: false,
            oled_idle: OledIdleConfig::default(),
            focus_blur: FocusBlurConfig::default(),
            mouse_reactive: true,
            video_scaling: VideoScaling::Fill,
            brightness: 1.0,
            playback_speed: 1.0,
            wallpapers_dir: None,
            wallpaper_overrides: HashMap::new(),
            favorites: Vec::new(),
            playlist_interval_mins: 0,
            playlist_source: PlaylistSource::FavoritesOrMyWallpapers,
            playlists: Vec::new(),
            active_playlist_id: None,
            playlist_shuffle: false,
            playlist_on_startup: false,
            custom_catalog_urls: Vec::new(),
            auto_update: false,
            sync_static_wallpaper: false,
            pause_apps: Vec::new(),
            never_pause_apps: Vec::new(),
            max_download_size_mb: None,
            download_speed_limit_kbps: 0,
            download_speed_auto_80: false,
            download_speed_measured_mbps: None,
            youtube_cookies_browser: String::new(),
            custom_wallpapers: Vec::new(),
        }
    }
}

pub fn app_data_dir() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        PathBuf::from(appdata).join("OurWallpaper")
    } else if let Some(profile) = std::env::var_os("USERPROFILE") {
        PathBuf::from(profile)
            .join("AppData")
            .join("Roaming")
            .join("OurWallpaper")
    } else {
        PathBuf::from(".ourwallpaper")
    }
}

pub fn config_file_path() -> PathBuf {
    app_data_dir().join("config.toml")
}

pub fn default_wallpapers_dir() -> PathBuf {
    app_data_dir().join("wallpapers")
}

pub fn bin_dir() -> PathBuf {
    app_data_dir().join("bin")
}

/// Destination PNG path for the optional Seamless Static Boot Frame (`%APPDATA%\OurWallpaper\cache\static_sync.png`).
pub fn static_sync_frame_path() -> PathBuf {
    app_data_dir().join("cache").join("static_sync.png")
}

/// Atomically write text to `path` via a sibling temp file + rename so crashes or concurrent readers
/// never observe a half-written or corrupted `config.toml` / `ipc.json`.
pub fn atomic_write_text(path: &Path, body: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    let tmp_path =
        path.with_file_name(format!(".{file_name}.{}.{nanos:x}.{seq}.tmp", std::process::id()));

    let result = (|| -> Result<()> {
        let mut f = std::fs::File::create(&tmp_path)
            .with_context(|| format!("creating temp file {}", tmp_path.display()))?;
        f.write_all(body.as_bytes())
            .with_context(|| format!("writing temp file {}", tmp_path.display()))?;
        f.sync_all().context("flushing temporary file")?;
        drop(f);

        // A sharing violation must never cost us the previous valid file.
        for _ in 0..4 {
            if std::fs::rename(&tmp_path, path).is_ok() {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        std::fs::rename(&tmp_path, path).with_context(|| format!("replacing {}", path.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp_path);
    }
    result
}

// Never truncate a previous recovery copy if corruption recurs.
fn preserve_corrupt_config(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    for n in 0..1000 {
        let backup = if n == 0 {
            path.with_extension("toml.corrupt.bak")
        } else {
            path.with_extension(format!("toml.corrupt.{n}.bak"))
        };
        match std::fs::File::create_new(backup) {
            Ok(mut file) => {
                file.write_all(bytes)?;
                return file.sync_all();
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("No free config backup name"))
}

/// 4 MiB of UTF-8 TOML, including the library. Apply the same limit on write
/// so this version cannot create a file it would refuse to reload.
fn toml_has_top_level_key(text: &str, key: &str) -> bool {
    toml::from_str::<toml::Table>(text).is_ok_and(|table| table.contains_key(key))
}

const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

fn read_config(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read};
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(Error::new(ErrorKind::InvalidData, "config exceeds 4 MiB"));
    }
    Ok(bytes)
}

/// Only library membership participates in this generation. A probe, favorite
/// or framing change during a slow scan must survive a successful merge.
pub(crate) struct FolderScan {
    dir: Option<String>,
    generation: Vec<(String, String)>,
    removed: HashSet<String>,
    added: Vec<CustomWallpaper>,
}

impl FolderScan {
    pub fn run(mut snapshot: AppConfig) -> Self {
        let generation: Vec<_> = snapshot.custom_wallpapers.iter()
            .map(|w| (w.id.clone(), w.path.clone())).collect();
        snapshot.sync_wallpapers_folder();
        let mut removed: HashSet<_> = generation.iter().map(|(id, _)| id.clone()).collect();
        let added = snapshot.custom_wallpapers.into_iter().filter(|w| !removed.remove(&w.id)).collect();
        Self { dir: snapshot.wallpapers_dir, generation, removed, added }
    }

    pub fn merge(mut self, live: &mut AppConfig) -> bool {
        if (self.removed.is_empty() && self.added.is_empty())
            || self.dir != live.wallpapers_dir
            || !self.generation.iter().map(|(id, path)| (id, path))
                .eq(live.custom_wallpapers.iter().map(|w| (&w.id, &w.path))) {
            return false;
        }
        live.custom_wallpapers.retain(|w| !self.removed.contains(&w.id));
        live.prune_removed(&self.removed);
        self.added.append(&mut live.custom_wallpapers);
        live.custom_wallpapers = self.added;
        true
    }
}

impl AppConfig {
    pub(crate) fn widgets_for(&self, id: &str, primary: bool)
        -> (crate::engine::clock::ClockConfig, crate::engine::stats::Stats)
    {
        let mut clock = self.clock;
        clock.enabled &= primary || self.clock.all_displays;
        let mut stats = self.stats;
        stats.enabled &= primary || self.stats_all_displays.unwrap_or(self.clock.all_displays);
        (self.display_clocks.get(id).copied().unwrap_or(clock),
         self.display_stats.get(id).copied().unwrap_or(stats))
    }

    pub(crate) fn apply_clock_to_all(&mut self, mut clock: crate::engine::clock::ClockConfig) {
        self.stats_all_displays.get_or_insert(self.clock.all_displays);
        clock.all_displays = true;
        self.clock = clock;
        self.display_clocks.clear();
    }

    pub(crate) fn apply_stats_to_all(&mut self, stats: crate::engine::stats::Stats) {
        self.stats_all_displays = Some(true);
        self.stats = stats;
        self.display_stats.clear();
    }

    /// Clamp numeric tuning knobs to safe bounds and migrate legacy v0/v1 configs cleanly.
    pub fn sanitize_and_migrate(&mut self) -> bool {
        let mut migrated = self.clock.sanitize();
        let old = (self.stats, self.schedule.dim_percent, self.schedule.day.start, self.schedule.night.start);
        self.stats.sanitize();
        for clock in self.display_clocks.values_mut() {
            migrated |= clock.sanitize();
        }
        for stats in self.display_stats.values_mut() {
            migrated |= stats.sanitize();
        }
        self.schedule.dim_percent = self.schedule.dim_percent.min(50);
        self.schedule.day.start = self.schedule.day.start.min(1439);
        self.schedule.night.start = self.schedule.night.start.min(1439);
        migrated |= old != (self.stats, self.schedule.dim_percent, self.schedule.day.start, self.schedule.night.start);
        if self.config_version < CURRENT_CONFIG_VERSION {
            // Migrate legacy v0/v1 configs that still held the old 30 FPS default up to 60 FPS.
            if self.fps_cap == 30 {
                self.fps_cap = 60;
            }
            self.config_version = CURRENT_CONFIG_VERSION;
            migrated = true;
        }

        let clean_brightness = if self.brightness.is_finite() {
            self.brightness.clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS)
        } else {
            1.0
        };
        if self.brightness.is_nan() || (clean_brightness - self.brightness).abs() > f32::EPSILON {
            self.brightness = clean_brightness;
            migrated = true;
        }

        let clean_speed = if self.playback_speed.is_finite() {
            self.playback_speed
                .clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED)
        } else {
            1.0
        };
        if self.playback_speed.is_nan() || (clean_speed - self.playback_speed).abs() > f32::EPSILON {
            self.playback_speed = clean_speed;
            migrated = true;
        }

        // FPS cap: `0` = Unlimited, otherwise clamp to a sane 15..=240 window. Hostile values like
        // `fps_cap = 1` would otherwise stall the daemon's IPC/tray loop for a full second per frame.
        let clean_fps = sanitize_fps_cap(self.fps_cap);
        if clean_fps != self.fps_cap {
            self.fps_cap = clean_fps;
            migrated = true;
        }

        // Migrate retired or blank wallpaper selections seamlessly to `starfield_nebula`.
        if self.active_wallpaper.trim().is_empty()
            || RETIRED_BUILTIN_IDS.contains(&self.active_wallpaper.as_str())
        {
            self.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
            migrated = true;
        }
        let retired_mons: Vec<String> = self
            .per_monitor_wallpapers
            .iter()
            .filter(|(_, v)| v.trim().is_empty() || RETIRED_BUILTIN_IDS.contains(&v.as_str()))
            .map(|(k, _)| k.clone())
            .collect();
        for mon in retired_mons {
            self.per_monitor_wallpapers.remove(&mon);
            migrated = true;
        }

        // Sanitize per-wallpaper tuning overrides and prune retired built-in IDs.
        let before_ov = self.wallpaper_overrides.len();
        self.wallpaper_overrides
            .retain(|k, _| !k.trim().is_empty() && !RETIRED_BUILTIN_IDS.contains(&k.as_str()));
        if self.wallpaper_overrides.len() != before_ov {
            migrated = true;
        }
        for tuning in self.wallpaper_overrides.values_mut() {
            let clean = tuning.sanitized();
            if tuning.brightness.is_nan()
                || tuning.contrast.is_nan()
                || tuning.saturation.is_nan()
                || tuning.blur.is_nan()
                || tuning.sharpening.is_nan()
                || tuning.playback_speed.is_nan()
                || tuning.trim_start_pct.is_nan()
                || tuning.trim_end_pct.is_nan()
                || !tuning.approx_eq(&clean)
                || tuning.smooth_loop != clean.smooth_loop
                || tuning.loop_crossfade != clean.loop_crossfade
            {
                *tuning = clean;
                migrated = true;
            }
        }

        if sanitize_app_rule_list(&mut self.pause_apps) {
            migrated = true;
        }
        if sanitize_app_rule_list(&mut self.never_pause_apps) {
            migrated = true;
        }

        // Deduplicate favorites and remove retired built-in IDs.
        let mut seen_fav = HashSet::new();
        let before_fav = self.favorites.len();
        self.favorites.retain(|id| {
            !id.trim().is_empty()
                && !RETIRED_BUILTIN_IDS.contains(&id.as_str())
                && seen_fav.insert(id.clone())
        });
        if self.favorites.len() != before_fav {
            migrated = true;
        }

        let clean_interval = sanitize_playlist_interval(self.playlist_interval_mins);
        if clean_interval != self.playlist_interval_mins {
            self.playlist_interval_mins = clean_interval;
            migrated = true;
        }

        let clean_focus = self.focus_blur.sanitized();
        if clean_focus != self.focus_blur {
            self.focus_blur = clean_focus;
            migrated = true;
        }
        let clean_oled = self.oled_idle.sanitized();
        if clean_oled != self.oled_idle {
            self.oled_idle = clean_oled;
            migrated = true;
        }

        // Sanitize named Smart Playlists (trim names, deduplicate IDs & wallpaper IDs, enforce bounds).
        let mut seen_pl = HashSet::new();
        let before_pl = self.playlists.clone();
        self.playlists.retain_mut(|pl| {
            pl.id = pl.id.trim().chars().take(64).collect();
            pl.name = pl
                .name
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .chars()
                .take(64)
                .collect();
            if pl.id.is_empty() || pl.name.is_empty() || !seen_pl.insert(pl.id.clone()) {
                return false;
            }
            let mut seen_wp = HashSet::new();
            pl.wallpaper_ids.retain(|id| {
                !id.trim().is_empty()
                    && !RETIRED_BUILTIN_IDS.contains(&id.as_str())
                    && seen_wp.insert(id.clone())
            });
            pl.wallpaper_ids.truncate(MAX_PLAYLIST_ITEMS);
            true
        });
        self.playlists.truncate(MAX_PLAYLISTS);
        if let Some(ref aid) = self.active_playlist_id
            && !self.playlists.iter().any(|p| &p.id == aid)
        {
            self.active_playlist_id = None;
            migrated = true;
        }
        if self.playlists != before_pl {
            migrated = true;
        }

        // Sanitize custom community catalog URLs (HTTPS-only + SSRF-safe + deduplicated).
        let before_cat = self.custom_catalog_urls.clone();
        let mut seen_urls = HashSet::new();
        self.custom_catalog_urls.retain_mut(|src| {
            src.url = src.url.trim().to_string();
            src.name = src
                .name
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .chars()
                .take(64)
                .collect();
            if src.name.is_empty() {
                src.name = "Community Catalog".to_string();
            }
            src.url.starts_with("https://")
                && src.url.len() <= 2048
                && crate::engine::egress::valid_link(&src.url)
                && seen_urls.insert(src.url.to_ascii_lowercase())
        });
        self.custom_catalog_urls.truncate(MAX_CUSTOM_CATALOGS);
        if self.custom_catalog_urls != before_cat {
            migrated = true;
        }

        if self.max_download_size_mb == Some(0) {
            self.max_download_size_mb = None;
            migrated = true;
        }
        if self.download_speed_limit_kbps == 0 && self.download_speed_auto_80 {
            self.download_speed_auto_80 = false;
            migrated = true;
        }
        let clean_browser = sanitize_cookies_browser(&self.youtube_cookies_browser);
        if clean_browser != self.youtube_cookies_browser {
            self.youtube_cookies_browser = clean_browser;
            migrated = true;
        }

        migrated
    }

    pub fn load() -> Self {
        Self::load_from_path(&config_file_path())
    }

    pub fn load_from_path(path: &Path) -> Self {
        let bytes = match read_config(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let cfg = Self::default();
                let _ = cfg.save_to_path(path);
                return cfg;
            }
            Err(err) => {
                // A lock or transient I/O error is not evidence of corruption.
                log::warn!("Failed to read {}: {err}; leaving it in place", path.display());
                return Self { recovery_only: true, ..Self::default() };
            }
        };
        let parsed = std::str::from_utf8(&bytes).map_err(anyhow::Error::from)
            .and_then(|text| Ok((text, toml::from_str::<Self>(text)?)));
        match parsed {
            Ok((text, mut cfg)) => {
                let mut migrated = false;
                // Serde supplies defaults for keys omitted in older files, so inspect the TOML table too.
                if !toml_has_top_level_key(text, "config_version") {
                    cfg.config_version = 1;
                }
                // Existing Pause on Maximized setups previously paused only the covered display;
                // preserve that behavior by default unless the file chose explicitly.
                if cfg.pause_mode == PauseMode::Maximized
                    && !toml_has_top_level_key(text, "keep_other_displays_running")
                {
                    cfg.keep_other_displays_running = true;
                    migrated = true;
                }
                if cfg.sanitize_and_migrate() || migrated {
                    let _ = cfg.save_to_path(path);
                }
                cfg
            }
            Err(err) => {
                log::warn!("Failed to parse {}: {err}; using defaults", path.display());
                let _ = preserve_corrupt_config(path, &bytes);
                Self { recovery_only: true, ..Self::default() }
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        self.save_to_path(&config_file_path())
    }

    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        anyhow::ensure!(!self.recovery_only, "Config unreadable on load. Restore it and restart before saving.");
        match std::fs::File::open(path) {
            Ok(file) => anyhow::ensure!(file.metadata()?.len() <= MAX_CONFIG_BYTES, "Existing config exceeds 4 MiB"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let body = toml::to_string_pretty(self).context("serializing config.toml")?;
        anyhow::ensure!(body.len() as u64 <= MAX_CONFIG_BYTES, "Config exceeds 4 MiB");
        atomic_write_text(path, &body)
    }

    /// Resolve the active wallpaper storage folder (user-chosen custom path or default `%APPDATA%\OurWallpaper\wallpapers`).
    pub fn resolved_wallpapers_dir(&self) -> PathBuf {
        self.wallpapers_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_wallpapers_dir)
    }

    #[allow(dead_code)]
    pub fn max_download_size_bytes(&self) -> Option<u64> {
        self.max_download_size_mb
            .filter(|&mb| mb > 0)
            .map(|mb| mb.saturating_mul(1024 * 1024))
    }

    /// Only remove a whole managed scene folder if no other library entry uses it.
    pub fn removal_target(&self, entry: &CustomWallpaper) -> (PathBuf, bool) {
        let file = PathBuf::from(&entry.path);
        if matches!(entry.kind, CustomWallpaperKind::Web3D | CustomWallpaperKind::Parallax3D | CustomWallpaperKind::Scene3D)
            && let Some(parent) = file.parent()
        {
            let root = normalize_dir_key(&self.resolved_wallpapers_dir().to_string_lossy());
            let dir = normalize_dir_key(&parent.to_string_lossy());
            let prefix = format!("{dir}\\");
            if !root.is_empty()
                && dir.starts_with(&format!("{root}\\"))
                && !self.custom_wallpapers.iter().any(|other| {
                    other.id != entry.id && normalize_dir_key(&other.path).starts_with(&prefix)
                })
            {
                return (parent.to_path_buf(), true);
            }
        }
        (file, false)
    }

    /// Rename a custom wallpaper entry in-place with safe whitespace/control-char sanitization.
    pub fn rename_custom_wallpaper(&mut self, id: &str, new_name: &str) -> Result<String, String> {
        let clean: String = new_name
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(100)
            .collect();
        let clean = clean.trim().to_string();
        if clean.is_empty() {
            return Err("Wallpaper name cannot be empty.".to_string());
        }
        let Some(entry) = self.custom_wallpapers.iter_mut().find(|w| w.id == id) else {
            return Err("Wallpaper not found in library.".to_string());
        };
        entry.name = clean.clone();
        Ok(clean)
    }

    /// Resolve effective rendering tuning for `wallpaper_id`, preferring per-wallpaper saved
    /// overrides and falling back cleanly to baseline defaults.
    pub fn effective_tuning_for(&self, wallpaper_id: &str) -> WallpaperTuning {
        if let Some(ov) = self.wallpaper_overrides.get(wallpaper_id) {
            return ov.sanitized();
        }
        WallpaperTuning {
            brightness: self.brightness,
            playback_speed: self.playback_speed,
            fit_mode: self.video_scaling,
            ..Default::default()
        }
        .sanitized()
    }

    pub fn has_custom_tuning(&self, wallpaper_id: &str) -> bool {
        self.wallpaper_overrides.contains_key(wallpaper_id)
    }

    /// Save per-wallpaper tuning for `wallpaper_id`; clears the override entry cleanly if equal
    /// to baseline defaults (`100% / 1.0x / Fill`).
    pub fn set_tuning_for(&mut self, wallpaper_id: &str, tuning: WallpaperTuning) {
        let clean = tuning.sanitized();
        let baseline = WallpaperTuning {
            brightness: self.brightness,
            playback_speed: self.playback_speed,
            fit_mode: self.video_scaling,
            ..Default::default()
        }
        .sanitized();
        if clean.approx_eq(&baseline) {
            self.wallpaper_overrides.remove(wallpaper_id);
        } else {
            self.wallpaper_overrides
                .insert(wallpaper_id.to_string(), clean);
        }
    }

    pub fn reset_tuning_for(&mut self, wallpaper_id: &str) -> bool {
        self.wallpaper_overrides.remove(wallpaper_id).is_some()
    }

    pub fn is_favorite(&self, wallpaper_id: &str) -> bool {
        self.favorites.iter().any(|id| id == wallpaper_id)
    }

    /// Toggle favorite status for `wallpaper_id`; returns `true` if now favorited, `false` if removed.
    pub fn toggle_favorite(&mut self, wallpaper_id: &str) -> bool {
        if let Some(pos) = self.favorites.iter().position(|id| id == wallpaper_id) {
            self.favorites.remove(pos);
            false
        } else {
            self.favorites.push(wallpaper_id.to_string());
            true
        }
    }

    /// Remove stale per-wallpaper tuning overrides and favorites when a wallpaper is deleted.
    pub fn prune_wallpaper_metadata(&mut self, wallpaper_id: &str) {
        // Only after an explicit removal succeeds, never for a disconnected library.
        for phase in [&mut self.schedule.day, &mut self.schedule.night] {
            if phase.wallpaper == wallpaper_id {
                phase.wallpaper = DEFAULT_WALLPAPER_ID.to_owned();
            }
        }
        self.wallpaper_overrides.remove(wallpaper_id);
        self.favorites.retain(|id| id != wallpaper_id);
        for pl in &mut self.playlists {
            pl.wallpaper_ids.retain(|id| id != wallpaper_id);
        }
    }

    /// Ordered candidate wallpaper IDs eligible for the auto-cycle playlist.
    pub fn playlist_candidates(&self) -> Vec<String> {
        let valid_custom: HashSet<&str> = self
            .custom_wallpapers
            .iter()
            .map(|w| w.id.as_str())
            .collect();
        let is_valid_id =
            |id: &str| id == DEFAULT_WALLPAPER_ID || valid_custom.contains(id);

        if let Some(ref active_pl_id) = self.active_playlist_id
            && let Some(pl) = self.playlists.iter().find(|p| &p.id == active_pl_id)
        {
            let items: Vec<String> = pl
                .wallpaper_ids
                .iter()
                .filter(|id| is_valid_id(id.as_str()))
                .cloned()
                .collect();
            if !items.is_empty() {
                return items;
            }
        }

        if self.playlist_source == PlaylistSource::FavoritesOrMyWallpapers {
            let favs: Vec<String> = self
                .favorites
                .iter()
                .filter(|id| is_valid_id(id.as_str()))
                .cloned()
                .collect();
            if !favs.is_empty() {
                return favs;
            }
        }
        self.custom_wallpapers.iter().map(|w| w.id.clone()).collect()
    }

    /// Pick the next wallpaper ID in the active playlist after `active_wallpaper`, wrapping around.
    pub fn next_playlist_wallpaper_id(&self) -> Option<String> {
        let candidates = self.playlist_candidates();
        if candidates.is_empty() {
            return None;
        }
        if candidates.len() == 1 {
            return if candidates[0] == self.active_wallpaper {
                None
            } else {
                Some(candidates[0].clone())
            };
        }
        let next_idx = match candidates.iter().position(|id| id == &self.active_wallpaper) {
            Some(pos) => (pos + 1) % candidates.len(),
            None => 0,
        };
        Some(candidates[next_idx].clone())
    }

    pub fn wallpapers_folder_stats(&self) -> (usize, u64) {
        folder_video_stats(&self.resolved_wallpapers_dir())
    }

    /// Resolve which wallpaper ID should be shown on a given monitor device name.
    pub fn wallpaper_for_monitor(&self, monitor_name: &str) -> &str {
        if self.monitor_layout == MonitorLayout::PerMonitor
            && let Some(id) = self.per_monitor_wallpapers.get(monitor_name)
        {
            return id.as_str();
        }
        self.active_wallpaper.as_str()
    }

    /// Return ordered list of all available wallpaper IDs (built-ins + custom).
    pub fn all_wallpaper_ids(&self, builtin_ids: &[&str]) -> Vec<String> {
        let mut out: Vec<String> = builtin_ids.iter().map(|s| (*s).to_string()).collect();
        for cw in &self.custom_wallpapers {
            if !out.contains(&cw.id) {
                out.push(cw.id.clone());
            }
        }
        out
    }

    /// Synchronize `custom_wallpapers` directly with the user's `wallpapers` folder on disk:
    /// - Automatically prunes any custom wallpaper whose file no longer exists on disk
    ///   (resetting `active_wallpaper` to `starfield_nebula` if the active video was deleted).
    /// - Automatically registers any untracked `.mp4` / `.webm` / `.mkv` / `.mov` files
    ///   present in `resolved_wallpapers_dir()`, newest first.
    ///
    /// Returns `true` if `custom_wallpapers` or active selections changed.
    pub fn sync_wallpapers_folder(&mut self) -> bool {
        let dir = self.resolved_wallpapers_dir();
        self.sync_wallpapers_folder_in(&dir)
    }

    /// Cleanly transition the wallpaper library when the user switches `wallpapers_dir` from
    /// `old_dir` to `new_dir`: prunes entries that lived inside `old_dir` (while keeping external
    /// files outside `old_dir`), falls back active selections to `starfield_nebula` if pruned,
    /// and registers wallpapers inside `new_dir`.
    pub fn switch_wallpapers_dir(&mut self, old_dir: &Path, new_dir: &Path) -> bool {
        let old_key = normalize_dir_key(&old_dir.to_string_lossy());
        let new_key = normalize_dir_key(&new_dir.to_string_lossy());
        let mut changed = false;

        if !old_key.is_empty() && old_key != new_key {
            let old_prefix = format!("{old_key}\\");
            let new_prefix = if new_key.is_empty() {
                None
            } else {
                Some(format!("{new_key}\\"))
            };
            let mut removed_ids = HashSet::new();
            self.custom_wallpapers.retain(|cw| {
                let p_key = normalize_dir_key(&cw.path);
                let in_old = p_key.starts_with(&old_prefix)
                    && !new_prefix
                        .as_deref()
                        .is_some_and(|np| p_key.starts_with(np));
                if in_old {
                    removed_ids.insert(cw.id.clone());
                    changed = true;
                }
                !in_old
            });
            if !removed_ids.is_empty() {
                self.per_monitor_wallpapers
                    .retain(|_, v| !removed_ids.contains(v));
                self.wallpaper_overrides
                    .retain(|k, _| !removed_ids.contains(k));
                self.favorites.retain(|id| !removed_ids.contains(id));
                if removed_ids.contains(&self.active_wallpaper) {
                    self.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
                }
            }
        }

        if self.sync_wallpapers_folder_in(new_dir) {
            changed = true;
        }
        changed
    }

    fn prune_removed(&mut self, removed_ids: &HashSet<String>) {
        if !removed_ids.is_empty() {
            self.per_monitor_wallpapers
                .retain(|_, v| !removed_ids.contains(v));
            self.wallpaper_overrides
                .retain(|k, _| !removed_ids.contains(k));
            self.favorites.retain(|id| !removed_ids.contains(id));
            for pl in &mut self.playlists {
                pl.wallpaper_ids.retain(|id| !removed_ids.contains(id));
            }
            if removed_ids.contains(&self.active_wallpaper) {
                self.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
            }
        }
    }

    pub fn sync_wallpapers_folder_in(&mut self, dir: &Path) -> bool {
        let mut changed = false;

        // Missing media on a disconnected drive or a transient metadata error is not a deletion.
        let mut removed_ids: HashSet<String> = HashSet::new();
        self.custom_wallpapers.retain(|cw| {
            let path = Path::new(&cw.path);
            let deleted = confirmed_missing(path);
            if deleted {
                removed_ids.insert(cw.id.clone());
                changed = true;
            }
            !deleted
        });

        self.prune_removed(&removed_ids);

        // 2. Scan `dir` for any untracked video files (.mp4/.webm/.mkv/.mov/.avi),
        // 3D models (.glb/.gltf), or 3D Web / Parallax scene subdirectories.
        if let Ok(entries) = std::fs::read_dir(dir) {
            let known_paths: HashSet<String> = self
                .custom_wallpapers
                .iter()
                .map(|cw| normalize_path_key(&cw.path))
                .collect();
            let mut known_ids: HashSet<String> = self
                .custom_wallpapers
                .iter()
                .map(|cw| cw.id.clone())
                .collect();

            let mut discovered: Vec<(SystemTime, PathBuf, CustomWallpaperKind, String, String)> =
                Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if !crate::engine::local_files::ordinary(&path) {
                    continue;
                }
                if path.is_dir() {
                    let modified = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(UNIX_EPOCH);
                    let dir_name = friendly_name_from_path(&path);
                    let parallax_manifest = path.join("ourwallpaper_parallax.json");
                    let web_index = path.join("index.html");
                    let candidate = if parallax_manifest.is_file() {
                        Some((
                            parallax_manifest,
                            CustomWallpaperKind::Parallax3D,
                            dir_name,
                            "3D Parallax Scene".to_string(),
                        ))
                    } else if web_index.is_file() {
                        Some((
                            web_index,
                            CustomWallpaperKind::Web3D,
                            dir_name,
                            "3D WebGL Scene".to_string(),
                        ))
                    } else {
                        find_direct_gltf_in_dir(&path).map(|gltf_file| {
                            (
                                gltf_file,
                                CustomWallpaperKind::Scene3D,
                                dir_name,
                                "3D Model Scene".to_string(),
                            )
                        })
                    };
                    if let Some((entry_path, kind, name, desc)) = candidate
                        && crate::engine::local_files::ordinary(&entry_path)
                    {
                        let key = normalize_path_key(&entry_path.to_string_lossy());
                        if !known_paths.contains(&key) {
                            discovered.push((modified, entry_path, kind, name, desc));
                        }
                    }
                    continue;
                }

                let kind_and_desc = if is_supported_video_file(&path) {
                    Some((
                        CustomWallpaperKind::Video,
                        "Synced from Wallpapers folder".to_string(),
                    ))
                } else if infer_wallpaper_kind_from_path(&path, false) == CustomWallpaperKind::Image {
                    Some((CustomWallpaperKind::Image, "Local image".to_string()))
                } else if is_supported_3d_model_file(&path) {
                    Some((
                        CustomWallpaperKind::Scene3D,
                        "3D Model · Synced from Wallpapers folder".to_string(),
                    ))
                } else {
                    None
                };

                let Some((kind, desc)) = kind_and_desc else {
                    continue;
                };
                let key = normalize_path_key(&path.to_string_lossy());
                if known_paths.contains(&key) {
                    continue;
                }
                let modified = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                let name = friendly_name_from_path(&path);
                discovered.push((modified, path, kind, name, desc));
            }

            if !discovered.is_empty() {
                // Newest first so freshly added/dropped wallpapers appear at top-left of My Wallpapers.
                discovered.sort_by_key(|a| std::cmp::Reverse(a.0));
                let mut new_entries =
                    Vec::with_capacity(discovered.len() + self.custom_wallpapers.len());
                for (_, path, kind, name, description) in discovered {
                    let file_size_bytes = std::fs::metadata(&path).ok().map(|m| m.len());
                    let path_str = path.to_string_lossy().to_string();
                    let mut id = deterministic_file_wallpaper_id(&path_str);
                    let mut salt = 1u32;
                    while !known_ids.insert(id.clone()) {
                        id = deterministic_file_wallpaper_id(&format!("{path_str}#{salt}"));
                        salt = salt.wrapping_add(1);
                    }
                    new_entries.push(CustomWallpaper {
                        id,
                        name,
                        kind,
                        path: path_str,
                        description,
                        video_width: None,
                        video_height: None,
                        video_fps: None,
                        file_size_bytes,
                    });
                }
                new_entries.append(&mut self.custom_wallpapers);
                self.custom_wallpapers = new_entries;
                changed = true;
            }
        }

        changed
    }

    /// Lazily probe real Media Foundation video dimensions, FPS, and file size for up to
    /// `max_per_call` video entries that do not yet have verified specs cached in `config.toml`.
    pub fn enrich_missing_video_specs(&mut self, max_per_call: usize) -> bool {
        let mut probed = 0usize;
        let mut changed = false;
        for cw in &mut self.custom_wallpapers {
            if probed >= max_per_call {
                break;
            }
            if !cw.kind.is_video() || (cw.video_width.is_some() && cw.video_height.is_some()) {
                continue;
            }
            if !Path::new(&cw.path).is_file() {
                continue;
            }
            probed += 1;
            if let Ok(specs) = crate::engine::video::probe_video_specs(&cw.path) {
                cw.video_width = Some(specs.width);
                cw.video_height = Some(specs.height);
                cw.video_fps = Some(specs.fps);
                cw.file_size_bytes = Some(specs.file_size_bytes);
                changed = true;
            }
        }
        changed
    }
}

fn dir_total_bytes(dir: &Path) -> u64 {
    dir_total_bytes_bounded(dir, 8)
}

fn dir_total_bytes_bounded(dir: &Path, max_depth: usize) -> u64 {
    if max_depth == 0 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut sum = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(ft) = entry.file_type() {
            if ft.is_symlink() {
                continue;
            }
            if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    sum = sum.saturating_add(meta.len());
                }
            } else if ft.is_dir() {
                sum = sum.saturating_add(dir_total_bytes_bounded(&p, max_depth - 1));
            }
        }
    }
    sum
}

pub fn folder_video_stats(dir: &Path) -> (usize, u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut count = 0usize;
    let mut total_bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let is_scene_dir = path.join("index.html").is_file()
                || path.join("ourwallpaper_parallax.json").is_file()
                || find_direct_gltf_in_dir(&path).is_some();
            if is_scene_dir {
                count += 1;
                total_bytes = total_bytes.saturating_add(dir_total_bytes(&path));
            }
        } else if (is_supported_video_file(&path) || is_supported_3d_model_file(&path)
            || infer_wallpaper_kind_from_path(&path, false) == CustomWallpaperKind::Image)
            && let Ok(meta) = entry.metadata()
        {
            count += 1;
            total_bytes = total_bytes.saturating_add(meta.len());
        }
    }
    (count, total_bytes)
}

fn find_direct_gltf_in_dir(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if is_supported_3d_model_file(&p) {
            return Some(p);
        }
    }
    None
}

pub fn is_supported_3d_model_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 64 {
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("glb") || ext.eq_ignore_ascii_case("gltf"))
}

// A missing parent can be an unplugged drive. Don't discard that selection
// or treat a transient sharing / permission error as a deletion.
pub(crate) fn confirmed_missing(path: &std::path::Path) -> bool {
    match path.metadata() {
        Ok(meta) => !meta.is_file(),
        Err(err) => err.kind() == std::io::ErrorKind::NotFound
            && path.parent().is_some_and(std::path::Path::is_dir),
    }
}

pub fn normalize_path_key(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// Normalize a path key for directory containment comparisons: strips Windows `\\?\` verbatim
/// prefix, normalizes slashes, lowercases, and strips trailing backslashes.
pub fn normalize_dir_key(path: &str) -> String {
    let norm = normalize_path_key(path);
    let stripped = if let Some(unc) = norm.strip_prefix("\\\\?\\unc\\") {
        format!("\\\\{unc}")
    } else if let Some(rest) = norm.strip_prefix("\\\\?\\") {
        rest.to_string()
    } else {
        norm
    };
    stripped.trim_end_matches('\\').to_string()
}

/// Returns `true` if `stem` (case-insensitive, ignoring any `.ext` suffix) matches a reserved
/// Windows DOS device name (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`).
pub fn is_reserved_windows_device_name(stem: &str) -> bool {
    let base = stem
        .split('.')
        .next()
        .unwrap_or(stem)
        .trim()
        .to_ascii_uppercase();
    matches!(
        base.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$" | "CONOUT$"
            | "COM¹" | "COM²" | "COM³" | "LPT¹" | "LPT²" | "LPT³"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// UTF-8-safe Windows filename sanitizer: strips illegal characters (`<>:"/\|?*`) and control chars,
/// collapses whitespace, trims leading/trailing dots & spaces, caps length by Unicode scalar count,
/// and protects against reserved Windows DOS device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`).
pub fn sanitize_windows_filename(raw: &str, fallback: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        let forbidden = matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || ch.is_control();
        out.push(if forbidden { ' ' } else { ch });
    }
    let collapsed: String = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed: String = collapsed
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .chars()
        .take(max_chars.max(8))
        .collect();
    let clean = trimmed.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if clean.is_empty() {
        return if crate::engine::local_files::valid_leaf(fallback) {
            fallback.to_string()
        } else {
            "Wallpaper".to_string()
        };
    }
    if is_reserved_windows_device_name(clean) {
        return format!("_{clean}");
    }
    clean.to_string()
}

/// Remove a file or directory on Windows with short retry backoff so transient sharing locks
/// (e.g., Media Foundation decoder or WebView2 process teardown) never cause spurious OS Error 32.
pub fn remove_path_with_retry(path: &Path, is_dir: bool) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..10 {
        let res = if is_dir {
            if !path.exists() {
                return Ok(());
            }
            std::fs::remove_dir_all(path)
        } else {
            if !path.exists() {
                return Ok(());
            }
            std::fs::remove_file(path)
        };
        match res {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                std::thread::sleep(Duration::from_millis(40 + attempt * 15));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("Failed to remove path")))
}

/// Normalize a path for Win32 `SHFileOperationW`: absolute path, backslashes only,
/// and no `\\?\` extended-length verbatim prefix (which `SHFileOperationW` rejects).
fn normalize_shell_op_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let s = abs.to_string_lossy().replace('/', "\\");
    let stripped = if let Some(unc) = s.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{unc}")
    } else if let Some(rest) = s.strip_prefix("\\\\?\\") {
        rest.to_string()
    } else {
        s
    };
    PathBuf::from(stripped)
}

/// Returns `true` when a `SHFileOperationW` error code indicates the file is actively locked
/// (e.g. `ERROR_SHARING_VIOLATION` `0x20`, `ERROR_LOCK_VIOLATION` `0x21`, `DE_SHARINGVIOLATION` `0x78`).
fn is_shell_op_sharing_lock(code: i32) -> bool {
    matches!(code, 0x20 | 0x21 | 0x78 | 0x7E)
}

/// Move a file or directory safely to the Windows Recycle Bin via `SHFileOperationW`
/// (`FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI`) with bounded retry backoff
/// so recently-closed Media Foundation handles finish releasing cleanly.
pub fn move_to_recycle_bin_with_retry(path: &Path) -> std::io::Result<()> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW,
        SHFileOperationW,
    };
    use windows::core::PCWSTR;

    let norm = normalize_shell_op_path(path);
    let mut last_code = 0i32;

    for attempt in 0..14u64 {
        if !norm.try_exists()? {
            return Ok(());
        }
        let wide: Vec<u16> = norm
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain([0u16, 0u16])
            .collect();
        let mut op = SHFILEOPSTRUCTW {
            hwnd: HWND::default(),
            wFunc: FO_DELETE,
            pFrom: PCWSTR(wide.as_ptr()),
            pTo: PCWSTR::null(),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
            ..Default::default()
        };
        let code = unsafe { SHFileOperationW(&mut op) };
        if code == 0 && !op.fAnyOperationsAborted.as_bool() && !norm.try_exists()? {
            return Ok(());
        }
        last_code = code;
        std::thread::sleep(Duration::from_millis(50 + attempt * 20));
    }

    if is_shell_op_sharing_lock(last_code) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "File is currently in use by another application. Close any app using it and try again.",
        ));
    }

    Err(std::io::Error::other(format!(
        "Recycle Bin operation failed (code 0x{last_code:x})"
    )))
}

/// Permanent deletion is allowed only when explicitly requested.
pub fn delete_path_for_user(
    path: &Path,
    is_dir: bool,
    use_recycle_bin: bool,
) -> std::io::Result<bool> {
    delete_with_recycler(path, is_dir, use_recycle_bin, move_to_recycle_bin_with_retry)
}

fn delete_with_recycler(
    path: &Path,
    is_dir: bool,
    use_recycle_bin: bool,
    recycle: impl FnOnce(&Path) -> std::io::Result<()>,
) -> std::io::Result<bool> {
    if !crate::engine::local_files::ordinary(path) {
        return Err(std::io::Error::other("Expected a local wallpaper without links or junctions"));
    }
    if !path.try_exists()? {
        if !path.parent().is_some_and(Path::is_dir) {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "Wallpaper folder unavailable"));
        }
        return Ok(use_recycle_bin);
    }
    if use_recycle_bin {
        recycle(path)?;
        return Ok(true);
    }
    remove_path_with_retry(path, is_dir)?;
    Ok(false)
}

pub fn is_supported_video_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 1024 {
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("mp4")
                || ext.eq_ignore_ascii_case("webm")
                || ext.eq_ignore_ascii_case("mkv")
                || ext.eq_ignore_ascii_case("mov")
                || ext.eq_ignore_ascii_case("avi")
        })
}

pub fn deterministic_file_wallpaper_id(path: &str) -> String {
    let key = normalize_path_key(path);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("file_{hash:016x}")
}

fn friendly_name_from_path(path: &Path) -> String {
    let raw = if path.is_dir() {
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Wallpaper")
    } else {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Wallpaper")
    };
    // Trim trailing `[video_id]` suffix produced by URL downloads when syncing from disk.
    let without_id = if let Some(idx) = raw.rfind(" [")
        && raw.ends_with(']')
        && idx > 0
    {
        &raw[..idx]
    } else {
        raw
    };
    let cleaned: String = without_id
        .replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        "Wallpaper".to_string()
    } else {
        cleaned
    }
}

/// Query available free bytes on the volume containing `dir` via Win32 `GetDiskFreeSpaceExW`.
pub fn available_disk_space_bytes(dir: &Path) -> Option<u64> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    // The user may be choosing quality before the first download creates this directory.
    let dir = dir.ancestors().find(|ancestor| ancestor.is_dir())?;
    let wide: Vec<u16> = dir
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut free_avail = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_avail, &mut total, &mut total_free)
    };
    if ok != 0 { Some(free_avail) } else { None }
}

/// Verify that `dir` can be created/written and has at least `min_bytes` of free disk space,
/// returning a calm, actionable user-facing error instead of raw OS error codes.
pub fn check_destination_writable_and_space(dir: &Path, min_bytes: u64) -> Result<()> {
    if let Err(err) = std::fs::create_dir_all(dir) {
        anyhow::bail!(
            "Cannot access your Wallpapers folder ({}). Choose a writable folder in Settings ({}).",
            dir.display(),
            friendly_io_error_hint(&err)
        );
    }

    if let Some(free) = available_disk_space_bytes(dir)
        && free < min_bytes
    {
        let need_mb = (min_bytes as f64) / (1024.0 * 1024.0);
        let free_mb = (free as f64) / (1024.0 * 1024.0);
        anyhow::bail!(
            "Not enough free disk space in your Wallpapers folder ({free_mb:.0} MB free, need at least {need_mb:.0} MB). Free up space or pick another drive in Settings."
        );
    }

    let probe = dir.join(format!(
        ".ourwallpaper_write_probe_{}_{}.tmp",
        std::process::id(),
        ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    match std::fs::File::create(&probe) {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(err) => {
            anyhow::bail!(
                "Cannot write to your Wallpapers folder ({}). Choose a writable folder in Settings ({}).",
                dir.display(),
                friendly_io_error_hint(&err)
            );
        }
    }
}

fn friendly_io_error_hint(err: &std::io::Error) -> &'static str {
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => "permission denied",
        std::io::ErrorKind::NotFound => "path not found",
        std::io::ErrorKind::StorageFull => "disk is full",
        std::io::ErrorKind::ReadOnlyFilesystem => "drive is read-only",
        _ => "folder is not writable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deleting_a_scheduled_wallpaper_preserves_the_other_phase() {
        let mut config = AppConfig::default();
        config.schedule.enabled = true;
        config.schedule.day.wallpaper = "morning".into();
        config.schedule.night.wallpaper = "moon".into();
        config.prune_wallpaper_metadata("moon");
        assert_eq!(config.schedule.day.wallpaper, "morning");
        assert_eq!(config.schedule.night.wallpaper, DEFAULT_WALLPAPER_ID);
        assert!(config.schedule.enabled);
        config.prune_wallpaper_metadata("morning");
        assert_eq!(config.schedule.day.wallpaper, DEFAULT_WALLPAPER_ID);
    }

    #[test]
    fn read_and_replace_failures_leave_existing_settings_intact() {
        use std::os::windows::fs::OpenOptionsExt;
        let path =
            std::env::temp_dir().join(format!("ourwallpaper-locked-{}.toml", std::process::id()));
        std::fs::write(&path, "# original").unwrap();
        let guard = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        let _ = AppConfig::load_from_path(&path);
        assert!(atomic_write_text(&path, "replacement").is_err());
        drop(guard);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# original");
        std::fs::remove_file(&path).unwrap();
        assert!(available_disk_space_bytes(&path.join("not-created")).is_some());
    }

    #[test]
    fn audit_concurrent_config_replacements_are_complete_on_unicode_paths() {
        let dir = std::env::temp_dir().join(format!("ow_إعدادات 🌙_{}", std::process::id()));
        let file = dir.join("config.toml");
        let a = "name = 'موجة 🌊'\\n".to_owned() + &"#A".repeat(2048);
        let b = "name = '星空'\\n".to_owned() + &"#B".repeat(1234);
        atomic_write_text(&file, &a).unwrap();
        std::thread::scope(|scope| {
            for text in [&a, &b] {
                let path = &file;
                scope.spawn(move || {
                    for _ in 0..16 { atomic_write_text(path, text).unwrap(); }
                });
            }
            for _ in 0..120 {
                let text = std::fs::read_to_string(&file).unwrap();
                assert!(text == a || text == b);
            }
        });
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn config_toml_roundtrip_and_tuning_fields() {
        let mut cfg = AppConfig {
            fps_cap: 144,
            pause_mode: PauseMode::Maximized,
            keep_other_displays_running: true,
            pause_on_battery: false,
            video_scaling: VideoScaling::Fit,
            brightness: 0.72,
            playback_speed: 1.5,
            wallpapers_dir: Some(r"D:\Wallpapers".to_string()),
            ..Default::default()
        };
        cfg.per_monitor_wallpapers
            .insert(r"\\.\DISPLAY1".to_string(), "starfield_nebula".to_string());
        cfg.custom_wallpapers.push(CustomWallpaper {
            id: "yt_1".to_string(),
            name: "Neon Rain Loop".to_string(),
            kind: CustomWallpaperKind::YouTubeVideo,
            path: r"D:\Wallpapers\neon_rain.mp4".to_string(),
            description: "Imported from YouTube".to_string(),
            video_width: Some(3840),
            video_height: Some(2160),
            video_fps: Some(60),
            file_size_bytes: Some(54 * 1024 * 1024),
        });

        let encoded = toml::to_string_pretty(&cfg).expect("serialize config");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize config");

        assert_eq!(decoded.fps_cap, 144);
        assert_eq!(decoded.pause_mode, PauseMode::Maximized);
        assert!(decoded.keep_other_displays_running);
        assert!(!decoded.pause_on_battery);
        assert_eq!(decoded.video_scaling, VideoScaling::Fit);
        assert!((decoded.brightness - 0.72).abs() < 0.001);
        assert!((decoded.playback_speed - 1.5).abs() < 0.001);
        assert_eq!(
            decoded.resolved_wallpapers_dir(),
            PathBuf::from(r"D:\Wallpapers")
        );
        assert_eq!(
            decoded.wallpaper_for_monitor(r"\\.\DISPLAY1"),
            "starfield_nebula"
        );
        assert_eq!(decoded.custom_wallpapers.len(), 1);
        assert_eq!(decoded.custom_wallpapers[0].id, "yt_1");
        assert_eq!(
            decoded.custom_wallpapers[0].verified_specs_badge().as_deref(),
            Some("TRUE 4K · 3840×2160 · 60 FPS")
        );
        assert_eq!(
            decoded.custom_wallpapers[0].verified_specs_with_size().as_deref(),
            Some("TRUE 4K · 3840×2160 · 60 FPS · 54.0 MB")
        );
        assert_eq!(
            decoded.custom_wallpapers[0].verified_tier_tag().as_deref(),
            Some("TRUE 4K")
        );
        assert_eq!(verified_tier_label_from_dims(2560, 1440), "2K");
        assert_eq!(verified_tier_label_from_dims(1920, 1080), "1080p");
        assert_eq!(verified_tier_label_from_dims(1280, 720), "720p");
        assert_eq!(verified_tier_label_from_dims(960, 540), "540p");
    }

    #[test]
    fn obsolete_preview_section_does_not_discard_live_preferences() {
        let cfg: AppConfig = toml::from_str(
            "fps_cap = 45\n[clock]\nenabled = true\n[taskbar]\nstyle = 'acrylic'\nopacity = 100"
        ).unwrap();
        assert_eq!(cfg.fps_cap, 45);
        assert!(cfg.clock.enabled);
        assert!(!toml::to_string(&cfg).unwrap().contains("[taskbar]"));
    }

    #[test]
    fn migrates_legacy_maximized_config_to_keep_other_displays_running() {
        let dir = std::env::temp_dir().join(format!(
            "ourwallpaper_legacy_max_cfg_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Legacy v1.2.10 config with pause_mode = "maximized" and no keep_other_displays_running key
        let legacy_max = dir.join("legacy_max.toml");
        std::fs::write(
            &legacy_max,
            "config_version = 2\npause_mode = \"maximized\"\n",
        )
        .unwrap();
        let loaded = AppConfig::load_from_path(&legacy_max);
        assert_eq!(loaded.pause_mode, PauseMode::Maximized);
        assert!(
            loaded.keep_other_displays_running,
            "Legacy Maximized configs must stay per-monitor by default"
        );
        let persisted = std::fs::read_to_string(&legacy_max).unwrap();
        assert!(persisted.contains("keep_other_displays_running = true"));

        // 2. Explicit keep_other_displays_running = false with Maximized must be respected
        let explicit_false = dir.join("explicit_false.toml");
        std::fs::write(
            &explicit_false,
            "config_version = 2\npause_mode = \"maximized\"\nkeep_other_displays_running = false\n",
        )
        .unwrap();
        let loaded_false = AppConfig::load_from_path(&explicit_false);
        assert_eq!(loaded_false.pause_mode, PauseMode::Maximized);
        assert!(!loaded_false.keep_other_displays_running);

        // 3. Legacy Fullscreen config without keep_other_displays_running keeps default false without rewriting
        let legacy_fs = dir.join("legacy_fs.toml");
        let fs_raw = "config_version = 2\npause_mode = \"fullscreen\"\n";
        std::fs::write(&legacy_fs, fs_raw).unwrap();
        let loaded_fs = AppConfig::load_from_path(&legacy_fs);
        assert_eq!(loaded_fs.pause_mode, PauseMode::Fullscreen);
        assert!(!loaded_fs.keep_other_displays_running);
        assert_eq!(std::fs::read_to_string(&legacy_fs).unwrap(), fs_raw);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrates_legacy_30fps_config_to_60fps_and_clamps_tuning() {
        let mut legacy = AppConfig {
            config_version: 1,
            active_wallpaper: "aurora_veil".to_string(),
            fps_cap: 30,
            brightness: 0.05,
            playback_speed: 5.0,
            ..Default::default()
        };
        legacy
            .per_monitor_wallpapers
            .insert(r"\\.\DISPLAY2".to_string(), "obsidian_crystal_3d".to_string());
        assert!(legacy.sanitize_and_migrate());
        assert_eq!(legacy.config_version, CURRENT_CONFIG_VERSION);
        assert_eq!(legacy.active_wallpaper, DEFAULT_WALLPAPER_ID);
        assert!(legacy.per_monitor_wallpapers.is_empty());
        assert_eq!(legacy.fps_cap, 60);
        assert!((legacy.brightness - MIN_BRIGHTNESS).abs() < 0.001);
        assert!((legacy.playback_speed - MAX_PLAYBACK_SPEED).abs() < 0.001);

        // Once on v2, an explicit user choice of 30 FPS is preserved.
        legacy.fps_cap = 30;
        assert!(!legacy.sanitize_and_migrate());
        assert_eq!(legacy.fps_cap, 30);
    }

    #[test]
    fn sanitizes_nan_inf_extreme_fps_and_backs_up_corrupt_config_files() {
        let hostile_toml = "config_version = 2\nactive_wallpaper = \"  \"\nbrightness = nan\nplayback_speed = inf\nfps_cap = 99999\n";
        let mut parsed: AppConfig = toml::from_str(hostile_toml).expect("valid TOML");
        assert!(parsed.sanitize_and_migrate());
        assert_eq!(parsed.active_wallpaper, DEFAULT_WALLPAPER_ID);
        assert!((parsed.brightness - 1.0).abs() < 1e-4);
        assert!((parsed.playback_speed - 1.0).abs() < 1e-4);
        assert_eq!(parsed.fps_cap, MAX_FPS_CAP);

        parsed.fps_cap = 1;
        assert!(parsed.sanitize_and_migrate());
        assert_eq!(parsed.fps_cap, MIN_FPS_CAP);

        parsed.fps_cap = 0; // Unlimited stays Unlimited
        assert!(!parsed.sanitize_and_migrate());
        assert_eq!(parsed.fps_cap, 0);

        // Invalid UTF-8 & truncated TOML recover cleanly with .corrupt.bak preserved
        let tmp = std::env::temp_dir().join(format!(
            "ourwallpaper_corrupt_cfg_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let bad_path = tmp.join("config.toml");
        std::fs::write(&bad_path, [0xFFu8, 0xFE, 0x00, 0x80]).unwrap();
        let recovered = AppConfig::load_from_path(&bad_path);
        assert!(recovered.save_to_path(&bad_path).is_err());
        assert_eq!(std::fs::read(&bad_path).unwrap(), [0xFFu8, 0xFE, 0x00, 0x80]);
        assert_eq!(recovered.active_wallpaper, DEFAULT_WALLPAPER_ID);
        assert_eq!(
            std::fs::read(tmp.join("config.toml.corrupt.bak")).unwrap(),
            [0xFFu8, 0xFE, 0x00, 0x80]
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn blocked_loads_cannot_replace_the_original_even_after_unlock() {
        use std::os::windows::fs::OpenOptionsExt;
        let path = std::env::temp_dir().join(format!("ow_budget_{}.toml", std::process::id()));
        std::fs::write(&path, "fps_cap = 144").unwrap();
        let lock = std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let fallback = AppConfig::load_from_path(&path);
        drop(lock);
        assert!(fallback.save_to_path(&path).is_err());
        let via_ipc: AppConfig = serde_json::from_slice(&serde_json::to_vec(&fallback).unwrap()).unwrap();
        assert!(via_ipc.save_to_path(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fps_cap = 144");
        let bytes = vec![b' '; MAX_CONFIG_BYTES as usize + 1];
        std::fs::write(&path, &bytes).unwrap();
        assert!(AppConfig::load_from_path(&path).save_to_path(&path).is_err());
        assert!(AppConfig::default().save_to_path(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn folder_results_reject_stale_paths_and_preserve_new_tuning() {
        let dir = std::env::temp_dir().join(format!("ow_scan_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = AppConfig { wallpapers_dir: Some(dir.to_string_lossy().into()), ..Default::default() };
        std::fs::write(dir.join("clip.mp4"), [0; 2048]).unwrap();
        let scan = FolderScan::run(cfg.clone());
        cfg.wallpapers_dir = None;
        assert!(!scan.merge(&mut cfg));
        cfg.wallpapers_dir = Some(dir.to_string_lossy().into());
        let stale = FolderScan::run(cfg.clone());
        let scan = FolderScan::run(cfg.clone());
        cfg.fps_cap = 144;
        assert!(scan.merge(&mut cfg));
        assert!(!stale.merge(&mut cfg));
        assert_eq!(cfg.fps_cap, 144);
        assert_eq!(cfg.custom_wallpapers.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn workflows_pin_actions_lock_cargo_and_isolate_publication() {
        let release = include_str!("../.github/workflows/release.yml");
        let winget = include_str!("../.github/workflows/winget-release.yml");
        for workflow in [
            release,
            include_str!("../.github/workflows/ci.yml"),
            include_str!("../.github/workflows/pages.yml"),
            winget,
        ] {
            for line in workflow.lines() {
                if let Some((_, action)) = line.split_once("uses: ") {
                    let sha = action.split_once('@').unwrap().1.split_whitespace().next().unwrap();
                    assert_eq!(sha.len(), 40);
                    assert!(sha.bytes().all(|c| c.is_ascii_hexdigit()));
                }
                if line.contains("cargo ") {
                    assert!(line.contains("--locked"));
                }
            }
        }
        let (build, publish) = release.split_once("  publish:").unwrap();
        assert!(!build.contains(": write"));
        assert!(build.contains("github.ref_type == 'tag'"));
        assert!(build.contains(r#"$env:GITHUB_REF_NAME -cne "v$version""#));
        assert!(publish.contains("needs: build") && publish.contains("attestations: write"));

        // WinGet workflow must never pull unpinned winget-releaser/cargo-binstall; must verify pinned Komac SHA-256.
        assert!(!winget.contains("winget-releaser"), "winget-release.yml must not use unpinned winget-releaser");
        assert!(!winget.contains("cargo-binstall"), "winget-release.yml must not invoke cargo-binstall");
        assert!(winget.contains("$PSNativeCommandUseErrorActionPreference = $true"));
        assert!(winget.contains("Get-FileHash -Algorithm SHA256"));
        assert!(winget.contains("^[vV]"));
        assert!(winget.contains("workflow_dispatch"));
        assert!(winget.contains("OurWallpaper-[vV].*-win-x64\\.zip"));
        let sha_line = winget
            .lines()
            .find(|l| l.contains("$expectedSha256 = '"))
            .expect("pinned Komac SHA-256 must be present");
        let sha = sha_line.split('\'').nth(1).unwrap();
        assert_eq!(sha.len(), 64);
        assert!(sha.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn consecutive_config_recoveries_keep_both_originals() {
        let path = std::env::temp_dir().join(format!("ow_recover_{}.toml", std::process::id()));
        for byte in [0xff_u8, 0xfe] {
            std::fs::write(&path, [byte]).unwrap();
            AppConfig::load_from_path(&path);
        }
        for (suffix, byte) in [("toml.corrupt.bak", 0xff), ("toml.corrupt.1.bak", 0xfe)] {
            let copy = path.with_extension(suffix);
            assert_eq!(std::fs::read(&copy).unwrap(), [byte]);
            std::fs::remove_file(copy).unwrap();
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn offline_folder_preserves_library_ids_favorites_and_tuning() {
        let dir = std::env::temp_dir().join(format!("ow_offline_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("星空 🌃.mp4");
        std::fs::write(&clip, [0; 2048]).unwrap();
        let mut cfg = AppConfig::default();
        assert!(cfg.sync_wallpapers_folder_in(&dir));
        let id = cfg.custom_wallpapers[0].id.clone();
        cfg.favorites.push(id.clone());
        cfg.wallpaper_overrides.insert(id.clone(), Default::default());
        std::fs::remove_file(&clip).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        for recycle in [true, false] {
            assert!(delete_path_for_user(&clip, false, recycle).is_err());
        }
        assert!(!cfg.sync_wallpapers_folder_in(&dir));
        assert_eq!(cfg.custom_wallpapers[0].id, id);
        assert!(cfg.favorites.contains(&id));
        assert!(cfg.wallpaper_overrides.contains_key(&id));
        std::fs::create_dir(&dir).unwrap();
        assert!(cfg.sync_wallpapers_folder_in(&dir));
        assert!(cfg.custom_wallpapers.is_empty());
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn folder_sync_registers_new_videos_prunes_deleted_and_reports_stats() {
        let tmp = std::env::temp_dir().join(format!(
            "ourwallpaper_sync_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let vid_a = tmp.join("Neon_City [abc123].mp4");
        let ignored = tmp.join("partial.mp4.part");
        std::fs::write(&vid_a, vec![0xAAu8; 4096]).unwrap();
        std::fs::write(&ignored, vec![0xBBu8; 4096]).unwrap();

        let (count, bytes) = folder_video_stats(&tmp);
        assert_eq!(count, 1);
        assert_eq!(bytes, 4096);

        let mut cfg = AppConfig::default();
        assert!(cfg.sync_wallpapers_folder_in(&tmp));
        assert_eq!(cfg.custom_wallpapers.len(), 1);
        assert_eq!(cfg.custom_wallpapers[0].name, "Neon City");
        let synced_id = cfg.custom_wallpapers[0].id.clone();

        assert!(!cfg.sync_wallpapers_folder_in(&tmp));

        cfg.active_wallpaper = synced_id;
        std::fs::remove_file(&vid_a).unwrap();
        assert!(cfg.sync_wallpapers_folder_in(&tmp));
        assert!(cfg.custom_wallpapers.is_empty());
        assert_eq!(cfg.active_wallpaper, DEFAULT_WALLPAPER_ID);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sanitizes_reserved_windows_device_names_and_multibyte_unicode_safely() {
        assert!(is_reserved_windows_device_name("CON"));
        assert!(is_reserved_windows_device_name("nul.mp4"));
        assert!(is_reserved_windows_device_name("com1"));
        assert!(is_reserved_windows_device_name("LPT9"));
        assert!(!is_reserved_windows_device_name("CONSOLE"));

        assert_eq!(sanitize_windows_filename("CON", "fallback", 56), "_CON");
        assert_eq!(sanitize_windows_filename("aux.mp4", "fallback", 56), "_aux.mp4");
        assert_eq!(sanitize_windows_filename("...   ", "fallback", 56), "fallback");

        // Multi-byte Arabic, Cyrillic, CJK, and emoji truncation must never split UTF-8 bytes
        let long_unicode = "🌌 شفق قطبي ليلي رائع — кот кайфует — 夜のネオン東京サイバーパンク4Kループ動画 ✨🔥";
        let sanitized = sanitize_windows_filename(long_unicode, "fallback", 24);
        assert!(sanitized.chars().count() <= 24);
        assert!(!sanitized.is_empty());

        // Full Unicode path case-folding on NTFS
        assert_eq!(
            normalize_path_key(r"C:/Wallpapers/Кот/Äpfel.MP4"),
            normalize_path_key(r"c:\wallpapers\кот\äpfel.mp4")
        );
    }

    #[test]
    fn switching_wallpapers_dir_prunes_old_folder_and_syncs_new_folder_cleanly() {
        let base = std::env::temp_dir().join(format!(
            "ourwallpaper_switch_dir_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let dir_a = base.join("folder_a");
        let dir_b = base.join("folder_b");
        let external = base.join("external");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::create_dir_all(&external).unwrap();

        let vid_a = dir_a.join("Clip_A.mp4");
        let vid_b = dir_b.join("Clip_B.mp4");
        let vid_ext = external.join("External_Pick.mp4");
        std::fs::write(&vid_a, vec![1u8; 4096]).unwrap();
        std::fs::write(&vid_b, vec![2u8; 8192]).unwrap();
        std::fs::write(&vid_ext, vec![3u8; 4096]).unwrap();

        let mut cfg = AppConfig::default();
        assert!(cfg.sync_wallpapers_folder_in(&dir_a));
        cfg.custom_wallpapers.push(CustomWallpaper {
            id: deterministic_file_wallpaper_id(&vid_ext.to_string_lossy()),
            name: "External Pick".to_string(),
            kind: CustomWallpaperKind::Video,
            path: vid_ext.to_string_lossy().to_string(),
            description: "Local".to_string(),
            video_width: None,
            video_height: None,
            video_fps: None,
            file_size_bytes: Some(4096),
        });
        cfg.active_wallpaper = cfg.custom_wallpapers[0].id.clone();

        // Switch folder_a -> folder_b: Clip_A pruned, active resets to default, Clip_B synced, External preserved
        assert!(cfg.switch_wallpapers_dir(&dir_a, &dir_b));
        assert_eq!(cfg.active_wallpaper, DEFAULT_WALLPAPER_ID);
        assert!(cfg.custom_wallpapers.iter().any(|w| w.name == "Clip B"));
        assert!(cfg.custom_wallpapers.iter().any(|w| w.name == "External Pick"));
        assert!(!cfg.custom_wallpapers.iter().any(|w| w.name == "Clip A"));
        assert_eq!(folder_video_stats(&dir_b), (1, 8192));

        // Switch back folder_b -> folder_a
        assert!(cfg.switch_wallpapers_dir(&dir_b, &dir_a));
        assert!(cfg.custom_wallpapers.iter().any(|w| w.name == "Clip A"));
        assert!(!cfg.custom_wallpapers.iter().any(|w| w.name == "Clip B"));

        // Disk space & write probe sanity
        assert!(check_destination_writable_and_space(&dir_a, 1024).is_ok());
        assert!(check_destination_writable_and_space(&dir_a, u64::MAX / 2).is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rename_custom_wallpaper_sanitizes_persists_and_rejects_empty() {
        let mut cfg = AppConfig::default();
        cfg.custom_wallpapers.push(CustomWallpaper {
            id: "wp_rename_1".to_string(),
            name: "Original Name".to_string(),
            kind: CustomWallpaperKind::Video,
            path: r"C:\dummy\clip.mp4".to_string(),
            description: "Video".to_string(),
            video_width: None,
            video_height: None,
            video_fps: None,
            file_size_bytes: None,
        });

        assert!(cfg.rename_custom_wallpaper("wp_rename_1", "   \t\n  ").is_err());
        assert!(cfg.rename_custom_wallpaper("missing_id", "Valid").is_err());

        let renamed = cfg
            .rename_custom_wallpaper("wp_rename_1", "  Neon   خلفية\u{0007} 4K  ")
            .expect("rename should succeed");
        assert_eq!(renamed, "Neon خلفية 4K");
        assert_eq!(cfg.custom_wallpapers[0].name, "Neon خلفية 4K");

        // Round-trip through TOML serialization to confirm persistence
        let serialized = toml::to_string_pretty(&cfg).unwrap();
        let reloaded: AppConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(reloaded.custom_wallpapers[0].name, "Neon خلفية 4K");
    }

    #[test]
    fn failed_recycle_keeps_the_file_and_shared_folder_intact() {
        let root = std::env::temp_dir().join(format!("ow_recycle_{}", std::process::id()));
        let folder = root.join("scene");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("index.html");
        std::fs::write(&file, b"example").unwrap();
        let mut cfg = AppConfig {
            wallpapers_dir: Some(root.to_string_lossy().into_owned()),
            ..Default::default()
        };
        cfg.sync_wallpapers_folder_in(&root);
        let item = cfg.custom_wallpapers[0].clone();
        assert_eq!(cfg.removal_target(&item), (folder.clone(), true));
        let mut other = item.clone();
        other.id.push_str("_second");
        other.path = folder.join("extra.mp4").to_string_lossy().into_owned();
        cfg.custom_wallpapers.push(other);
        assert_eq!(cfg.removal_target(&item), (file.clone(), false));
        assert!(delete_with_recycler(&file, false, true, |_| {
            Err(std::io::Error::other("cancelled"))
        }).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"example");
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(folder).unwrap();
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn delete_path_for_user_routes_permanent_delete_and_normalizes_verbatim_paths() {
        assert_eq!(
            normalize_shell_op_path(Path::new(r"\\?\C:\Users\Demo/video.mp4")),
            PathBuf::from(r"C:\Users\Demo\video.mp4")
        );
        assert_eq!(
            normalize_shell_op_path(Path::new(r"\\?\UNC\server\share\clip.mp4")),
            PathBuf::from(r"\\server\share\clip.mp4")
        );

        let dir = std::env::temp_dir().join(format!(
            "ourwallpaper_del_route_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("temp_perm.mp4");
        std::fs::write(&f, vec![0u8; 2048]).unwrap();

        // use_recycle_bin=false must permanently delete directly and report Ok(false)
        let recycled = delete_path_for_user(&f, false, false).expect("permanent delete");
        assert!(!recycled);
        assert!(!f.exists());

        // Non-existent path is a clean no-op
        assert!(delete_path_for_user(&f, false, true).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_wallpaper_tuning_persists_resets_and_prunes_on_delete() {
        let mut cfg = AppConfig::default();
        cfg.custom_wallpapers.push(CustomWallpaper {
            id: "wp_tune_a".to_string(),
            name: "Neon Drift".to_string(),
            kind: CustomWallpaperKind::Video,
            path: r"C:\dummy\a.mp4".to_string(),
            description: "Video".to_string(),
            video_width: None,
            video_height: None,
            video_fps: None,
            file_size_bytes: None,
        });

        // Uncustomized wallpapers inherit clean defaults (100% / 1.0x / Fill)
        assert_eq!(cfg.effective_tuning_for("wp_tune_a"), WallpaperTuning::default());
        assert!(!cfg.has_custom_tuning("wp_tune_a"));

        // Saving custom per-wallpaper properties applies ONLY to that wallpaper ID
        let custom = WallpaperTuning {
            brightness: 0.62,
            playback_speed: 1.5,
            fit_mode: VideoScaling::Fit,
            ..Default::default()
        };
        cfg.set_tuning_for("wp_tune_a", custom);
        assert!(cfg.has_custom_tuning("wp_tune_a"));
        assert_eq!(cfg.effective_tuning_for("wp_tune_a"), custom);
        assert_eq!(
            cfg.effective_tuning_for(DEFAULT_WALLPAPER_ID),
            WallpaperTuning::default()
        );

        // Round-trip through TOML
        let raw = toml::to_string_pretty(&cfg).unwrap();
        let reloaded: AppConfig = toml::from_str(&raw).unwrap();
        assert_eq!(reloaded.effective_tuning_for("wp_tune_a"), custom);

        // Reset restores defaults and removes override entry
        assert!(cfg.reset_tuning_for("wp_tune_a"));
        assert!(!cfg.has_custom_tuning("wp_tune_a"));
        assert_eq!(cfg.effective_tuning_for("wp_tune_a"), WallpaperTuning::default());

        // Pruning metadata on delete cleans both overrides and favorites
        cfg.set_tuning_for("wp_tune_a", custom);
        cfg.toggle_favorite("wp_tune_a");
        assert!(cfg.is_favorite("wp_tune_a"));
        cfg.prune_wallpaper_metadata("wp_tune_a");
        assert!(!cfg.has_custom_tuning("wp_tune_a"));
        assert!(!cfg.is_favorite("wp_tune_a"));
    }

    #[test]
    fn favorites_and_playlist_cycler_respect_pause_and_fall_back_cleanly() {
        let mut cfg = AppConfig::default();
        for (id, name) in [("wp_1", "One"), ("wp_2", "Two"), ("wp_3", "Three")] {
            cfg.custom_wallpapers.push(CustomWallpaper {
                id: id.to_string(),
                name: name.to_string(),
                kind: CustomWallpaperKind::Video,
                path: format!(r"C:\dummy\{id}.mp4"),
                description: "Video".to_string(),
                video_width: None,
                video_height: None,
                video_fps: None,
                file_size_bytes: None,
            });
        }
        cfg.active_wallpaper = "wp_1".to_string();
        cfg.playlist_interval_mins = 15;
        cfg.playlist_source = PlaylistSource::FavoritesOrMyWallpapers;

        // With empty Favorites, FavoritesOrMyWallpapers falls back to My Wallpapers
        assert_eq!(cfg.playlist_candidates(), vec!["wp_1", "wp_2", "wp_3"]);
        assert_eq!(cfg.next_playlist_wallpaper_id().as_deref(), Some("wp_2"));

        // With 2 Favorites, cycles strictly within Favorites
        assert!(cfg.toggle_favorite("wp_1"));
        assert!(cfg.toggle_favorite("wp_3"));
        assert_eq!(cfg.playlist_candidates(), vec!["wp_1", "wp_3"]);
        assert_eq!(cfg.next_playlist_wallpaper_id().as_deref(), Some("wp_3"));

        // PlaylistCycler respects interval AND never cycles while paused (fullscreen game/battery)
        let t0 = Instant::now();
        let mut cycler = PlaylistCycler::with_start(t0);
        // Before 15 minutes elapsed -> None
        assert!(cycler.next_due_at(&cfg, false, t0 + Duration::from_secs(10 * 60)).is_none());
        // After 15 minutes elapsed, while PAUSED -> None
        assert!(cycler.next_due_at(&cfg, true, t0 + Duration::from_secs(20 * 60)).is_none());
        // After unpausing -> yields next Favorite immediately
        assert_eq!(
            cycler.next_due_at(&cfg, false, t0 + Duration::from_secs(20 * 60)).as_deref(),
            Some("wp_3")
        );
        // Interval clamped cleanly (`0` = Off)
        assert_eq!(sanitize_playlist_interval(0), 0);
        assert_eq!(sanitize_playlist_interval(99999), 1440);
    }

    #[test]
    fn auto_update_defaults_false_and_roundtrips_through_toml() {
        let default_cfg = AppConfig::default();
        assert!(!default_cfg.auto_update);

        // Legacy config.toml without `auto_update` loads cleanly as `false`.
        let legacy: AppConfig = toml::from_str("fps_cap = 60\n").unwrap();
        assert!(!legacy.auto_update);

        // Enabling `auto_update` and `max_download_size_mb` persists across TOML round-trip.
        assert_eq!(default_cfg.max_download_size_mb, None);
        assert_eq!(default_cfg.max_download_size_bytes(), None);
        let enabled = AppConfig {
            auto_update: true,
            max_download_size_mb: Some(100),
            ..Default::default()
        };
        assert_eq!(enabled.max_download_size_bytes(), Some(100 * 1024 * 1024));
        let raw = toml::to_string_pretty(&enabled).unwrap();
        let reloaded: AppConfig = toml::from_str(&raw).unwrap();
        assert!(reloaded.auto_update);
        assert_eq!(reloaded.max_download_size_mb, Some(100));

        // Hand-edited `max_download_size_mb = 0` normalizes cleanly to `None` (Unlimited).
        let mut zero_cap: AppConfig = toml::from_str("max_download_size_mb = 0\n").unwrap();
        assert!(zero_cap.sanitize_and_migrate());
        assert_eq!(zero_cap.max_download_size_mb, None);
        assert_eq!(zero_cap.max_download_size_bytes(), None);
    }

    #[test]
    fn dir_switching_and_dot_dir_names_are_handled_safely() {
        let root = std::env::temp_dir().join(format!(
            "ourwallpaper_cfg_dir_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let child = root.join("child_folder");
        let dot_scene = child.join("Three.js Ocean");
        std::fs::create_dir_all(&dot_scene).unwrap();
        std::fs::write(dot_scene.join("index.html"), "<html></html>").unwrap();

        // Directory names containing dots must NOT be truncated at the dot!
        assert_eq!(friendly_name_from_path(&dot_scene), "Three.js Ocean");

        // Switching from a parent folder to a child folder must preserve wallpapers inside the child
        let mut cfg = AppConfig::default();
        cfg.custom_wallpapers.push(CustomWallpaper {
            id: "wp_child".to_string(),
            name: "Three.js Ocean".to_string(),
            kind: CustomWallpaperKind::Web3D,
            path: dot_scene.join("index.html").to_string_lossy().to_string(),
            description: "3D WebGL Scene".to_string(),
            video_width: None,
            video_height: None,
            video_fps: None,
            file_size_bytes: None,
        });
        let old_with_slash = PathBuf::from(format!("{}\\", root.display()));
        cfg.switch_wallpapers_dir(&old_with_slash, &child);
        assert!(
            cfg.custom_wallpapers.iter().any(|w| w.id == "wp_child"),
            "Wallpapers inside new child folder must not be pruned when switching from parent"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn v109_config_migration_trim_bounds_app_rules_and_static_frame_validation() {
        // Legacy pre-v1.0.9 WallpaperTuning TOML (missing contrast/saturation/blur/trim/smooth_loop)
        let legacy_toml = r#"
fps_cap = 60
[wallpaper_overrides.demo]
brightness = 0.85
playback_speed = 1.25
fit_mode = "fit"
"#;
        let mut cfg: AppConfig = toml::from_str(legacy_toml).unwrap();
        assert!(!cfg.sync_static_wallpaper);
        assert!(cfg.pause_apps.is_empty());
        assert!(cfg.never_pause_apps.is_empty());
        let t = cfg.effective_tuning_for("demo");
        assert!((t.brightness - 0.85).abs() < 0.001);
        assert!((t.contrast - 1.0).abs() < 0.001);
        assert!((t.saturation - 1.0).abs() < 0.001);
        assert!((t.blur - 0.0).abs() < 0.001);
        assert!((t.trim_start_pct - 0.0).abs() < 0.001);
        assert!((t.trim_end_pct - 1.0).abs() < 0.001);
        assert!(!t.smooth_loop);

        // Trim bounds clamping & minimum 0.05 gap enforcement
        let (s1, e1) = sanitize_trim_bounds(0.88, 0.89);
        assert!(e1 - s1 >= MIN_TRIM_GAP - 1e-5);
        let (s2, e2) = sanitize_trim_bounds(f32::NAN, f32::INFINITY);
        assert!((s2 - 0.0).abs() < 1e-5 && (e2 - 1.0).abs() < 1e-5);
        let (s3, e3) = sanitize_trim_bounds(0.99, 0.01);
        assert!(s3 <= MAX_TRIM_START + 1e-5 && e3 >= MIN_TRIM_END - 1e-5 && e3 - s3 >= MIN_TRIM_GAP - 1e-5);

        // Extreme visual values clamp safely during sanitize_and_migrate
        cfg.wallpaper_overrides.insert(
            "extreme".to_string(),
            WallpaperTuning {
                brightness: 5.0,
                contrast: 9.0,
                saturation: -2.0,
                blur: 99.0,
                playback_speed: 10.0,
                fit_mode: VideoScaling::Fill,
                framing: Framing::default(),
                trim_start_pct: 0.95,
                trim_end_pct: 0.96,
                smooth_loop: true,
                ..Default::default()
            },
        );
        cfg.pause_apps = vec![
            r"C:\Program Files\Blender\Blender.EXE".to_string(),
            "obs64".to_string(),
            "blender.exe".to_string(),
            "   ".to_string(),
        ];
        cfg.never_pause_apps = vec!["Discord.exe".to_string(), "discord".to_string()];
        assert!(cfg.sanitize_and_migrate());
        let ex = cfg.effective_tuning_for("extreme");
        assert!((ex.contrast - MAX_CONTRAST).abs() < 1e-5);
        assert!((ex.saturation - MIN_SATURATION).abs() < 1e-5);
        assert!((ex.blur - MAX_BLUR).abs() < 1e-5);
        assert!(ex.trim_end_pct - ex.trim_start_pct >= MIN_TRIM_GAP - 1e-5);
        assert!(ex.smooth_loop);
        assert_eq!(cfg.pause_apps, vec!["blender.exe", "obs64.exe"]);
        assert_eq!(cfg.never_pause_apps, vec!["discord.exe"]);

        // Static frame path validator rejects traversal, non-PNG, missing files, and invalid headers
        assert!(validate_static_frame_path(Path::new(r"C:\tmp\..\evil.png")).is_err());
        assert!(validate_static_frame_path(Path::new(r"C:\tmp\photo.jpg")).is_err());

        let tmp = std::env::temp_dir().join(format!("ourwallpaper_static_val_{}.png", std::process::id()));
        std::fs::write(&tmp, b"not a png").unwrap();
        assert!(validate_static_frame_path(&tmp).is_err());
        std::fs::write(&tmp, b"\x89PNG\r\n\x1a\nfakebody").unwrap();
        assert!(validate_static_frame_path(&tmp).is_ok());
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod framing_tests {
    use super::*;

    #[test]
    fn old_and_partial_tuning_deserialize_centered_and_framing_roundtrips() {
        let old: WallpaperTuning = toml::from_str("brightness = 0.8").unwrap();
        assert_eq!(old.framing, Framing::default());
        let partial: WallpaperTuning = toml::from_str("[framing]\nx = 0.1").unwrap();
        assert_eq!(partial.framing, Framing { x: 0.1, ..Default::default() });
        let mut cfg = AppConfig::default();
        let mut tuning = cfg.effective_tuning_for("one");
        tuning.framing = Framing { x: 0.25, y: 0.9, zoom: 2.5 };
        cfg.set_tuning_for("one", tuning);
        let mut copy: AppConfig = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(copy.effective_tuning_for("one"), tuning);
        assert_eq!(copy.effective_tuning_for("two").framing, Framing::default());
        tuning.framing = Framing::default();
        copy.set_tuning_for("one", tuning);
        assert!(!copy.has_custom_tuning("one"));
    }

    #[test]
    fn framing_rejects_invalid_coordinates_and_zoom() {
        assert_eq!(Framing { x: f32::NAN, y: f32::INFINITY, zoom: f32::NEG_INFINITY }.sanitized(),
                   Framing::default());
        assert_eq!(Framing { x: -1.0, y: 2.0, zoom: 9.0 }.sanitized().uniform(), [0., 1., 2.5, 0.]);
        assert_eq!(Framing { zoom: 0., ..Default::default() }.sanitized().zoom, 1.0);
    }

    #[test]
    fn v130_mastering_loop_crossfade_focus_blur_oled_and_smart_playlists_roundtrip() {
        let mut cfg = AppConfig::default();
        for id in ["wp_a", "wp_b", "wp_c"] {
            cfg.custom_wallpapers.push(CustomWallpaper {
                id: id.into(),
                name: id.into(),
                kind: CustomWallpaperKind::Video,
                path: format!("C:\\{id}.mp4"),
                description: String::new(),
                video_width: None,
                video_height: None,
                video_fps: None,
                file_size_bytes: None,
            });
        }
        let mut t = WallpaperTuning {
            debanding: true,
            sharpening: 1.8, // clamps to 1.0
            anime_clean_sharp: true,
            still_motion_fx: StillMotionFx::EmbersParallax,
            loop_crossfade: LoopCrossfade::TwoSec,
            ..Default::default()
        };
        t = t.sanitized();
        assert_eq!(t.sharpening, 1.0);
        assert_eq!(t.effective_loop_crossfade_ms(), 2000);
        assert!(t.has_visual_adjustments());
        assert!(t.has_trim_or_smooth_loop());

        cfg.set_tuning_for("wp_a", t);
        cfg.focus_blur = FocusBlurConfig {
            enabled: true,
            blur_strength: 99,
            dim_percent: 99,
        };
        cfg.oled_idle = OledIdleConfig {
            enabled: true,
            timeout_mins: 1, // clamps to 5
            action: OledIdleAction::PureBlack,
        };
        cfg.transition_style = crate::automation::TransitionStyle::BlurDissolve;
        cfg.playlists.push(NamedPlaylist {
            id: "chill".into(),
            name: "Chill Night".into(),
            wallpaper_ids: vec!["wp_a".into(), "wp_b".into(), "wp_c".into()],
        });
        cfg.active_playlist_id = Some("chill".into());
        cfg.playlist_interval_mins = 1440; // Daily
        cfg.playlist_shuffle = true;
        cfg.playlist_on_startup = true;
        cfg.custom_catalog_urls = vec![
            CustomCatalogSource {
                name: "Good".into(),
                url: "https://example.org/catalog.json".into(),
                enabled: true,
            },
            CustomCatalogSource {
                name: "SSRF".into(),
                url: "http://127.0.0.1/catalog.json".into(),
                enabled: true,
            },
        ];

        assert!(cfg.sanitize_and_migrate());
        assert_eq!(cfg.focus_blur.blur_strength, 10);
        assert_eq!(cfg.focus_blur.dim_percent, 60);
        assert_eq!(cfg.oled_idle.timeout_mins, 5);
        assert_eq!(cfg.custom_catalog_urls.len(), 1);
        assert_eq!(cfg.custom_catalog_urls[0].url, "https://example.org/catalog.json");

        // Named playlist + shuffle never repeats the active wallpaper
        cfg.active_wallpaper = "wp_a".into();
        let t0 = Instant::now();
        let mut cycler = PlaylistCycler::with_start(t0);
        let picked = cycler
            .next_due_at(&cfg, false, t0 + Duration::from_secs(1440 * 60))
            .expect("daily playlist due");
        assert!(picked == "wp_b" || picked == "wp_c");
        assert_ne!(picked, "wp_a");

        // Deleting a wallpaper prunes it from named playlists too
        cfg.prune_wallpaper_metadata("wp_b");
        assert_eq!(cfg.playlists[0].wallpaper_ids, vec!["wp_a", "wp_c"]);

        // Full TOML round-trip preserves all v1.3.0 fields
        let text = toml::to_string_pretty(&cfg).unwrap();
        let loaded: AppConfig = toml::from_str(&text).unwrap();
        assert_eq!(loaded.focus_blur, cfg.focus_blur);
        assert_eq!(loaded.oled_idle, cfg.oled_idle);
        assert_eq!(loaded.transition_style, cfg.transition_style);
        assert_eq!(loaded.playlists, cfg.playlists);
        assert_eq!(loaded.active_playlist_id, Some("chill".into()));
        assert!(loaded.playlist_shuffle && loaded.playlist_on_startup);
        assert_eq!(loaded.custom_catalog_urls, cfg.custom_catalog_urls);
        assert_eq!(loaded.effective_tuning_for("wp_a"), t);

        // sanitize_and_migrate fixes sharpening NaN and migrates legacy smooth_loop -> loop_crossfade
        let mut legacy_loop = AppConfig::default();
        legacy_loop.wallpaper_overrides.insert(
            "wp_a".into(),
            WallpaperTuning {
                sharpening: f32::NAN,
                smooth_loop: true,
                loop_crossfade: LoopCrossfade::Off,
                ..Default::default()
            },
        );
        assert!(legacy_loop.sanitize_and_migrate());
        let fixed = legacy_loop.wallpaper_overrides.get("wp_a").unwrap();
        assert_eq!(fixed.sharpening, 0.0);
        assert_eq!(fixed.loop_crossfade, LoopCrossfade::HalfSec);
        assert!(fixed.smooth_loop);
    }
}
