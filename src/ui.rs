use crate::config::{AppConfig, CustomWallpaperKind, MonitorLayout, PauseMode, VideoScaling};
use crate::engine::shaders::{BUILTIN_SHADERS, BuiltinShader};
use crate::engine::transpiler::{fetch_shadertoy_glsl, transpile_shadertoy_glsl, validate_wgsl};
use crate::ipc::{DaemonTelemetry, EngineRunState, IpcRequest, IpcResponse, send_request};
use crate::tray::generate_lumenwall_icon_rgba;
use anyhow::Result;
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Frame, IconData, Layout, Margin, Pos2, Rect,
    RichText, Sense, Stroke, StrokeKind, Vec2, ViewportBuilder,
};
use std::sync::Arc;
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

const SAMPLE_SHADERTOY: &str = r#"// Paste any single-pass Shadertoy GLSL shader below!
// Built-in extras available: iAudioBass, iAudioMid, iAudioHigh, lumenAudio(0..63), iMouse
void mainImage(out vec4 fragColor, in vec2 fragCoord) {
    vec2 uv = (fragCoord - 0.5 * iResolution.xy) / iResolution.y;
    float d = length(uv);
    float rings = sin(d * 20.0 - iTime * 3.5) * 0.5 + 0.5;
    vec3 col = mix(vec3(0.05, 0.85, 0.95), vec3(0.65, 0.22, 0.96), rings);
    col *= exp(-d * 1.4) * (0.8 + iAudioBass * 0.6);
    fragColor = vec4(col, 1.0);
}
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Library,
    AddWallpaper,
    Performance,
}

pub fn run_control_panel() -> Result<()> {
    let icon_rgba = generate_lumenwall_icon_rgba(64);
    let icon = IconData {
        rgba: icon_rgba,
        width: 64,
        height: 64,
    };

    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("LumenWall Control Panel")
            .with_inner_size([960.0, 680.0])
            .with_min_inner_size([760.0, 540.0])
            .with_icon(Arc::new(icon)),
        ..Default::default()
    };

    eframe::run_native(
        "LumenWall Control Panel",
        options,
        Box::new(|cc| {
            apply_obsidian_theme(&cc.egui_ctx);
            Ok(Box::new(ControlPanelApp::new()))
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

    // Add Wallpaper tab state
    shadertoy_url_input: String,
    shader_name_input: String,
    shader_code_input: String,
    shader_is_glsl: bool,
    validation_result: Option<(String, bool)>,

    // Performance tab state
    new_blocklist_entry: String,
}

impl ControlPanelApp {
    fn new() -> Self {
        let mut app = Self {
            tab: ActiveTab::Library,
            telemetry: None,
            local_config: AppConfig::load(),
            daemon_connected: false,
            last_poll: Instant::now() - Duration::from_secs(5),
            selected_monitor: None,
            toast: None,
            shadertoy_url_input: String::new(),
            shader_name_input: "Pulse Rings".to_string(),
            shader_code_input: SAMPLE_SHADERTOY.to_string(),
            shader_is_glsl: true,
            validation_result: None,
            new_blocklist_entry: String::new(),
        };
        app.refresh_status();
        app
    }

    fn refresh_status(&mut self) {
        self.last_poll = Instant::now();
        match send_request(IpcRequest::GetStatus) {
            Ok(IpcResponse::Status { telemetry }) => {
                self.local_config = telemetry.config.clone();
                self.telemetry = Some(*telemetry);
                self.daemon_connected = true;
            }
            Ok(_) => {
                self.daemon_connected = true;
            }
            Err(_) => {
                self.daemon_connected = false;
            }
        }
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
                    // Brand mark & title
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("LumenWall")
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
                        if let Some(ref t) = self.telemetry {
                            ui.label(
                                RichText::new(t.attach_mode.label())
                                    .font(FontId::proportional(11.0))
                                    .color(TEXT_MUTED),
                            );
                        } else {
                            ui.label(
                                RichText::new("Daemon offline — launch lumenwall.exe to start")
                                    .font(FontId::proportional(11.0))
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

                            // Live Engine Status Badge
                            let badge_color = if is_paused {
                                ACCENT_AMBER
                            } else {
                                ACCENT_EMERALD
                            };
                            telemetry_pill(ui, badge_color, t.state.label());

                            // Live FPS Pill
                            telemetry_pill(ui, ACCENT_CYAN, &format!("{:.0} FPS", t.fps));

                            // Live RAM Usage Pill
                            telemetry_pill(ui, ACCENT_VIOLET, &format!("{:.1} MB RAM", t.ram_mb));

                            // VRAM state pill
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

                // Clean tab navigation strip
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
            RichText::new("Built-In Showcase Shaders")
                .font(FontId::proportional(15.0))
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(6.0);

        let active_id = self
            .selected_monitor
            .as_deref()
            .and_then(|m| self.local_config.per_monitor_wallpapers.get(m))
            .cloned()
            .unwrap_or_else(|| self.local_config.active_wallpaper.clone());

        let avail_w = ui.available_width();
        let cols = ((avail_w / 285.0).floor() as usize).clamp(2, 3);
        let card_w = (avail_w - (cols as f32 - 1.0) * 12.0) / cols as f32;

        let mut clicked_apply: Option<String> = None;

        for row in BUILTIN_SHADERS.chunks(cols) {
            ui.horizontal(|ui| {
                for shader in row {
                    let is_active = active_id == shader.id;
                    if draw_builtin_shader_card(ui, shader, card_w, is_active) {
                        clicked_apply = Some(shader.id.to_string());
                    }
                    ui.add_space(6.0);
                }
            });
            ui.add_space(10.0);
        }

        // Custom user wallpapers (imported videos, WGSL, Shadertoy GLSL)
        if !self.local_config.custom_wallpapers.is_empty() {
            ui.add_space(6.0);
            ui.label(
                RichText::new("Imported Shaders & Videos")
                    .font(FontId::proportional(15.0))
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(6.0);

            let custom_list = self.local_config.custom_wallpapers.clone();
            let mut to_remove: Option<String> = None;

            for row in custom_list.chunks(cols) {
                ui.horizontal(|ui| {
                    for cw in row {
                        let is_active = active_id == cw.id;
                        let border = if is_active { ACCENT_CYAN } else { BORDER_SUBTLE };
                        Frame::new()
                            .fill(if is_active { BG_CARD_ACTIVE } else { BG_CARD })
                            .corner_radius(CornerRadius::same(10))
                            .stroke(Stroke::new(if is_active { 1.5 } else { 1.0 }, border))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_width(card_w - 26.0);
                                let (badge, accent) = match cw.kind {
                                    CustomWallpaperKind::Video => ("VIDEO", ACCENT_EMERALD),
                                    CustomWallpaperKind::GlslShadertoy => ("GLSL", ACCENT_VIOLET),
                                    CustomWallpaperKind::WgslShader => ("WGSL", ACCENT_CYAN),
                                };
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(&cw.name)
                                            .strong()
                                            .color(TEXT_PRIMARY),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(badge)
                                                .font(FontId::proportional(10.5))
                                                .strong()
                                                .color(accent),
                                        );
                                    });
                                });
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(&cw.description)
                                        .font(FontId::proportional(11.5))
                                        .color(TEXT_MUTED),
                                );
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    if ui
                                        .button(if is_active { "Active" } else { "Apply" })
                                        .clicked()
                                    {
                                        clicked_apply = Some(cw.id.clone());
                                    }
                                    if ui
                                        .button(RichText::new("Remove").color(ACCENT_ROSE))
                                        .clicked()
                                    {
                                        to_remove = Some(cw.id.clone());
                                    }
                                });
                            });
                        ui.add_space(6.0);
                    }
                });
                ui.add_space(10.0);
            }

            if let Some(rm_id) = to_remove {
                let _ = send_request(IpcRequest::RemoveCustomWallpaper { id: rm_id });
                self.refresh_status();
            }
        }

        if let Some(id) = clicked_apply {
            self.apply_wallpaper(&id);
        }
    }

    fn render_add_wallpaper_tab(&mut self, ui: &mut egui::Ui) {
        // Card 1: Local File Importers (Videos & Shaders)
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(10))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Import Local Video or Shader File")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(
                        "Hardware-accelerated Windows Media Foundation video playback (.mp4, .mkv, .webm, .mov) or standalone .wgsl / .glsl shader files.",
                    )
                    .font(FontId::proportional(12.0))
                    .color(TEXT_MUTED),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("Pick Video File (.mp4 / .mkv / .webm / .mov)").clicked()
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
                                self.toast = Some((format!("IPC error: {e}"), true));
                            }
                            _ => {}
                        }
                    }

                    if ui.button("Pick Shader File (.wgsl / .glsl)").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("Shader Files", &["wgsl", "glsl", "frag"])
                            .pick_file()
                    {
                        match std::fs::read_to_string(&path) {
                            Ok(src) => {
                                let ext = path
                                    .extension()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("")
                                    .to_ascii_lowercase();
                                self.shader_is_glsl = ext != "wgsl";
                                self.shader_name_input = path
                                    .file_stem()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("Imported Shader")
                                    .to_string();
                                self.shader_code_input = src;
                                self.validation_result =
                                    Some(("Loaded file into editor. Click Live Test or Save & Apply.", false))
                                        .map(|(s, e)| (s.to_string(), e));
                            }
                            Err(err) => {
                                self.toast = Some((format!("Failed to read file: {err}"), true));
                            }
                        }
                    }
                });
            });

        ui.add_space(14.0);

        // Card 2: Shadertoy / Custom Shader Editor + Live Transpiler
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(CornerRadius::same(10))
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .inner_margin(Margin::same(16))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Shadertoy GLSL / Native WGSL Live Importer")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label("Shadertoy URL / ID:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.shadertoy_url_input)
                            .hint_text("https://www.shadertoy.com/view/XsXXDn or XsXXDn")
                            .desired_width(280.0),
                    );
                    ui.label("API Key (optional):");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.local_config.shadertoy_api_key)
                            .password(true)
                            .desired_width(130.0),
                    );
                    if ui.button("Fetch").clicked() {
                        match fetch_shadertoy_glsl(
                            &self.shadertoy_url_input,
                            &self.local_config.shadertoy_api_key,
                        ) {
                            Ok((name, code)) => {
                                self.shader_name_input = name;
                                self.shader_code_input = code;
                                self.shader_is_glsl = true;
                                self.validation_result = Some((
                                    "Fetched Shadertoy source cleanly! Click Validate & Apply."
                                        .to_string(),
                                    false,
                                ));
                                let _ = self.local_config.save();
                            }
                            Err(err) => {
                                self.validation_result = Some((err.to_string(), true));
                            }
                        }
                    }
                });

                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label("Name:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.shader_name_input)
                            .desired_width(220.0),
                    );
                    ui.radio_value(&mut self.shader_is_glsl, true, "Shadertoy GLSL");
                    ui.radio_value(&mut self.shader_is_glsl, false, "Native WGSL");
                });

                ui.add_space(8.0);

                egui::ScrollArea::vertical()
                    .id_salt("shader_editor_scroll")
                    .max_height(240.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.shader_code_input)
                                .font(egui::TextStyle::Monospace)
                                .desired_width(f32::INFINITY)
                                .desired_rows(12),
                        );
                    });

                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    if ui.button("Validate with Naga").clicked() {
                        let check = if self.shader_is_glsl {
                            transpile_shadertoy_glsl(&self.shader_code_input).map(|_| ())
                        } else {
                            validate_wgsl(&self.shader_code_input).map(|_| ())
                        };
                        match check {
                            Ok(()) => {
                                self.validation_result = Some((
                                    "Validation passed! Shader is ready for live GPU execution."
                                        .to_string(),
                                    false,
                                ));
                            }
                            Err(err) => {
                                self.validation_result = Some((err.to_string(), true));
                            }
                        }
                    }

                    if ui.button("Live Test & Save Wallpaper").clicked() {
                        match send_request(IpcRequest::ImportShader {
                            name: self.shader_name_input.clone(),
                            source: self.shader_code_input.clone(),
                            is_glsl: self.shader_is_glsl,
                            apply: true,
                        }) {
                            Ok(IpcResponse::Imported { message, .. }) => {
                                self.validation_result = Some((message.clone(), false));
                                self.toast = Some((message, false));
                                self.refresh_status();
                            }
                            Ok(IpcResponse::Error { message }) => {
                                self.validation_result = Some((message, true));
                            }
                            Err(err) => {
                                self.validation_result =
                                    Some((format!("Daemon unreachable: {err}"), true));
                            }
                            _ => {}
                        }
                    }
                });

                if let Some((ref msg, is_err)) = self.validation_result {
                    ui.add_space(8.0);
                    let color = if is_err { ACCENT_ROSE } else { ACCENT_EMERALD };
                    Frame::new()
                        .fill(Color32::from_rgb(13, 16, 26))
                        .corner_radius(CornerRadius::same(6))
                        .stroke(Stroke::new(1.0, color))
                        .inner_margin(Margin::same(10))
                        .show(ui, |ui| {
                            ui.label(RichText::new(msg).color(color).monospace().size(11.5));
                        });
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
                    for (cap, lbl) in [(30, "30 FPS"), (60, "60 FPS"), (120, "120 FPS"), (0, "Unlimited")]
                    {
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
                    RichText::new("Smart Fullscreen / Game Pause & VRAM Management")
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
                        "Free heavy VRAM buffers & textures on pause (instant <100ms resume)",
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
                    RichText::new("Interactivity & System Integration")
                        .font(FontId::proportional(15.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(8.0);

                if ui
                    .checkbox(
                        &mut self.local_config.audio_reactive,
                        "Enable Audio Reactivity (WASAPI Loopback 64-band FFT)",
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
                        "Enable Desktop Mouse Reactivity (non-intrusive cursor tracking)",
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
                        "Start LumenWall automatically with Windows",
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
        if self.last_poll.elapsed() >= Duration::from_millis(500) {
            self.refresh_status();
        }
        ui.ctx().request_repaint_after(Duration::from_millis(500));

        egui::Panel::top("lumenwall_header")
            .frame(Frame::NONE)
            .show(ui, |ui| {
                self.render_header(ui);
            });

        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG_CANVAS).inner_margin(Margin::same(18)))
            .show(ui, |ui| {
                // Daemon error or user toast banner
                if let Some(ref t) = self.telemetry
                    && let Some(ref err) = t.last_error
                {
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(244, 63, 94, 24))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, ACCENT_ROSE))
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.label(RichText::new(format!("Engine notice: {err}")).color(ACCENT_ROSE));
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

                egui::ScrollArea::vertical().show(ui, |ui| match self.tab {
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

/// Draw a sleek dark obsidian shader card with a procedurally painted vector preview thumbnail.
fn draw_builtin_shader_card(
    ui: &mut egui::Ui,
    shader: &BuiltinShader,
    width: f32,
    is_active: bool,
) -> bool {
    let mut clicked = false;
    let border = if is_active { ACCENT_CYAN } else { BORDER_SUBTLE };

    Frame::new()
        .fill(if is_active { BG_CARD_ACTIVE } else { BG_CARD })
        .corner_radius(CornerRadius::same(12))
        .stroke(Stroke::new(if is_active { 1.6 } else { 1.0 }, border))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            let inner_w = (width - 22.0).max(160.0);
            ui.set_width(inner_w);

            // Procedural visual preview thumbnail banner
            let (rect, resp) = ui.allocate_exact_size(Vec2::new(inner_w, 86.0), Sense::click());
            paint_shader_thumbnail(ui.painter(), rect, shader);
            if resp.clicked() {
                clicked = true;
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(shader.name)
                        .font(FontId::proportional(14.0))
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if is_active {
                        ui.label(
                            RichText::new("ACTIVE")
                                .font(FontId::proportional(10.0))
                                .strong()
                                .color(ACCENT_CYAN),
                        );
                    } else if ui.small_button("Apply").clicked() {
                        clicked = true;
                    }
                });
            });

            ui.add_space(2.0);
            ui.label(
                RichText::new(shader.subtitle)
                    .font(FontId::proportional(11.5))
                    .color(TEXT_MUTED),
            );
        });

    clicked
}

fn paint_shader_thumbnail(painter: &egui::Painter, rect: Rect, shader: &BuiltinShader) {
    let c1 = Color32::from_rgb(
        shader.accent_primary[0],
        shader.accent_primary[1],
        shader.accent_primary[2],
    );
    let c2 = Color32::from_rgb(
        shader.accent_secondary[0],
        shader.accent_secondary[1],
        shader.accent_secondary[2],
    );

    // Obsidian base
    painter.rect_filled(rect, CornerRadius::same(8), Color32::from_rgb(9, 12, 22));

    let clip = painter.with_clip_rect(rect);
    let w = rect.width();
    let h = rect.height();

    // Soft glowing ribbons / motif tailored to each showcase shader
    match shader.id {
        "aurora_veil" => {
            for i in 0..5 {
                let f = i as f32 / 4.0;
                let col = lerp_color(c1, c2, f).gamma_multiply(0.32);
                let mut pts = Vec::with_capacity(24);
                for s in 0..24 {
                    let t = s as f32 / 23.0;
                    let x = rect.left() + t * w;
                    let y = rect.top()
                        + h * (0.34 + f * 0.14)
                        + (t * 6.5 + f * 2.1).sin() * 14.0;
                    pts.push(Pos2::new(x, y));
                }
                clip.add(egui::Shape::line(pts, Stroke::new(8.0 - f * 3.0, col)));
            }
        }
        "cyber_horizon" => {
            let sun_c = Pos2::new(rect.center().x, rect.top() + h * 0.42);
            clip.circle_filled(sun_c, 22.0, c2.gamma_multiply(0.85));
            clip.circle_stroke(sun_c, 26.0, Stroke::new(3.0, c1.gamma_multiply(0.5)));
            let hor = rect.top() + h * 0.56;
            clip.line_segment(
                [Pos2::new(rect.left(), hor), Pos2::new(rect.right(), hor)],
                Stroke::new(1.5, c1),
            );
            for k in -4..=4 {
                let kf = k as f32;
                clip.line_segment(
                    [
                        Pos2::new(rect.center().x + kf * 10.0, hor),
                        Pos2::new(rect.center().x + kf * 44.0, rect.bottom()),
                    ],
                    Stroke::new(1.0, c1.gamma_multiply(0.55)),
                );
            }
        }
        "starfield_nebula" => {
            clip.circle_filled(
                Pos2::new(rect.left() + w * 0.35, rect.top() + h * 0.48),
                38.0,
                c1.gamma_multiply(0.28),
            );
            clip.circle_filled(
                Pos2::new(rect.left() + w * 0.65, rect.top() + h * 0.45),
                34.0,
                c2.gamma_multiply(0.30),
            );
            for i in 0..18 {
                let px = ((i * 73 + 19) % 100) as f32 / 100.0;
                let py = ((i * 41 + 7) % 100) as f32 / 100.0;
                clip.circle_filled(
                    Pos2::new(rect.left() + px * w, rect.top() + py * h),
                    if i % 4 == 0 { 1.8 } else { 1.1 },
                    Color32::from_rgba_unmultiplied(235, 245, 255, 210),
                );
            }
        }
        "reactive_ripples" => {
            let center = rect.center();
            for r in 1..=5 {
                let rad = r as f32 * 13.0;
                let col = lerp_color(c1, c2, r as f32 / 5.0).gamma_multiply(0.65 - r as f32 * 0.09);
                clip.circle_stroke(center, rad, Stroke::new(1.6, col));
            }
        }
        _ => {
            // Neon Plasma fluid blobs
            clip.circle_filled(
                Pos2::new(rect.left() + w * 0.30, rect.top() + h * 0.45),
                42.0,
                c1.gamma_multiply(0.45),
            );
            clip.circle_filled(
                Pos2::new(rect.left() + w * 0.72, rect.top() + h * 0.55),
                44.0,
                c2.gamma_multiply(0.42),
            );
        }
    }

    painter.rect_stroke(
        rect,
        CornerRadius::same(8),
        Stroke::new(1.0, BORDER_SUBTLE),
        StrokeKind::Inside,
    );
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    Color32::from_rgb(
        (a.r() as f32 * (1.0 - t) + b.r() as f32 * t) as u8,
        (a.g() as f32 * (1.0 - t) + b.g() as f32 * t) as u8,
        (a.b() as f32 * (1.0 - t) + b.b() as f32 * t) as u8,
    )
}
