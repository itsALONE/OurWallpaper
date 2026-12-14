use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_WALLPAPER_ID: &str = "aurora_veil";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorLayout {
    /// One spanning canvas across the entire virtual desktop.
    SpanAll,
    /// Independent wallpaper surface per monitor.
    PerMonitor,
}

impl Default for MonitorLayout {
    fn default() -> Self {
        Self::PerMonitor
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseMode {
    Fullscreen,
    Maximized,
    AlwaysRun,
}

impl Default for PauseMode {
    fn default() -> Self {
        Self::Fullscreen
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoScaling {
    Fill,
    Fit,
    Stretch,
}

impl Default for VideoScaling {
    fn default() -> Self {
        Self::Fill
    }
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomWallpaperKind {
    Video,
    YouTubeVideo,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomWallpaper {
    pub id: String,
    pub name: String,
    pub kind: CustomWallpaperKind,
    /// Path on disk to the video file.
    pub path: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub active_wallpaper: String,
    pub monitor_layout: MonitorLayout,
    /// Optional per-monitor overrides keyed by Windows monitor device name (e.g. `\\.\DISPLAY1`).
    pub per_monitor_wallpapers: HashMap<String, String>,
    /// Target FPS cap (0 = Unlimited).
    pub fps_cap: u32,
    pub pause_mode: PauseMode,
    pub mouse_reactive: bool,
    pub video_scaling: VideoScaling,
    /// Optional custom download/storage directory for YouTube wallpapers.
    pub wallpapers_dir: Option<String>,
    pub custom_wallpapers: Vec<CustomWallpaper>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            active_wallpaper: DEFAULT_WALLPAPER_ID.to_string(),
            monitor_layout: MonitorLayout::PerMonitor,
            per_monitor_wallpapers: HashMap::new(),
            fps_cap: 60,
            pause_mode: PauseMode::Fullscreen,
            mouse_reactive: true,
            video_scaling: VideoScaling::Fill,
            wallpapers_dir: None,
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

impl AppConfig {
    pub fn load() -> Self {
        let path = config_file_path();
        if !path.exists() {
            let cfg = Self::default();
            let _ = cfg.save();
            return cfg;
        }
        match std::fs::read_to_string(&path) {
            Ok(text) => match toml::from_str::<Self>(&text) {
                Ok(cfg) => cfg,
                Err(err) => {
                    log::warn!("Failed to parse {}: {err}; using defaults", path.display());
                    Self::default()
                }
            },
            Err(err) => {
                log::warn!("Failed to read {}: {err}; using defaults", path.display());
                Self::default()
            }
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = config_file_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let body = toml::to_string_pretty(self).context("serializing config.toml")?;
        std::fs::write(&path, body).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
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
    ///   (resetting `active_wallpaper` to `aurora_veil` if the active video was deleted).
    /// - Automatically registers any untracked `.mp4` / `.webm` / `.mkv` / `.mov` files
    ///   present in `resolved_wallpapers_dir()`, newest first.
    ///
    /// Returns `true` if `custom_wallpapers` or active selections changed.
    pub fn sync_wallpapers_folder(&mut self) -> bool {
        let dir = self.resolved_wallpapers_dir();
        self.sync_wallpapers_folder_in(&dir)
    }

    pub fn sync_wallpapers_folder_in(&mut self, dir: &Path) -> bool {
        let mut changed = false;

        // 1. Prune entries whose video file no longer exists on disk.
        let mut removed_ids: HashSet<String> = HashSet::new();
        self.custom_wallpapers.retain(|cw| {
            let exists = Path::new(&cw.path).is_file();
            if !exists {
                removed_ids.insert(cw.id.clone());
                changed = true;
            }
            exists
        });

        if !removed_ids.is_empty() {
            self.per_monitor_wallpapers
                .retain(|_, v| !removed_ids.contains(v));
            if removed_ids.contains(&self.active_wallpaper) {
                self.active_wallpaper = DEFAULT_WALLPAPER_ID.to_string();
            }
        }

        // 2. Scan `dir` for any untracked video files (.mp4, .webm, .mkv, .mov).
        if let Ok(entries) = std::fs::read_dir(dir) {
            let known_paths: HashSet<String> = self
                .custom_wallpapers
                .iter()
                .map(|cw| normalize_path_key(&cw.path))
                .collect();

            let mut discovered: Vec<(SystemTime, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if !is_supported_video_file(&path) {
                    continue;
                }
                let key = normalize_path_key(&path.to_string_lossy());
                if known_paths.contains(&key) {
                    continue;
                }
                let modified = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                discovered.push((modified, path));
            }

            if !discovered.is_empty() {
                // Newest first so freshly added/dropped videos appear at top-left of My Wallpapers.
                discovered.sort_by(|a, b| b.0.cmp(&a.0));
                let mut new_entries = Vec::with_capacity(discovered.len() + self.custom_wallpapers.len());
                for (_, path) in discovered {
                    let path_str = path.to_string_lossy().to_string();
                    new_entries.push(CustomWallpaper {
                        id: deterministic_file_wallpaper_id(&path_str),
                        name: friendly_name_from_path(&path),
                        kind: CustomWallpaperKind::Video,
                        path: path_str,
                        description: "Synced from Wallpapers folder".to_string(),
                    });
                }
                new_entries.append(&mut self.custom_wallpapers);
                self.custom_wallpapers = new_entries;
                changed = true;
            }
        }

        changed
    }
}

pub fn normalize_path_key(path: &str) -> String {
    path.trim().replace('/', "\\").to_ascii_lowercase()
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
    let raw = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Video Wallpaper");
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
        "Video Wallpaper".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_toml_roundtrip() {
        let mut cfg = AppConfig::default();
        cfg.fps_cap = 120;
        cfg.pause_mode = PauseMode::Maximized;
        cfg.video_scaling = VideoScaling::Fit;
        cfg.wallpapers_dir = Some(r"D:\Wallpapers".to_string());
        cfg.per_monitor_wallpapers
            .insert(r"\\.\DISPLAY1".to_string(), "cyber_horizon".to_string());
        cfg.custom_wallpapers.push(CustomWallpaper {
            id: "yt_1".to_string(),
            name: "Neon Rain Loop".to_string(),
            kind: CustomWallpaperKind::YouTubeVideo,
            path: r"D:\Wallpapers\neon_rain.mp4".to_string(),
            description: "Downloaded from YouTube".to_string(),
        });

        let encoded = toml::to_string_pretty(&cfg).expect("serialize config");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize config");

        assert_eq!(decoded.fps_cap, 120);
        assert_eq!(decoded.pause_mode, PauseMode::Maximized);
        assert_eq!(decoded.video_scaling, VideoScaling::Fit);
        assert_eq!(
            decoded.resolved_wallpapers_dir(),
            PathBuf::from(r"D:\Wallpapers")
        );
        assert_eq!(
            decoded.wallpaper_for_monitor(r"\\.\DISPLAY1"),
            "cyber_horizon"
        );
        assert_eq!(decoded.custom_wallpapers.len(), 1);
        assert_eq!(decoded.custom_wallpapers[0].id, "yt_1");
    }

    #[test]
    fn folder_sync_registers_new_videos_and_prunes_deleted_files() {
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

        let mut cfg = AppConfig::default();
        assert!(cfg.sync_wallpapers_folder_in(&tmp));
        assert_eq!(cfg.custom_wallpapers.len(), 1);
        assert_eq!(cfg.custom_wallpapers[0].name, "Neon City");
        let synced_id = cfg.custom_wallpapers[0].id.clone();

        // Second sync with no changes returns false.
        assert!(!cfg.sync_wallpapers_folder_in(&tmp));

        // Simulate making it active, then deleting the file on disk -> auto-pruned & reset to aurora_veil.
        cfg.active_wallpaper = synced_id;
        std::fs::remove_file(&vid_a).unwrap();
        assert!(cfg.sync_wallpapers_folder_in(&tmp));
        assert!(cfg.custom_wallpapers.is_empty());
        assert_eq!(cfg.active_wallpaper, DEFAULT_WALLPAPER_ID);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
