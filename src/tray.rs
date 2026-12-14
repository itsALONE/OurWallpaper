use anyhow::{Context, Result};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenUi,
    TogglePause,
    NextWallpaper,
    ToggleStartWithWindows(bool),
    Exit,
}

/// Generate a crisp 32x32 RGBA LumenWall prism/aurora emblem programmatically
/// so the binary never depends on external `.ico` or `.png` files on disk.
pub fn generate_lumenwall_icon_rgba(size: u32) -> Vec<u8> {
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
}

impl SystemTray {
    pub fn new(start_with_windows: bool) -> Result<Self> {
        let icon_rgba = generate_lumenwall_icon_rgba(32);
        let icon = Icon::from_rgba(icon_rgba, 32, 32).context("Failed to create tray icon")?;

        let item_open = MenuItem::new("Open LumenWall", true, None);
        let item_pause = MenuItem::new("Pause Wallpaper", true, None);
        let item_next = MenuItem::new("Next Wallpaper", true, None);
        let item_startup = CheckMenuItem::new("Start with Windows", true, start_with_windows, None);
        let item_exit = MenuItem::new("Exit", true, None);

        let menu = Menu::new();
        menu.append(&item_open)?;
        menu.append(&item_pause)?;
        menu.append(&item_next)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&item_startup)?;
        menu.append(&PredefinedMenuItem::separator())?;
        menu.append(&item_exit)?;

        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("LumenWall — Live Wallpaper Engine")
            .with_icon(icon)
            .build()
            .context("Failed to initialize Windows system tray icon")?;

        Ok(Self {
            _tray: tray,
            id_open: item_open.id().clone(),
            id_pause: item_pause.id().clone(),
            id_next: item_next.id().clone(),
            id_startup: item_startup.id().clone(),
            id_exit: item_exit.id().clone(),
            item_pause,
            item_startup,
        })
    }

    pub fn set_paused_label(&self, paused: bool) {
        self.item_pause
            .set_text(if paused { "Resume Wallpaper" } else { "Pause Wallpaper" });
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
            }
        }

        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                actions.push(TrayAction::OpenUi);
            } else if let TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } = event
            {
                actions.push(TrayAction::OpenUi);
            }
        }

        actions
    }
}
