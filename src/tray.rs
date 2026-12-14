use crate::config::CustomWallpaper;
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
    SelectWallpaper(String),
    ToggleStartWithWindows(bool),
    Exit,
}

/// Generate a crisp RGBA OurWallpaper prism/aurora emblem programmatically
/// so the binary never depends on external `.ico` or `.png` files on disk.
pub fn generate_app_icon_rgba(size: u32) -> Vec<u8> {
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    let s = size as f32;

    for y in 0..size {
        for x in 0..size {
            let u = (x as f32 + 0.5) / s;
            let v = (y as f32 + 0.5) / s;
            let cx = (u - 0.5) * 2.0;
            let cy = (v - 0.5) * 2.0;

            // Smooth rounded-square obsidian badge SDF
            let qx = cx.abs() - 0.68;
            let qy = cy.abs() - 0.68;
            let sdf = (qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0)) - 0.24;
            let alpha = ((-sdf * s * 0.45) + 0.5).clamp(0.0, 1.0);

            if alpha <= 0.001 {
                continue;
            }

            // Deep obsidian slate interior
            let mut r = 13.0f32;
            let mut g = 17.0f32;
            let mut b = 28.0f32;

            // Luminous cyan-to-violet flowing aurora ribbon across the center
            let wave = (cx * 2.6).sin() * 0.22 - cy * 0.85;
            let ribbon = (-wave * wave * 18.0).exp();
            let glow = (-wave * wave * 4.5).exp() * 0.45;

            let t = ((cx + 1.0) * 0.5).clamp(0.0, 1.0);
            let ar = 22.0 * (1.0 - t) + 158.0 * t;
            let ag = 232.0 * (1.0 - t) + 64.0 * t;
            let ab = 205.0 * (1.0 - t) + 250.0 * t;

            let intensity = (ribbon * 1.05 + glow).clamp(0.0, 1.15);
            r = (r + ar * intensity).min(255.0);
            g = (g + ag * intensity).min(255.0);
            b = (b + ab * intensity).min(255.0);

            // Subtle luminous top border rim
            if sdf > -0.10 && sdf < 0.02 {
                let rim = (1.0 - (sdf + 0.04).abs() * 14.0).clamp(0.0, 1.0) * 0.55;
                r = (r + 80.0 * rim).min(255.0);
                g = (g + 205.0 * rim).min(255.0);
                b = (b + 245.0 * rim).min(255.0);
            }

            let idx = ((y * size + x) * 4) as usize;
            rgba[idx] = r as u8;
            rgba[idx + 1] = g as u8;
            rgba[idx + 2] = b as u8;
            rgba[idx + 3] = (alpha * 255.0) as u8;
        }
    }

    rgba
}

pub struct SystemTray {
    _tray: TrayIcon,
    id_open: MenuId,
    id_pause: MenuId,
    id_next: MenuId,
    id_startup: MenuId,
    id_exit: MenuId,
    item_pause: MenuItem,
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
        let icon_rgba = generate_app_icon_rgba(32);
        let icon = Icon::from_rgba(icon_rgba, 32, 32).context("Failed to create tray icon")?;

        let item_open = MenuItem::new("Open OurWallpaper", true, None);
        let item_pause = MenuItem::new("Pause Wallpaper", true, None);
        let item_next = MenuItem::new("Next Wallpaper", true, None);
        let switch_submenu = Submenu::new("Switch Wallpaper", true);
        let item_startup = CheckMenuItem::new("Start with Windows", true, start_with_windows, None);
        let item_exit = MenuItem::new("Exit", true, None);

        let menu = Menu::new();
        menu.append(&item_open)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&switch_submenu)?;
        menu.append(&item_next)?;
        menu.append(&item_pause)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&item_startup)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&item_exit)?;

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("OurWallpaper — Live Wallpaper Engine")
            .with_icon(icon)
            .build()
            .context("Failed to initialize Windows system tray icon")?;

        let mut this = Self {
            _tray: tray,
            id_open: item_open.id().clone(),
            id_pause: item_pause.id().clone(),
            id_next: item_next.id().clone(),
            id_startup: item_startup.id().clone(),
            id_exit: item_exit.id().clone(),
            item_pause,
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
        let desired_entries: Vec<(String, String)> = custom_wallpapers
            .iter()
            .map(|c| (c.id.clone(), c.name.clone()))
            .collect();

        if desired_entries != self.cached_entries || self.wp_id_to_item.is_empty() {
            // Clear existing submenu items before repopulating
            while self.switch_submenu.remove_at(0).is_some() {}
            self.wp_menu_to_id.clear();
            self.wp_id_to_item.clear();

            // 1. User videos first (matching Library tab order)
            if !custom_wallpapers.is_empty() {
                for cw in custom_wallpapers.iter().take(20) {
                    let label = truncate_menu_label(&cw.name, 40);
                    let item = CheckMenuItem::new(label, true, cw.id == active_id, None);
                    if self.switch_submenu.append(&item).is_ok() {
                        self.wp_menu_to_id.insert(item.id().clone(), cw.id.clone());
                        self.wp_id_to_item.insert(cw.id.clone(), item);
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

    pub fn set_paused_label(&self, paused: bool) {
        self.item_pause
            .set_text(if paused { "Resume Wallpaper" } else { "Pause Wallpaper" });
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

    pub fn poll_actions(&self) -> Vec<TrayAction> {
        let mut actions = Vec::new();

        while let Ok(event) = MenuEvent::receiver().try_recv() {
            if event.id == self.id_open {
                actions.push(TrayAction::OpenUi);
            } else if event.id == self.id_pause {
                actions.push(TrayAction::TogglePause);
            } else if event.id == self.id_next {
                actions.push(TrayAction::NextWallpaper);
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

        let mut queued_open = actions.contains(&TrayAction::OpenUi);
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
