use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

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
}
