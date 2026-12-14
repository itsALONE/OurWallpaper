use crate::config::{AppConfig, CustomWallpaper, CustomWallpaperKind, MonitorLayout, PauseMode, VideoScaling};
use crate::engine::shaders::{BUILTIN_SHADERS, BuiltinShader};
use crate::engine::thumbnail::{
    THUMB_HEIGHT, THUMB_WIDTH, extract_video_thumbnail_rgba, render_builtin_shader_thumbnails,
    render_builtin_shader_thumbnails_headless,
};
use crate::engine::youtube::{DownloadUpdate, download_youtube_wallpaper};
use crate::ipc::{DaemonTelemetry, EngineRunState, IpcRequest, IpcResponse, send_request};
use crate::tray::generate_app_icon_rgba;
use anyhow::Result;
use eframe::egui::{
    self, Align, Color32, ColorImage, CornerRadius, FontId, Frame, IconData, Layout, Margin,
    RichText, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions, Vec2, ViewportBuilder,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const BG_CANVAS: Color32 = Color32::from_rgb(10, 12, 19);
const BG_HEADER: Color32 = Color32::from_rgb(14, 17, 27);
const BG_CARD: Color32 = Color32::from_rgb(19, 23, 36);
const BG_CARD_ACTIVE: Color32 = Color32::from_rgb(24, 31, 49);
const BORDER_SUBTLE: Color32 = Color32::from_rgb(38, 46, 68);
const ACCENT_CYAN: Color32 = Color32::from_rgb(34, 211, 238);
const ACCENT_VIOLET: Color32 = Color32::from_rgb(139, 92, 246);
const ACCENT_EMERALD: Color32 = Color32::from_rgb(16, 185, 129);
const ACCENT_AMBER: Color32 = Color32::from_rgb(245, 158, 11);
const ACCENT_ROSE: Color32 = Color32::from_rgb(244, 63, 94);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(236, 240, 249);
const TEXT_MUTED: Color32 = Color32::from_rgb(142, 154, 180);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Library,
    AddWallpaper,
    Performance,
}

pub fn run_control_panel() -> Result<()> {
    let icon_rgba = generate_app_icon_rgba(64);
    let icon = IconData {
        rgba: icon_rgba,
        width: 64,
        height: 64,
    };

    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("OurWallpaper Control Panel")
            .with_inner_size([960.0, 640.0])
            .with_min_inner_size([780.0, 520.0])
            .with_icon(Arc::new(icon)),
        ..Default::default()
    };

    eframe::run_native(
        "OurWallpaper Control Panel",
        options,
        Box::new(|cc| {
            apply_obsidian_theme(&cc.egui_ctx);
            Ok(Box::new(ControlPanelApp::new(cc)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe UI error: {e}"))
}

fn apply_obsidian_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = BG_CANVAS;
    visuals.panel_fill = BG_CANVAS;
    visuals.faint_bg_color = BG_CARD;
    visuals.extreme_bg_color = Color32::from_rgb(8, 10, 16);

    visuals.widgets.noninteractive.bg_fill = BG_CARD;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = Color32::from_rgb(26, 32, 50);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(35, 44, 68);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT_CYAN);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = Color32::from_rgb(24, 58, 78);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.bg_stroke = Stroke::new(1.5, ACCENT_CYAN);
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    visuals.selection.bg_fill = Color32::from_rgba_unmultiplied(34, 211, 238, 48);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT_CYAN);

    ctx.set_visuals(visuals);
}

struct ControlPanelApp {
    tab: ActiveTab,
    telemetry: Option<DaemonTelemetry>,
    local_config: AppConfig,
    daemon_connected: bool,
    last_poll: Instant,
    selected_monitor: Option<String>,
    toast: Option<(String, bool)>,

    // Real GPU shader & first-frame video thumbnails (240x135)
    thumbnails: HashMap<String, TextureHandle>,
    video_thumb_in_flight: HashSet<String>,
    video_thumb_rx: Receiver<(String, Option<Vec<u8>>)>,
    video_thumb_tx: mpsc::Sender<(String, Option<Vec<u8>>)>,

    // YouTube URL downloader state
    youtube_url_input: String,
    yt_downloading: bool,
    yt_status_text: Option<(String, bool)>,
    yt_progress: Option<f32>,
    yt_rx: Option<Receiver<DownloadUpdate>>,

    // Performance tab state
    new_blocklist_entry: String,
}

impl ControlPanelApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut thumbnails = HashMap::new();

        // Render genuine offscreen 240x135 GPU snapshots of all 5 built-in shaders once on open.
        let rendered = if let Some(ref rs) = cc.wgpu_render_state {
            render_builtin_shader_thumbnails(&rs.device, &rs.queue)
        } else {
            render_builtin_shader_thumbnails_headless()
        };

        match rendered {
            Ok(map) => {
                for (id, rgba) in map {
                    let img = ColorImage::from_rgba_unmultiplied(
                        [THUMB_WIDTH as usize, THUMB_HEIGHT as usize],
                        &rgba,
                    );
                    let handle = cc.egui_ctx.load_texture(
                        format!("shader_thumb_{id}"),
                        img,
                        TextureOptions::LINEAR,
                    );
                    thumbnails.insert(id, handle);
                }
            }
            Err(err) => {
                log::warn!("Offscreen GPU shader thumbnails unavailable: {err}");
            }
        }

        let (video_thumb_tx, video_thumb_rx) = mpsc::channel();

        let mut app = Self {
            tab: ActiveTab::Library,
            telemetry: None,
            local_config: AppConfig::load(),
            daemon_connected: false,
            last_poll: Instant::now() - Duration::from_secs(5),
            selected_monitor: None,
            toast: None,
            thumbnails,
            video_thumb_in_flight: HashSet::new(),
            video_thumb_rx,
            video_thumb_tx,
            youtube_url_input: String::new(),
            yt_downloading: false,
            yt_status_text: None,
            yt_progress: None,
            yt_rx: None,
            new_blocklist_entry: String::new(),
        };
        app.refresh_status();
        app.queue_missing_video_thumbnails();
        app
    }

    fn refresh_status(&mut self) {
        self.last_poll = Instant::now();
        match send_request(IpcRequest::GetStatus) {
            Ok(IpcResponse::Status { telemetry }) => {
                self.local_config = telemetry.config.clone();
                self.telemetry = Some(*telemetry);
                self.daemon_connected = true;
                self.queue_missing_video_thumbnails();
            }
            Ok(_) => {
                self.daemon_connected = true;
            }
            Err(_) => {
                self.daemon_connected = false;
            }
        }
    }

    fn queue_missing_video_thumbnails(&mut self) {
        for cw in &self.local_config.custom_wallpapers {
            if self.thumbnails.contains_key(&cw.id) || self.video_thumb_in_flight.contains(&cw.id) {
                continue;
            }
            self.video_thumb_in_flight.insert(cw.id.clone());
            let id = cw.id.clone();
            let path = cw.path.clone();
            let tx = self.video_thumb_tx.clone();
            std::thread::Builder::new()
                .name("ourwallpaper-thumb".to_string())
                .spawn(move || {
                    let pixels = extract_video_thumbnail_rgba(&path).ok();
                    let _ = tx.send((id, pixels));
                })
                .ok();
        }
    }

    fn poll_video_thumbnails(&mut self, ctx: &egui::Context) {
        while let Ok((id, maybe_rgba)) = self.video_thumb_rx.try_recv() {
            if let Some(rgba) = maybe_rgba {
                let img = ColorImage::from_rgba_unmultiplied(
                    [THUMB_WIDTH as usize, THUMB_HEIGHT as usize],
                    &rgba,
                );
                let handle = ctx.load_texture(
                    format!("video_thumb_{id}"),
                    img,
                    TextureOptions::LINEAR,
                );
                self.thumbnails.insert(id, handle);
            }
        }
    }

    fn poll_youtube_download(&mut self) {
        let mut done = false;
        let mut completed_video = None;

        if let Some(ref rx) = self.yt_rx {
            while let Ok(update) = rx.try_recv() {
                match update {
                    DownloadUpdate::Status(msg) => {
                        self.yt_status_text = Some((msg, false));
                    }
                    DownloadUpdate::Progress { fraction, message } => {
                        self.yt_progress = Some(fraction);
                        self.yt_status_text = Some((message, false));
                    }
                    DownloadUpdate::Completed(video) => {
                        self.yt_progress = Some(1.0);
                        completed_video = Some(video);
                        done = true;
                    }
                    DownloadUpdate::Failed(err) => {
                        self.yt_progress = None;
                        self.yt_status_text = Some((err.clone(), true));
                        self.toast = Some((err, true));
                        done = true;
                    }
                }
            }
        }

        if done {
            self.yt_downloading = false;
            self.yt_rx = None;
        }

        if let Some(video) = completed_video {
            let path_str = video.path.to_string_lossy().to_string();
            match send_request(IpcRequest::ImportVideo {
                name: video.title.clone(),
                path: path_str,
                from_youtube: true,
                apply: true,
            }) {
                Ok(IpcResponse::Imported { message, .. }) => {
                    self.yt_status_text = Some((message.clone(), false));
                    self.toast = Some((message, false));
                    self.youtube_url_input.clear();
                    self.refresh_status();
                    self.tab = ActiveTab::Library;
                }
                Ok(IpcResponse::Error { message }) => {
                    self.yt_status_text = Some((message.clone(), true));
                    self.toast = Some((message, true));
                }
                Err(err) => {
                    // Save into local config even if daemon isn't running yet.
                    let msg = format!(
                        "Downloaded '{}' to wallpapers folder, but daemon was not reachable: {err}",
                        video.title
                    );
                    self.yt_status_text = Some((msg.clone(), true));
                    self.toast = Some((msg, true));
                }
                _ => {}
            }
        }
    }

    fn start_youtube_download(&mut self) {
        if self.yt_downloading {
            return;
        }
        let url = self.youtube_url_input.trim().to_string();
        if url.is_empty() {
            self.yt_status_text = Some((
                "Please paste a YouTube link before downloading.".to_string(),
                true,
            ));
            return;
        }

        let (tx, rx) = mpsc::channel();
        self.yt_downloading = true;
        self.yt_progress = Some(0.0);
        self.yt_status_text = Some(("Starting YouTube wallpaper download...".to_string(), false));
        self.yt_rx = Some(rx);

        std::thread::Builder::new()
            .name("ourwallpaper-ytdlp".to_string())
            .spawn(move || {
                let tx_progress = tx.clone();
                match download_youtube_wallpaper(&url, move |u| {
                    let _ = tx_progress.send(u);
                }) {
                    Ok(video) => {
                        let _ = tx.send(DownloadUpdate::Completed(video));
                    }
                    Err(err) => {
                        let _ = tx.send(DownloadUpdate::Failed(err.to_string()));
                    }
                }
            })
            .ok();
    }

    fn push_config(&mut self) {
        let _ = self.local_config.save();
        match send_request(IpcRequest::UpdateConfig {
            config: self.local_config.clone(),
        }) {
            Ok(IpcResponse::Ok) => {
                self.refresh_status();
            }
            Ok(IpcResponse::Error { message }) => {
                self.toast = Some((message, true));
            }
            Err(err) => {
                self.toast = Some((format!("Daemon not reachable: {err}"), true));
            }
            _ => {}
        }
    }

    fn apply_wallpaper(&mut self, id: &str) {
        match send_request(IpcRequest::SetWallpaper {
            monitor: self.selected_monitor.clone(),
            wallpaper_id: id.to_string(),
        }) {
            Ok(IpcResponse::Ok) => {
                self.toast = Some((format!("Applied wallpaper '{id}'"), false));
                self.refresh_status();
            }
            Ok(IpcResponse::Error { message }) => {
                self.toast = Some((message, true));
            }
            Err(err) => {
                self.toast = Some((format!("Failed to communicate with daemon: {err}"), true));
            }
            _ => {}
        }
    }

    fn render_header(&mut self, ui: &mut egui::Ui) {
        Frame::new()
            .fill(BG_HEADER)
            .inner_margin(Margin::symmetric(18, 12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // Brand mark & clean user-facing subtitle
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("OurWallpaper")
                                    .font(FontId::proportional(20.0))
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                RichText::new("v0.1")
                                    .font(FontId::proportional(11.0))
                                    .color(ACCENT_CYAN),
                            );
                        });
                        if self.daemon_connected {
                            ui.label(
                                RichText::new("Ultra-Light GPU Live Wallpaper Engine")
                                    .font(FontId::proportional(11.5))
                                    .color(TEXT_MUTED),
                            );
                        } else {
                            ui.label(
                                RichText::new(
                                    "Engine offline — launch ourwallpaper.exe to start rendering",
                                )
                                .font(FontId::proportional(11.5))
                                .color(ACCENT_AMBER),
                            );
                        }
                    });

                    let mut need_refresh = false;
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(ref t) = self.telemetry {
                            let is_paused = t.state == EngineRunState::Paused;

                            if ui
                                .button(if is_paused { "Resume" } else { "Pause" })
                                .clicked()
                            {
                                let _ = send_request(IpcRequest::TogglePause);
                                need_refresh = true;
                            }

                            if ui.button("Next").clicked() {
                                let _ = send_request(IpcRequest::NextWallpaper);
                                need_refresh = true;
                            }

                            ui.add_space(6.0);

                            let badge_color = if is_paused {
                                ACCENT_AMBER
                            } else {
                                ACCENT_EMERALD
                            };
                            telemetry_pill(ui, badge_color, t.state.label());
                            telemetry_pill(ui, ACCENT_CYAN, &format!("{:.0} FPS", t.fps));
                            telemetry_pill(ui, ACCENT_VIOLET, &format!("{:.1} MB RAM", t.ram_mb));
                            telemetry_pill(ui, TEXT_MUTED, &format!("VRAM: {}", t.vram_mode));
                        } else {
                            telemetry_pill(ui, ACCENT_ROSE, "Disconnected");
                        }
                    });
                    if need_refresh {
                        self.refresh_status();
                    }
                });

                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    tab_button(ui, &mut self.tab, ActiveTab::Library, "Library");
                    tab_button(ui, &mut self.tab, ActiveTab::AddWallpaper, "Add Wallpaper");
                    tab_button(
                        ui,
                        &mut self.tab,
                        ActiveTab::Performance,
                        "Performance & Rules",
                    );
                });
            });
    }

    fn render_library_tab(&mut self, ui: &mut egui::Ui) {
        // Monitor target & layout toolbar
        ui.horizontal(|ui| {
            ui.label(RichText::new("Display Mode:").color(TEXT_MUTED));
            let mut layout_changed = false;
            if ui
                .selectable_label(
                    self.local_config.monitor_layout == MonitorLayout::PerMonitor,
                    "Per-Monitor",
                )
                .clicked()
            {
                self.local_config.monitor_layout = MonitorLayout::PerMonitor;
                layout_changed = true;
            }
            if ui
                .selectable_label(
                    self.local_config.monitor_layout == MonitorLayout::SpanAll,
                    "Span All Displays",
                )
                .clicked()
            {
                self.local_config.monitor_layout = MonitorLayout::SpanAll;
                self.selected_monitor = None;
                layout_changed = true;
            }
            if layout_changed {
                self.push_config();
            }

            if self.local_config.monitor_layout == MonitorLayout::PerMonitor
                && let Some(ref t) = self.telemetry
                && t.monitors.len() > 1
            {
                ui.separator();
                ui.label(RichText::new("Target Monitor:").color(TEXT_MUTED));
                let current_label = self
                    .selected_monitor
                    .clone()
                    .unwrap_or_else(|| "All Monitors".to_string());
                egui::ComboBox::from_id_salt("monitor_picker")
                    .selected_text(current_label)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.selected_monitor, None, "All Monitors");
                        for m in &t.monitors {
                            let label = format!(
                                "Monitor {} ({}x{}{})",
                                m.index + 1,
                                m.width,
                                m.height,
                                if m.is_primary { ", Primary" } else { "" }
                            );
                            ui.selectable_value(
                                &mut self.selected_monitor,
                                Some(m.device_name.clone()),
                                label,
                            );
                        }
                    });
            }
        });

        ui.add_space(12.0);
        ui.label(
            RichText::new("Built-In Showcase Wallpapers")
                .font(FontId::proportional(15.0))
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(8.0);

        let active_id = self
            .selected_monitor
            .as_deref()
            .and_then(|m| self.local_config.per_monitor_wallpapers.get(m))
            .cloned()
            .unwrap_or_else(|| self.local_config.active_wallpaper.clone());

        // Exact responsive column geometry accounting for scrollbar + card border + spacing
        // so cards never clip off the right edge at 960x640 or any resized width.
        let gap = 12.0;
        let avail_w = (ui.available_width() - 14.0).max(400.0);
        let cols: usize = if avail_w >= 820.0 {
            3
        } else if avail_w >= 520.0 {
            2
        } else {
            1
        };
        let card_outer_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();

        let mut clicked_apply: Option<String> = None;

        for row in BUILTIN_SHADERS.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for shader in row {
                    let is_active = active_id == shader.id;
                    let thumb = self.thumbnails.get(shader.id);
                    if draw_builtin_shader_card(ui, shader, thumb, card_outer_w, is_active) {
                        clicked_apply = Some(shader.id.to_string());
                    }
                }
            });
            ui.add_space(gap);
        }

        // Imported local & YouTube video wallpapers
        if !self.local_config.custom_wallpapers.is_empty() {
            ui.add_space(6.0);
            ui.label(
                RichText::new("Imported Video Wallpapers")
                    .font(FontId::proportional(15.0))
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(8.0);

            let custom_list = self.local_config.custom_wallpapers.clone();
            let mut to_remove: Option<String> = None;

            for row in custom_list.chunks(cols) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for cw in row {
                        let is_active = active_id == cw.id;
                        let thumb = self.thumbnails.get(&cw.id);
                        match draw_video_wallpaper_card(ui, cw, thumb, card_outer_w, is_active) {
                            VideoCardAction::Apply => clicked_apply = Some(cw.id.clone()),
                            VideoCardAction::Remove => to_remove = Some(cw.id.clone()),
                            VideoCardAction::None => {}
                        }
                    }
                });
                ui.add_space(gap);
            }

            if let Some(rm_id) = to_remove {
                self.thumbnails.remove(&rm_id);
                self.video_thumb_in_flight.remove(&rm_id);
                let _ = send_request(IpcRequest::RemoveCustomWallpaper { id: rm_id });
                self.refresh_status();
            }
        }

        if let Some(id) = clicked_apply {
            self.apply_wallpaper(&id);
        }
    }

    fn render_add_wallpaper_tab(&mut self, ui: &mut egui::Ui) {
        // Card 1 (Primary Top Card): Import from YouTube URL
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(20))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 42.0).max(360.0));

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Import from YouTube URL")
                            .font(FontId::proportional(16.0))
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        RichText::new("H.264 MP4 · Hardware Decoded")
                            .font(FontId::proportional(11.0))
                            .color(ACCENT_CYAN),
                    );
                });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Paste any YouTube video link to download and apply it directly as a looping live wallpaper. \
                         Saved automatically to your local library.",
                    )
                    .font(FontId::proportional(12.5))
                    .color(TEXT_MUTED),
                );
                ui.add_space(14.0);

                ui.horizontal(|ui| {
                    let button_w = 152.0;
                    let input_w = (ui.available_width() - button_w - 12.0).max(240.0);

                    let enter_pressed = ui
                        .add_enabled(
                            !self.yt_downloading,
                            egui::TextEdit::singleline(&mut self.youtube_url_input)
                                .hint_text(
                                    "Paste YouTube link (e.g. https://www.youtube.com/watch?v=...)",
                                )
                                .desired_width(input_w)
                                .margin(Margin::symmetric(10, 8)),
                        )
                        .lost_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));

                    let btn = egui::Button::new(
                        RichText::new(if self.yt_downloading {
                            "Downloading..."
                        } else {
                            "Download & Apply"
                        })
                        .strong()
                        .color(Color32::from_rgb(10, 14, 22)),
                    )
                    .fill(if self.yt_downloading {
                        TEXT_MUTED
                    } else {
                        ACCENT_CYAN
                    })
                    .corner_radius(CornerRadius::same(8))
                    .min_size(Vec2::new(button_w, 34.0));

                    if (ui.add_enabled(!self.yt_downloading, btn).clicked() || enter_pressed)
                        && !self.yt_downloading
                    {
                        self.start_youtube_download();
                    }
                });

                if let Some(frac) = self.yt_progress {
                    ui.add_space(12.0);
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .desired_height(8.0)
                            .fill(ACCENT_CYAN)
                            .animate(self.yt_downloading),
                    );
                }

                if let Some((ref status, is_err)) = self.yt_status_text {
                    ui.add_space(10.0);
                    let color = if is_err { ACCENT_ROSE } else { ACCENT_EMERALD };
                    Frame::new()
                        .fill(Color32::from_rgb(13, 16, 26))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, color.linear_multiply(0.7)))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(status).color(color).size(12.0));
                        });
                }
            });

        ui.add_space(16.0);

        // Card 2: Import Local Video File
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(12))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(20))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 42.0).max(360.0));

                ui.label(
                    RichText::new("Import Local Video File")
                        .font(FontId::proportional(16.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "Select any local .mp4, .mkv, .webm, or .mov video file from your PC for smooth, \
                         hardware-accelerated looping wallpaper playback.",
                    )
                    .font(FontId::proportional(12.5))
                    .color(TEXT_MUTED),
                );
                ui.add_space(14.0);

                let pick_btn = egui::Button::new(
                    RichText::new("Browse Video File (.mp4 / .mkv / .webm / .mov)")
                        .strong()
                        .color(TEXT_PRIMARY),
                )
                .min_size(Vec2::new(310.0, 36.0))
                .corner_radius(CornerRadius::same(8));

                if ui.add(pick_btn).clicked()
                    && let Some(path) = rfd::FileDialog::new()
                        .add_filter("Video Files", &["mp4", "mkv", "webm", "mov"])
                        .pick_file()
                {
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("Local Video")
                        .to_string();
                    let path_str = path.to_string_lossy().to_string();
                    match send_request(IpcRequest::ImportVideo {
                        name,
                        path: path_str,
                        from_youtube: false,
                        apply: true,
                    }) {
                        Ok(IpcResponse::Imported { message, .. }) => {
                            self.toast = Some((message, false));
                            self.refresh_status();
                            self.tab = ActiveTab::Library;
                        }
                        Ok(IpcResponse::Error { message }) => {
                            self.toast = Some((message, true));
                        }
                        Err(e) => {
                            self.toast = Some((format!("Engine not reachable: {e}"), true));
                        }
                        _ => {}
                    }
                }
            });
    }

    fn render_performance_tab(&mut self, ui: &mut egui::Ui) {
        let mut dirty = false;

        // Rendering & FPS Cap Card
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(10))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Rendering & Frame Pacing")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label("FPS Cap:");
                    for (cap, lbl) in [
                        (30, "30 FPS"),
                        (60, "60 FPS"),
                        (120, "120 FPS"),
                        (0, "Unlimited"),
                    ] {
                        if ui
                            .selectable_label(self.local_config.fps_cap == cap, lbl)
                            .clicked()
                        {
                            self.local_config.fps_cap = cap;
                            dirty = true;
                        }
                    }
                });

                ui.add_space(6.0);
                if ui
                    .add(
                        egui::Slider::new(&mut self.local_config.fps_cap, 0..=240)
                            .text("Custom FPS Cap (0 = Unlimited)"),
                    )
                    .changed()
                {
                    dirty = true;
                }

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label("Video Scaling Mode:");
                    for mode in [VideoScaling::Fill, VideoScaling::Fit, VideoScaling::Stretch] {
                        if ui
                            .selectable_label(self.local_config.video_scaling == mode, mode.label())
                            .clicked()
                        {
                            self.local_config.video_scaling = mode;
                            dirty = true;
                        }
                    }
                });
            });

        ui.add_space(12.0);

        // Smart Pause & True VRAM Release Card
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(10))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Smart Fullscreen / Game Pause & Memory Management")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label("Auto-Pause Policy:");
                    for mode in [
                        PauseMode::Fullscreen,
                        PauseMode::Maximized,
                        PauseMode::AlwaysRun,
                    ] {
                        if ui
                            .selectable_label(self.local_config.pause_mode == mode, mode.label())
                            .clicked()
                        {
                            self.local_config.pause_mode = mode;
                            dirty = true;
                        }
                    }
                });

                ui.add_space(6.0);
                if ui
                    .checkbox(
                        &mut self.local_config.release_vram_on_pause,
                        "Free GPU video memory (VRAM) when paused for zero gaming impact",
                    )
                    .changed()
                {
                    dirty = true;
                }

                ui.add_space(10.0);
                ui.label(
                    RichText::new("Process Blocklist (auto-pause whenever these apps are open):")
                        .color(TEXT_MUTED)
                        .size(12.0),
                );
                ui.add_space(4.0);

                ui.horizontal_wrapped(|ui| {
                    let mut remove_idx = None;
                    for (i, proc_name) in self.local_config.process_blocklist.iter().enumerate() {
                        Frame::new()
                            .fill(Color32::from_rgb(26, 33, 52))
                            .corner_radius(CornerRadius::same(6))
                            .inner_margin(Margin::symmetric(8, 4))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(proc_name);
                                    if ui.small_button("×").clicked() {
                                        remove_idx = Some(i);
                                    }
                                });
                            });
                    }
                    if let Some(idx) = remove_idx {
                        self.local_config.process_blocklist.remove(idx);
                        dirty = true;
                    }
                });

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_blocklist_entry)
                            .hint_text("e.g. photoshop.exe")
                            .desired_width(200.0),
                    );
                    if ui.button("Add Process").clicked() {
                        let clean = self.new_blocklist_entry.trim().to_string();
                        if !clean.is_empty()
                            && !self
                                .local_config
                                .process_blocklist
                                .iter()
                                .any(|p| p.eq_ignore_ascii_case(&clean))
                        {
                            self.local_config.process_blocklist.push(clean);
                            self.new_blocklist_entry.clear();
                            dirty = true;
                        }
                    }
                });
            });

        ui.add_space(12.0);

        // Interactivity & Windows Startup Card
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(10))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Interactivity & System Startup")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(8.0);

                if ui
                    .checkbox(
                        &mut self.local_config.audio_reactive,
                        "Enable Audio Reactivity (reacts live to system music & audio)",
                    )
                    .changed()
                {
                    dirty = true;
                }

                ui.add_enabled_ui(self.local_config.audio_reactive, |ui| {
                    if ui
                        .add(
                            egui::Slider::new(&mut self.local_config.audio_sensitivity, 0.1..=2.5)
                                .text("Audio Reactivity Sensitivity"),
                        )
                        .changed()
                    {
                        dirty = true;
                    }
                    if let Some(ref t) = self.telemetry {
                        ui.add(
                            egui::ProgressBar::new(t.audio_level)
                                .desired_height(8.0)
                                .fill(ACCENT_CYAN),
                        );
                    }
                });

                ui.add_space(6.0);
                if ui
                    .checkbox(
                        &mut self.local_config.mouse_reactive,
                        "Enable Mouse Reactivity (smooth cursor motion effects)",
                    )
                    .changed()
                {
                    dirty = true;
                }

                ui.add_space(6.0);
                let mut startup_enabled = self
                    .telemetry
                    .as_ref()
                    .map(|t| t.start_with_windows)
                    .unwrap_or_else(crate::platform::startup::is_start_with_windows_enabled);
                if ui
                    .checkbox(
                        &mut startup_enabled,
                        "Start OurWallpaper automatically with Windows",
                    )
                    .changed()
                {
                    match send_request(IpcRequest::SetStartWithWindows {
                        enabled: startup_enabled,
                    }) {
                        Ok(IpcResponse::Ok) => {
                            self.toast = Some((
                                if startup_enabled {
                                    "Enabled Start with Windows".to_string()
                                } else {
                                    "Disabled Start with Windows".to_string()
                                },
                                false,
                            ));
                            self.refresh_status();
                        }
                        Ok(IpcResponse::Error { message }) => {
                            self.toast = Some((message, true));
                        }
                        Err(_) => {
                            let _ =
                                crate::platform::startup::set_start_with_windows(startup_enabled);
                        }
                        _ => {}
                    }
                }
            });

        if dirty {
            self.push_config();
        }
    }
}

impl eframe::App for ControlPanelApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_video_thumbnails(ui.ctx());
        self.poll_youtube_download();

        if self.last_poll.elapsed() >= Duration::from_millis(500) {
            self.refresh_status();
        }
        let repaint_ms = if self.yt_downloading { 100 } else { 500 };
        ui.ctx().request_repaint_after(Duration::from_millis(repaint_ms));

        egui::Panel::top("ourwallpaper_header")
            .frame(Frame::NONE)
            .show(ui, |ui| {
                self.render_header(ui);
            });

        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_CANVAS).inner_margin(Margin::same(16)))
            .show(ui, |ui| {
                if let Some(ref t) = self.telemetry
                    && let Some(ref err) = t.last_error
                {
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(244, 63, 94, 24))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, ACCENT_ROSE))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!("Engine notice: {err}")).color(ACCENT_ROSE),
                            );
                        });
                    ui.add_space(10.0);
                } else if let Some((ref msg, is_err)) = self.toast {
                    let accent = if is_err { ACCENT_ROSE } else { ACCENT_EMERALD };
                    Frame::new()
                        .fill(Color32::from_rgb(18, 24, 38))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, accent))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(msg).color(accent));
                        });
                    ui.add_space(10.0);
                }

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| match self.tab {
                        ActiveTab::Library => self.render_library_tab(ui),
                        ActiveTab::AddWallpaper => self.render_add_wallpaper_tab(ui),
                        ActiveTab::Performance => self.render_performance_tab(ui),
                    });
            });
    }
}

fn telemetry_pill(ui: &mut egui::Ui, accent: Color32, text: &str) {
    Frame::new()
        .fill(Color32::from_rgb(20, 26, 42))
        .corner_radius(CornerRadius::same(14))
        .stroke(Stroke::new(1.0, accent.linear_multiply(0.55)))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .font(FontId::proportional(11.5))
                    .strong()
                    .color(accent),
            );
        });
}

fn tab_button(ui: &mut egui::Ui, current: &mut ActiveTab, target: ActiveTab, label: &str) {
    let selected = *current == target;
    let fill = if selected {
        Color32::from_rgba_unmultiplied(34, 211, 238, 34)
    } else {
        Color32::TRANSPARENT
    };
    let text_color = if selected { ACCENT_CYAN } else { TEXT_MUTED };
    let btn = egui::Button::new(RichText::new(label).strong().color(text_color))
        .fill(fill)
        .stroke(if selected {
            Stroke::new(1.0, ACCENT_CYAN)
        } else {
            Stroke::NONE
        })
        .corner_radius(CornerRadius::same(8));
    if ui.add(btn).clicked() {
        *current = target;
    }
}

/// Draw a responsive obsidian wallpaper card showing a real `240x135` GPU snapshot preview.
fn draw_builtin_shader_card(
    ui: &mut egui::Ui,
    shader: &BuiltinShader,
    thumb: Option<&TextureHandle>,
    outer_width: f32,
    is_active: bool,
) -> bool {
    let mut clicked = false;
    let border = if is_active { ACCENT_CYAN } else { BORDER_SUBTLE };
    let content_w = (outer_width - 24.0).max(160.0);
    let thumb_h = (content_w * (THUMB_HEIGHT as f32 / THUMB_WIDTH as f32)).round();

    Frame::new()
        .fill(if is_active { BG_CARD_ACTIVE } else { BG_CARD })
        .corner_radius(CornerRadius::same(12))
        .stroke(Stroke::new(if is_active { 1.6 } else { 1.0 }, border))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(content_w);
            ui.set_max_width(content_w);

            if draw_thumbnail_box(ui, thumb, Vec2::new(content_w, thumb_h), "Rendering preview...") {
                clicked = true;
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.set_max_width(content_w);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if is_active {
                        ui.label(
                            RichText::new("ACTIVE")
                                .font(FontId::proportional(10.5))
                                .strong()
                                .color(ACCENT_CYAN),
                        );
                    } else if ui.small_button("Apply").clicked() {
                        clicked = true;
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(shader.name)
                                    .font(FontId::proportional(13.5))
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            )
                            .truncate(),
                        );
                    });
                });
            });

            ui.add_space(3.0);
            ui.allocate_ui_with_layout(
                Vec2::new(content_w, 30.0),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(shader.subtitle)
                                .font(FontId::proportional(11.5))
                                .color(TEXT_MUTED),
                        )
                        .wrap(),
                    );
                },
            );
        });

    clicked
}

enum VideoCardAction {
    None,
    Apply,
    Remove,
}

fn draw_video_wallpaper_card(
    ui: &mut egui::Ui,
    cw: &CustomWallpaper,
    thumb: Option<&TextureHandle>,
    outer_width: f32,
    is_active: bool,
) -> VideoCardAction {
    let mut action = VideoCardAction::None;
    let border = if is_active { ACCENT_CYAN } else { BORDER_SUBTLE };
    let content_w = (outer_width - 24.0).max(160.0);
    let thumb_h = (content_w * (THUMB_HEIGHT as f32 / THUMB_WIDTH as f32)).round();

    Frame::new()
        .fill(if is_active { BG_CARD_ACTIVE } else { BG_CARD })
        .corner_radius(CornerRadius::same(12))
        .stroke(Stroke::new(if is_active { 1.6 } else { 1.0 }, border))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(content_w);
            ui.set_max_width(content_w);

            if draw_thumbnail_box(ui, thumb, Vec2::new(content_w, thumb_h), "Loading video frame...")
            {
                action = VideoCardAction::Apply;
            }

            ui.add_space(8.0);
            let (badge, badge_col) = match cw.kind {
                CustomWallpaperKind::YouTubeVideo => ("YOUTUBE", ACCENT_ROSE),
                CustomWallpaperKind::Video => ("VIDEO", ACCENT_EMERALD),
            };

            ui.horizontal(|ui| {
                ui.set_max_width(content_w);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(badge)
                            .font(FontId::proportional(10.0))
                            .strong()
                            .color(badge_col),
                    );
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&cw.name)
                                    .font(FontId::proportional(13.5))
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&cw.name);
                    });
                });
            });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if is_active {
                    ui.label(
                        RichText::new("ACTIVE")
                            .font(FontId::proportional(10.5))
                            .strong()
                            .color(ACCENT_CYAN),
                    );
                } else if ui.small_button("Apply").clicked() {
                    action = VideoCardAction::Apply;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .small_button(RichText::new("Remove").color(ACCENT_ROSE))
                        .clicked()
                    {
                        action = VideoCardAction::Remove;
                    }
                });
            });
        });

    action
}

fn draw_thumbnail_box(
    ui: &mut egui::Ui,
    thumb: Option<&TextureHandle>,
    size: Vec2,
    fallback_label: &str,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let rounding = CornerRadius::same(8);

    if let Some(tex) = thumb {
        ui.painter().image(
            tex.id(),
            rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        ui.painter()
            .rect_filled(rect, rounding, Color32::from_rgb(11, 14, 24));
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            fallback_label,
            FontId::proportional(11.0),
            TEXT_MUTED,
        );
    }

    let stroke_col = if resp.hovered() {
        ACCENT_CYAN
    } else {
        BORDER_SUBTLE
    };
    ui.painter()
        .rect_stroke(rect, rounding, Stroke::new(1.0, stroke_col), StrokeKind::Inside);

    resp.clicked()
}
