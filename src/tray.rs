use crate::config::{CustomWallpaper, PauseMode};
use crate::engine::shaders::BUILTIN_SHADERS;
use anyhow::{Context, Result};
use std::collections::HashMap;
use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayAction {
    OpenUi,
    TogglePause,
    NextWallpaper,
    ToggleWidgets,
    SelectWallpaper(String),
    SetPauseMode(PauseMode),
    KeepOtherDisplays(bool),
    ToggleStartWithWindows(bool),
    Exit,
}

/// Compact embedded flagship PNG icon tuned for Windows 11 dark & light system trays (32×32).
const EMBEDDED_TRAY_ICON_PNG: &[u8] = include_bytes!("../assets/icon_32.png");
/// Compact embedded flagship PNG icon for Control Panel titlebar/taskbar & Left Sidebar badge (128×128).
const EMBEDDED_APP_ICON_PNG: &[u8] = include_bytes!("../assets/icon_128.png");

fn decode_embedded_icon_png(png_bytes: &[u8], fallback_size: u32) -> (Vec<u8>, u32, u32) {
    if let Ok(img) = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png) {
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        if w > 0 && h > 0 {
            return (rgba.into_raw(), w, h);
        }
    }
    (
        vec![0u8; (fallback_size * fallback_size * 4) as usize],
        fallback_size,
        fallback_size,
    )
}

/// Decode the unified flagship 32×32 RGBA OurWallpaper icon for the Windows System Tray.
pub fn load_tray_icon_rgba() -> (Vec<u8>, u32, u32) {
    decode_embedded_icon_png(EMBEDDED_TRAY_ICON_PNG, 32)
}

/// Decode the unified flagship 128×128 RGBA OurWallpaper icon for the Control Panel titlebar,
/// taskbar, Alt+Tab switcher, and Left Sidebar studio brand mark.
pub fn load_app_icon_rgba() -> (Vec<u8>, u32, u32) {
    decode_embedded_icon_png(EMBEDDED_APP_ICON_PNG, 128)
}

// Show the active item even when it falls outside the first 20 library entries.
fn menu_entries(library: &[CustomWallpaper], active_id: &str) -> Vec<(String, String)> {
    const LIMIT: usize = 20;
    let mut entries: Vec<_> = library.iter().take(LIMIT)
        .map(|item| (item.id.clone(), item.name.clone())).collect();
    if library.len() > LIMIT && !entries.iter().any(|(id, _)| id == active_id)
        && let Some(active) = library[LIMIT..].iter().find(|item| item.id == active_id)
    {
        entries[LIMIT - 1] = (active.id.clone(), active.name.clone());
    }
    entries
}

/// Unticking the active rule turns automatic pausing off.
fn clicked_pause_mode(mode: PauseMode, checked: bool) -> PauseMode {
    if checked { mode } else { PauseMode::AlwaysRun }
}

pub struct SystemTray {
    _tray: TrayIcon,
    id_open: MenuId,
    id_pause: MenuId,
    id_next: MenuId,
    widgets: MenuItem,
    schedule: MenuItem,
    id_startup: MenuId,
    id_exit: MenuId,
    item_pause: MenuItem,
    pause_rules: [(PauseMode, CheckMenuItem); 2],
    keep_others: CheckMenuItem,
    item_startup: CheckMenuItem,
    switch_submenu: Submenu,
    /// Maps submenu `MenuId` -> wallpaper ID for 1-click wallpaper switching from the tray.
    wp_menu_to_id: HashMap<MenuId, String>,
    /// Tracks active submenu `CheckMenuItem`s so checkmarks update cleanly.
    wp_id_to_item: HashMap<String, CheckMenuItem>,
    /// Cached list of `(id, name)` currently in the submenu so we only rebuild when the library changes.
    cached_entries: Vec<(String, String)>,
}

impl SystemTray {
    pub fn new(
        start_with_windows: bool,
        custom_wallpapers: &[CustomWallpaper],
        active_wallpaper_id: &str,
    ) -> Result<Self> {
        let (icon_rgba, iw, ih) = load_tray_icon_rgba();
        let icon = Icon::from_rgba(icon_rgba, iw, ih).context("Failed to create tray icon")?;

        let item_open = MenuItem::new("Open OurWallpaper", true, None);
        let item_next = MenuItem::new("Next Wallpaper", true, None);
        let item_pause = MenuItem::new("Pause Engine", true, None);
        let switch_submenu = Submenu::new("Switch Wallpaper", true);
        let item_startup = CheckMenuItem::new("Start with Windows", true, start_with_windows, None);
        let item_exit = MenuItem::new("Quit", true, None);
        let pause_rules = [PauseMode::Fullscreen, PauseMode::Maximized]
            .map(|mode| (mode, CheckMenuItem::new(mode.label(), true, false, None)));
        let keep_others = CheckMenuItem::new("Keep other displays playing", true, false, None);

        let menu = Menu::new();
        menu.append(&item_open)?;
        menu.append(&PredefinedMenuItem::separator())?;
        let schedule = MenuItem::new("Day / Night · Off", false, None);
        let widgets = MenuItem::new("Hide Widgets", true, None);
        menu.append(&schedule)?;
        menu.append(&item_next)?;
        menu.append(&widgets)?;
        menu.append(&item_pause)?;
        menu.append(&switch_submenu)?;
        menu.append(&PredefinedMenuItem::separator())?;
        for (_, item) in &pause_rules {
            menu.append(item)?;
        }
        menu.append(&keep_others)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&item_startup)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&item_exit)?;

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("OurWallpaper — Live Wallpaper Engine")
            .with_icon(icon)
            .build()
            .context("Failed to initialize Windows system tray icon")?;

        let mut this = Self {
            _tray: tray,
            id_open: item_open.id().clone(),
            id_pause: item_pause.id().clone(),
            id_next: item_next.id().clone(),
            widgets,
            schedule,
            id_startup: item_startup.id().clone(),
            id_exit: item_exit.id().clone(),
            item_pause,
            pause_rules,
            keep_others,
            item_startup,
            switch_submenu,
            wp_menu_to_id: HashMap::new(),
            wp_id_to_item: HashMap::new(),
            cached_entries: Vec::new(),
        };
        this.sync_wallpapers(custom_wallpapers, active_wallpaper_id);
        Ok(this)
    }

    /// Synchronize the `Switch Wallpaper` submenu items (user videos + built-in shaders)
    /// and update the active checkmark cleanly.
    pub fn sync_wallpapers(&mut self, custom_wallpapers: &[CustomWallpaper], active_id: &str) {
        let desired_entries = menu_entries(custom_wallpapers, active_id);

        if desired_entries != self.cached_entries || self.wp_id_to_item.is_empty() {
            // Clear existing submenu items before repopulating
            while self.switch_submenu.remove_at(0).is_some() {}
            self.wp_menu_to_id.clear();
            self.wp_id_to_item.clear();

            // 1. User videos first (matching Library tab order)
            if !custom_wallpapers.is_empty() {
                for (id, name) in &desired_entries {
                    let label = escape_win32_menu_label(&truncate_menu_label(name, 40));
                    let item = CheckMenuItem::new(label, true, id == active_id, None);
                    if self.switch_submenu.append(&item).is_ok() {
                        self.wp_menu_to_id.insert(item.id().clone(), id.clone());
                        self.wp_id_to_item.insert(id.clone(), item);
                    }
                }
                let _ = self
                    .switch_submenu
                    .append(&PredefinedMenuItem::separator());
            }

            // 2. Built-in fallback shader (`Starfield Nebula`)
            for sh in BUILTIN_SHADERS {
                let item = CheckMenuItem::new(sh.name, true, sh.id == active_id, None);
                if self.switch_submenu.append(&item).is_ok() {
                    self.wp_menu_to_id
                        .insert(item.id().clone(), sh.id.to_string());
                    self.wp_id_to_item.insert(sh.id.to_string(), item);
                }
            }

            self.cached_entries = desired_entries;
        } else {
            self.set_active_wallpaper(active_id);
        }
    }

    pub fn set_active_wallpaper(&self, active_id: &str) {
        for (id, item) in &self.wp_id_to_item {
            item.set_checked(id == active_id);
        }
    }

    pub fn set_widgets(&self, hidden: bool, status: &str) {
        self.widgets.set_text(if hidden { "Show Widgets" } else { "Hide Widgets" });
        self.schedule.set_text(status);
    }

    pub fn set_pause_rules(&self, mode: PauseMode, keep_others: bool) {
        for (rule, item) in &self.pause_rules {
            item.set_checked(*rule == mode);
        }
        self.keep_others.set_checked(keep_others);
        self.keep_others.set_enabled(mode != PauseMode::AlwaysRun);
    }

    pub fn set_paused_label(&self, paused: bool) {
        self.item_pause
            .set_text(if paused { "Resume Engine" } else { "Pause Engine" });
    }

    /// Keep the System Tray hover tooltip synced with active wallpaper name and pause state.
    pub fn set_status_tooltip(&self, active_name: &str, paused: bool, pause_reason: &str) {
        let tip = if paused {
            if pause_reason.is_empty() {
                "OurWallpaper — Paused".to_string()
            } else {
                format!("OurWallpaper — Paused ({})", truncate_menu_label(pause_reason, 48))
            }
        } else {
            format!("OurWallpaper — {}", truncate_menu_label(active_name, 52))
        };
        let _ = self._tray.set_tooltip(Some(tip));
    }

    pub fn set_startup_checked(&self, checked: bool) {
        self.item_startup.set_checked(checked);
    }

    /// Hide the Windows notification icon explicitly right before dropping so Explorer
    /// never leaves a stale ghost tray icon after daemon shutdown.
    pub fn hide_before_exit(&self) {
        let _ = self._tray.set_visible(false);
    }

    pub fn poll_actions(&self) -> Vec<TrayAction> {
        let mut actions = Vec::new();

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.id_open {
                actions.push(TrayAction::OpenUi);
            } else if event.id == self.id_pause {
                actions.push(TrayAction::TogglePause);
            } else if event.id == *self.widgets.id() {
                actions.push(TrayAction::ToggleWidgets);
            } else if event.id == self.id_next {
                actions.push(TrayAction::NextWallpaper);
            } else if let Some((mode, item)) =
                self.pause_rules.iter().find(|(_, item)| event.id == *item.id())
            {
                actions.push(TrayAction::SetPauseMode(clicked_pause_mode(*mode, item.is_checked())));
            } else if event.id == *self.keep_others.id() {
                actions.push(TrayAction::KeepOtherDisplays(self.keep_others.is_checked()));
            } else if event.id == self.id_startup {
                actions.push(TrayAction::ToggleStartWithWindows(
                    self.item_startup.is_checked(),
                ));
            } else if event.id == self.id_exit {
                actions.push(TrayAction::Exit);
            } else if let Some(wp_id) = self.wp_menu_to_id.get(&event.id) {
                actions.push(TrayAction::SelectWallpaper(wp_id.clone()));
            }
        }

        let mut queued_open =
            actions.contains(&TrayAction::OpenUi) || actions.contains(&TrayAction::Exit);
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                if !queued_open {
                    actions.push(TrayAction::OpenUi);
                    queued_open = true;
                }
            } else if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = event
                && !queued_open
            {
                actions.push(TrayAction::OpenUi);
                queued_open = true;
            }
        }

        actions
    }
}

/// Win32 `MF_STRING` menu items treat a single `&` as a mnemonic underline prefix;
/// escape `&` as `&&` so titles like `"Lofi & Rain"` render literally.
fn escape_win32_menu_label(label: &str) -> String {
    if label.contains('&') {
        label.replace('&', "&&")
    } else {
        label.to_string()
    }
}

fn truncate_menu_label(name: &str, max_chars: usize) -> String {
    let trimmed = name.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_string()
    } else {
        let prefix: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{prefix}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_brand_icons_and_ico_resource_are_valid_and_crisp() {
        let (tray_rgba, tw, th) = load_tray_icon_rgba();
        assert_eq!(tw, 32);
        assert_eq!(th, 32);
        assert_eq!(tray_rgba.len(), (tw * th * 4) as usize);
        // Transparent rounded corners & opaque luminous center play prism
        assert_eq!(tray_rgba[3], 0, "Top-left squircle corner must be transparent");
        let center_idx = ((th / 2) * tw + (tw / 2)) as usize * 4;
        assert!(tray_rgba[center_idx + 3] >= 250, "Center emblem pixel must be opaque");

        let (app_rgba, aw, ah) = load_app_icon_rgba();
        assert_eq!(aw, 128);
        assert_eq!(ah, 128);
        assert_eq!(app_rgba.len(), (aw * ah * 4) as usize);
        assert_eq!(app_rgba[3], 0, "Top-left 128px squircle corner must be transparent");
        let app_center = ((ah / 2) * aw + (aw / 2)) as usize * 4;
        assert!(app_rgba[app_center + 3] >= 250, "128px center emblem pixel must be opaque");

        // Verify multi-resolution Windows ICO resource exists on disk with valid ICONDIR header
        let ico_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icon.ico");
        let ico_bytes = std::fs::read(&ico_path).expect("assets/icon.ico must exist");
        assert!(ico_bytes.len() > 1024, "assets/icon.ico must not be empty");
        assert_eq!(u16::from_le_bytes([ico_bytes[0], ico_bytes[1]]), 0);
        assert_eq!(u16::from_le_bytes([ico_bytes[2], ico_bytes[3]]), 1); // type = ICO
        let entry_count = u16::from_le_bytes([ico_bytes[4], ico_bytes[5]]);
        assert_eq!(entry_count, 7, "Expected 7 resolutions (16..256) in assets/icon.ico");
    }

    #[test]
    fn tray_includes_the_active_wallpaper_beyond_the_first_twenty() {
        let library: Vec<_> = (0..35).map(|n| CustomWallpaper {
            id: n.to_string(), name: format!("Video {n}"), path: String::new(),
            kind: crate::config::CustomWallpaperKind::Video, description: String::new(),
            video_width: None, video_height: None, video_fps: None, file_size_bytes: None,
        }).collect();
        let items = menu_entries(&library, "34");
        assert_eq!(items.len(), 20);
        assert_eq!(items[19].0, "34");
        assert_eq!(menu_entries(&library, "3")[19].0, "19");
        assert_eq!(menu_entries(&library, "builtin")[19].0, "19");
    }

    #[test]
    fn unticking_a_pause_rule_turns_auto_pause_off() {
        for mode in [PauseMode::Fullscreen, PauseMode::Maximized] {
            assert_eq!(clicked_pause_mode(mode, true), mode);
            assert_eq!(clicked_pause_mode(mode, false), PauseMode::AlwaysRun);
        }
    }

    #[test]
    fn win32_tray_menu_labels_escape_ampersands_literally() {
        assert_eq!(escape_win32_menu_label("Lofi & Rain"), "Lofi && Rain");
        assert_eq!(escape_win32_menu_label("A & B & C"), "A && B && C");
        assert_eq!(escape_win32_menu_label("Starfield Nebula"), "Starfield Nebula");
    }
}
