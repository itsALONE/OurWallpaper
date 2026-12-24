use super::*;
use crate::engine::clock::{ClockConfig, Position, Stamp, Style, rasterize};

pub(super) struct Preview {
    cfg: ClockConfig,
    stats: Option<crate::engine::stats::Stats>,
    stamp: Stamp,
    texture: TextureHandle,
    dpi: u32,
}

pub(super) fn caption(ui: &mut egui::Ui, title: &str) {
    ui.label(
        RichText::new(title)
            .font(font_semibold(12.))
            .color(TEXT_SECONDARY),
    );
}

pub(super) fn choice<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    title: &str,
    value: &mut T,
    options: &[(T, &str)],
) {
    caption(ui, title);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 5.;
        for &(option, label) in options {
            if compact_segment_pill(ui, ("clock", title, label), label, *value == option).clicked()
            {
                *value = option;
            }
        }
    });
    ui.add_space(5.);
}

fn slider(ui: &mut egui::Ui, title: &str, value: &mut i16, range: [i16; 2], reset: i16) {
    let mut v = *value as f32;
    ui.horizontal(|ui| {
        caption(ui, title);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let unit = if reset == 0 { 10. } else { 1. };
            let mut amount = v / unit;
            ui.visuals_mut().override_text_color = Some(ACCENT_CYAN);
            let response = ui.add(
                egui::DragValue::new(&mut amount)
                    .speed(1. / unit)
                    .suffix("%")
                    .fixed_decimals(usize::from(reset == 0))
                    .range(range[0] as f32 / unit..=range[1] as f32 / unit),
            );
            if response.changed() {
                v = (amount * unit).round();
            }
            response.on_hover_text("Drag for fine adjustment or click to type a value");
        });
    });
    studio_slider(
        ui,
        ("desktop-clock", title),
        &mut v,
        range[0] as f32,
        range[1] as f32,
        Some(1.),
        (reset != 0).then_some(reset as f32),
        ACCENT_INDIGO,
        ACCENT_CYAN,
    );
    *value = v.round() as i16;
    ui.add_space(5.);
}

fn parse_hex(input: &str) -> Option<[u8; 3]> {
    let digits = input.trim().strip_prefix('#')?;
    if digits.len() != 6 || !digits.as_bytes().iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(digits, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}

#[derive(Default)]
pub(super) struct HexDraft {
    text: String,
    applied: Option<[u8; 3]>,
}

impl HexDraft {
    fn sync(&mut self, color: [u8; 3]) {
        if self.applied != Some(color) {
            let [r, g, b] = color;
            self.text = format!("#{r:02X}{g:02X}{b:02X}");
            self.applied = Some(color);
        }
    }

    fn apply(&mut self, color: &mut [u8; 3]) -> bool {
        let Some(rgb) = parse_hex(&self.text) else {
            return false;
        };
        *color = rgb;
        self.applied = Some(rgb);
        true
    }

    fn restore(&mut self, color: [u8; 3]) {
        self.applied = None;
        self.sync(color);
    }
}

fn colors(ui: &mut egui::Ui, color: &mut [u8; 3], draft: &mut HexDraft) {
    caption(ui, "Text Color");
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.;
        for (name, rgb) in [
            ("Pure White", [255, 255, 255]),
            ("Ice Cyan", [144, 232, 255]),
            ("Soft Gold", [255, 215, 141]),
            ("Warm Coral", [255, 145, 128]),
            ("Slate Dark", [35, 47, 67]),
        ] {
            let (rect, resp) = ui.allocate_exact_size(Vec2::splat(22.), Sense::click());
            if resp.clicked() {
                *color = rgb;
                draft.restore(rgb);
            }
            let p = ui.painter();
            p.circle_filled(rect.center(), 8., Color32::from_rgb(rgb[0], rgb[1], rgb[2]));
            p.circle_stroke(
                rect.center(),
                8.,
                Stroke::new(0.7, Color32::from_white_alpha(75)),
            );
            if *color == rgb || resp.hovered() {
                p.circle_stroke(
                    rect.center(),
                    10.5,
                    Stroke::new(
                        1.4,
                        if *color == rgb {
                            ACCENT_CYAN
                        } else {
                            TEXT_MUTED
                        },
                    ),
                );
            }
            resp.on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(name);
        }
        draft.sync(*color);
        let input = ui.add(
            egui::TextEdit::singleline(&mut draft.text)
                .font(egui::TextStyle::Monospace)
                .desired_width(81.)
                .hint_text("#RRGGBB"),
        );
        if input.changed() {
            draft.apply(color);
        }
        if input.lost_focus()
            || (input.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)))
        {
            draft.restore(*color);
        }
        input.on_hover_text("Type or paste #RRGGBB");
    });
    if parse_hex(&draft.text).is_none() {
        ui.colored_label(STUDIO_AMBER, "Use # followed by six hex digits.");
    }
}

fn typography(ui: &mut egui::Ui, c: &mut ClockConfig) {
    choice(
        ui,
        "Style",
        &mut c.style,
        &[
            (Style::Mond, "Mond"),
            (Style::Minimal, "Minimal"),
            (Style::Digital, "Digital"),
        ],
    );
    choice(
        ui,
        "Time Format",
        &mut c.twelve_hour,
        &[(false, "24-Hour"), (true, "12-Hour")],
    );
    ui.checkbox(&mut c.seconds, "Show Seconds");
}

fn placement(ui: &mut egui::Ui, c: &mut ClockConfig) {
    choice(
        ui,
        "Position",
        &mut c.position,
        &[
            (Position::Top, "Top"),
            (Position::Center, "Center"),
            (Position::Bottom, "Bottom"),
        ],
    );
    slider(ui, "Horizontal Offset", &mut c.offset_x, [-500, 500], 0);
    slider(ui, "Vertical Offset", &mut c.offset_y, [-1000, 1000], 0);
}

fn appearance(ui: &mut egui::Ui, c: &mut ClockConfig, draft: &mut HexDraft) {
    slider(ui, "Scale", &mut c.scale, [50, 200], 100);
    slider(ui, "Opacity", &mut c.opacity, [10, 100], 100);
    colors(ui, &mut c.color, draft);
    ui.add_space(6.);
    ui.checkbox(&mut c.shadow, "Drop Shadow");
}

fn card(ui: &mut egui::Ui, title: &str, min_height: f32, content: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(BG_CARD)
        .corner_radius(12)
        .stroke(Stroke::new(1., BORDER_SUBTLE))
        .inner_margin(16)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(min_height);
            ui.spacing_mut().item_spacing = Vec2::new(8., 5.);
            ui.label(
                RichText::new(title)
                    .font(font_semibold(15.))
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(5.);
            content(ui);
        });
}

impl ControlPanelApp {
    fn clock_preview(&mut self, ui: &mut egui::Ui, height: f32, current: ClockConfig,
                     stats: Option<crate::engine::stats::Stats>) {
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
        if !ui.is_rect_visible(rect) {
            return;
        }
        // Keep preview glyphs sharp on large / high-DPI panels.
        let dpi = (height * ui.ctx().pixels_per_point() * 144. / 330.)
            .ceil()
            .clamp(144., 384.) as u32;
        let cfg = ClockConfig {
            enabled: false,
            position: Position::Center,
            all_displays: false,
            offset_x: 0,
            offset_y: 0,
            scale: 100,
            ..current
        };
        // Reuse normal panel repaints. A paused engine needs no ticking preview.
        let paused = self
            .telemetry
            .as_ref()
            .is_some_and(|t| t.state == EngineRunState::Paused);
        let stamp = self
            .clock_preview
            .as_ref()
            .filter(|_| paused)
            .map_or_else(|| Stamp::now(cfg.seconds), |p| p.stamp);
        if self.clock_preview.as_ref().is_none_or(|p| {
            p.cfg != cfg
                || p.stats != stats
                || (stats.is_none() && p.stamp != stamp)
                || p.dpi != dpi
        }) && let Some(image) = (if let Some(s) = stats {
            let text = s.text(crate::engine::stats::Reading {
                cpu: Some(12),
                gpu: Some(4),
                ram: Some((114, 32)),
                battery: Some(86),
                fps: Some(60),
            });
            crate::engine::clock::stats_bitmap(cfg, s, text, [4096, 1080], dpi)
        } else {
            rasterize(cfg, stamp, [4096, 1080], dpi)
        }) {
            let rgba =
                ColorImage::from_rgba_premultiplied(image.size.map(|v| v as usize), &image.pixels);
            let texture = ui
                .ctx()
                .load_texture("Clock sample", rgba, TextureOptions::LINEAR);
            self.clock_preview = Some(Preview {
                cfg,
                stats,
                stamp,
                texture,
                dpi,
            });
        }
        let p = ui.painter_at(rect);
        let radius = CornerRadius::same(9);
        p.rect_filled(rect, radius, Color32::from_rgb(14, 14, 16));
        if let Some(tex) = self.thumbnails.get("starfield_nebula") {
            let ratio = tex.aspect_ratio() / rect.aspect_ratio();
            let half = Vec2::new((1. / ratio).min(1.), ratio.min(1.)) * 0.5;
            let uv = Rect::from_center_size(pos2(0.5, 0.5), half * 2.);
            egui::Image::new(tex)
                .uv(uv)
                .corner_radius(radius)
                .tint(Color32::from_gray(206))
                .paint_at(ui, rect);
        }
        if stats.is_some() {
            p.text(
                rect.left_top() + Vec2::new(15., 12.),
                egui::Align2::LEFT_TOP,
                "SAMPLE",
                font_semibold(10.),
                TEXT_SECONDARY,
            );
        }
        if let Some(sample) = &self.clock_preview
            && sample.stats == stats
        {
            let tex = &sample.texture;
            let s = tex.resolution_vec2();
            let area = rect.shrink(8.);
            // Use one scale for both axes and the desktop's exact anchor/clamping rules.
            let factor = (if stats.is_some() {
                120. / dpi as f32
            } else {
                height / 330. * 144. / dpi as f32 * current.scale as f32 / 100.
            })
            .min(area.width() / s.x)
            .min(area.height() / s.y);
            let size = s * factor;
            let viewport = [area.width() as u32, area.height() as u32];
            let tile = [size.x.ceil() as u32, size.y.ceil() as u32];
            let [x, y] = if let Some(s) = stats {
                crate::engine::clock::hud_preview_position(current, s, viewport, tile)
            } else {
                current.placement(viewport, tile)
            };
            p.image(
                tex.id(),
                Rect::from_min_size(area.min + Vec2::new(x as f32, y as f32), size),
                Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
                Color32::WHITE,
            );
        }
        p.rect_stroke(
            rect,
            radius,
            Stroke::new(1., BORDER_SUBTLE),
            StrokeKind::Inside,
        );
    }

    fn stats_stage(&mut self, ui: &mut egui::Ui, width: f32, clock: ClockConfig,
                   s: &mut crate::engine::stats::Stats) {
        use crate::engine::stats::Placement::*;
        self.clock_preview(ui, (width * 0.24).clamp(110., 250.), clock, Some(*s));
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(12)
            .stroke(Stroke::new(1., BORDER_SUBTLE))
            .inner_margin(14)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                animated_toggle_row(
                    ui,
                    "stats_enabled",
                    &mut s.enabled,
                    "Enable System Monitor",
                    "Updates every two seconds, FPS every second. Sleeps with the wallpaper.",
                );
                ui.add_space(6.);
                ui.horizontal_wrapped(|ui| {
                    for (name, metric) in [
                        ("CPU", &mut s.cpu),
                        ("GPU", &mut s.gpu),
                        ("RAM", &mut s.ram),
                        ("Battery", &mut s.battery),
                        ("Wallpaper FPS", &mut s.fps),
                    ] {
                        ui.checkbox(metric, name);
                    }
                });
                if s.enabled && !s.visible() {
                    ui.colored_label(STUDIO_AMBER, "Select a metric to show.");
                }
            });
        let placement = |ui: &mut egui::Ui, s: &mut crate::engine::stats::Stats, h| {
            card(ui, "Placement", h, |ui| {
                choice(
                    ui,
                    "Position",
                    &mut s.placement,
                    &[
                        (UnderClock, "Under Clock"),
                        (BottomLeft, "Bottom Left"),
                        (BottomRight, "Bottom Right"),
                        (TopRight, "Top Right"),
                    ],
                );
                slider(ui, "Horizontal Offset", &mut s.offset_x, [-1000, 1000], 0);
                slider(ui, "Vertical Offset", &mut s.offset_y, [-1000, 1000], 0);
            });
        };
        let appearance = |ui: &mut egui::Ui, s: &mut crate::engine::stats::Stats, h| {
            card(ui, "Appearance", h, |ui| {
                slider(ui, "Scale", &mut s.scale, [50, 200], 100);
                slider(ui, "Opacity", &mut s.opacity, [10, 100], 90);
                ui.checkbox(&mut s.shadow, "Drop Shadow");
                ui.checkbox(&mut s.sync_color, "Sync with clock color");
                if !s.sync_color {
                    ui.horizontal(|ui| {
                        caption(ui, "Text color");
                        ui.color_edit_button_srgb(&mut s.color);
                    });
                }
            });
        };
        if width >= 590. {
            ui.columns(2, |cols| {
                placement(&mut cols[0], s, 202.);
                appearance(&mut cols[1], s, 202.);
            });
        } else {
            placement(ui, s, 0.);
            appearance(ui, s, 0.);
        }
    }

    fn reset_clock(&mut self) {
        let cfg = &mut self.local_config;
        if cfg.clock.all_displays {
            cfg.stats_all_displays.get_or_insert(true);
        }
        cfg.clock = ClockConfig::default();
        cfg.display_clocks.clear();
        self.clock_hex.restore(cfg.clock.color);
    }

    fn widget_summary(&self, stats: bool) -> String {
        let on: Vec<_> = self.known_monitors.iter().filter(|m| {
            let (c, s) = self.local_config.widgets_for(m.widget_id(), m.is_primary);
            if stats { s.visible() } else { c.enabled }
        }).map(|m| (m.index + 1).to_string()).collect();
        match on.len() {
            0 => "Off".into(),
            1 => format!("Display {}", on[0]),
            n if n == self.known_monitors.len() => "All displays".into(),
            _ => format!("Displays {}", on.join(", ")),
        }
    }

    pub(super) fn clock_inspector(&self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("DESKTOP WIDGETS")
                .font(font_semibold(10.))
                .color(TEXT_MUTED),
        );
        ui.add_space(8.);
        for (key, value) in [
            ("Clock", self.widget_summary(false)),
            ("System monitor", self.widget_summary(true)),
        ] {
            ui.horizontal_wrapped(|ui| {
                caption(ui, key);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(value).size(12.).color(TEXT_PRIMARY));
                });
            });
        }
        ui.add_space(9.);
        inspector_divider(ui);
        ui.add_space(8.);
        let web = self.local_config.custom_wallpapers.iter().any(|w| {
            w.id == self.current_active_wallpaper_id()
                && matches!(w.kind, CustomWallpaperKind::Web3D)
        });
        let note = if web {
            "Widgets are unavailable on web wallpapers. Choose a video, shader or 3D scene."
        } else {
            "Widgets pause with the wallpaper. In Span All, each selected display gets its own overlay."
        };
        ui.label(RichText::new(note).size(12.).color(TEXT_SECONDARY));
    }

    pub(super) fn render_clock_stage(&mut self, ui: &mut egui::Ui) {
        let mut reset = false;
        let width = (ui.available_width() - 4.).max(0.);
        ui.set_width(width);
        ui.spacing_mut().item_spacing = Vec2::new(14., 10.);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.;
            for (value, label) in [(false, "Desktop Clock"), (true, "System Monitor")] {
                if compact_segment_pill(ui, ("widget-tab", value), label, self.stats_tab == value)
                    .clicked()
                {
                    self.stats_tab = value;
                    self.clock_preview = None;
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new("Reset").size(12.).color(TEXT_SECONDARY))
                            .min_size(Vec2::new(54., 29.))
                            .fill(BG_CARD)
                            .stroke(Stroke::new(1., BORDER_SUBTLE))
                            .corner_radius(8),
                    )
                    .on_hover_text("Restore defaults for this widget")
                    .clicked()
                {
                    reset = true;
                }
            });
        });
        if self.telemetry.as_ref().is_some_and(|t| t.widgets_hidden) {
            ui.colored_label(
                STUDIO_AMBER,
                "Widgets hidden · Use Toggle Widgets to show them.",
            );
        }
        let tab = usize::from(self.stats_tab);
        let previous = self.widget_targets[tab].clone();
        let mut target = previous.clone();
        if target.as_ref().is_some_and(|id| !self.known_monitors.iter().any(|m| m.widget_id() == id)) {
            target = self.known_monitors.iter().find(|m| m.is_primary).map(|m| m.widget_id().to_owned());
        }
        let label = |m: &MonitorDesc| {
            let (c, s) = self.local_config.widgets_for(m.widget_id(), m.is_primary);
            let on = if self.stats_tab { s.enabled } else { c.enabled };
            let primary = if m.is_primary { " (Primary)" } else { "" };
            format!("Display {}{primary} · {}", m.index + 1, if on { "On" } else { "Off" })
        };
        let selected = self.known_monitors.iter().find(|m| Some(m.widget_id()) == target.as_deref());
        let enabled = self.known_monitors.iter().filter(|m| {
            let (c, s) = self.local_config.widgets_for(m.widget_id(), m.is_primary);
            if self.stats_tab { s.enabled } else { c.enabled }
        }).count();
        let all = format!("All Displays · {enabled}/{} on", self.known_monitors.len());
        let mut copy = false;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.;
            egui::ComboBox::from_id_salt(("widget-display", tab))
                .width(208.)
                .selected_text(selected.map_or_else(|| all.clone(), label))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut target, None, &all);
                    for m in &self.known_monitors {
                        ui.selectable_value(&mut target, Some(m.widget_id().to_owned()), label(m));
                    }
                });
            if target.is_some() {
                copy = ui.small_button("Copy to all")
                    .on_hover_text("Replace settings for this widget on every display").clicked();
            } else {
                ui.label(RichText::new("Edits apply to every display").size(11.).color(TEXT_MUTED));
            }
        });
        self.widget_targets[tab].clone_from(&target);
        if reset && !self.stats_tab && target.is_none() {
            self.reset_clock();
        }
        let config = &mut self.local_config;
        if reset {
            match (&target, self.stats_tab) {
                (Some(id), true) => { config.display_stats.remove(id); }
                (Some(id), false) => { config.display_clocks.remove(id); }
                (None, true) => config.apply_stats_to_all(Default::default()),
                (None, false) => {}
            }
        }
        let (mut clock, mut stats) = if let Some(id) = &target {
            let primary = self.known_monitors.iter().any(|m| m.widget_id() == id && m.is_primary);
            config.widgets_for(id, primary)
        } else {
            let mut c = config.clock;
            let mut s = config.stats;
            // An indeterminate scope starts off so the next click means "enable everywhere".
            if !self.known_monitors.is_empty() {
                c.enabled = self.known_monitors.iter().all(|m| config.widgets_for(m.widget_id(), m.is_primary).0.enabled);
                s.enabled = self.known_monitors.iter().all(|m| config.widgets_for(m.widget_id(), m.is_primary).1.enabled);
            }
            (c, s)
        };
        if previous != target || reset {
            self.clock_hex.restore(clock.color);
            self.clock_preview = None;
        }
        let before = (clock, stats);
        ui.push_id(("widget-editor", tab, &target), |ui| {
            if self.stats_tab {
                self.stats_stage(ui, width, clock, &mut stats);
            } else {
                self.clock_stage(ui, width, &mut clock);
            }
        });
        if copy || before != (clock, stats) {
            let cfg = &mut self.local_config;
            match (target.filter(|_| !copy), self.stats_tab) {
                (Some(id), true) => { cfg.display_stats.insert(id, stats); }
                (Some(id), false) => { cfg.display_clocks.insert(id, clock); }
                (None, true) => {
                    if !reset && !copy && stats.enabled == before.1.enabled {
                        cfg.stats = crate::engine::stats::Stats { enabled: cfg.stats.enabled, ..stats };
                        for v in cfg.display_stats.values_mut() {
                            *v = crate::engine::stats::Stats { enabled: v.enabled, ..stats };
                        }
                    } else { cfg.apply_stats_to_all(stats); }
                }
                (None, false) => {
                    if !reset && !copy && clock.enabled == before.0.enabled {
                        cfg.clock = ClockConfig { enabled: cfg.clock.enabled, ..clock };
                        for v in cfg.display_clocks.values_mut() {
                            *v = ClockConfig { enabled: v.enabled, ..clock };
                        }
                    } else { cfg.apply_clock_to_all(clock); }
                }
            }
        }
        if reset || copy || before != (clock, stats) {
            self.schedule_live_config_push(reset || copy || !ui.input(|i| i.pointer.primary_down()));
        }
    }

    fn clock_stage(&mut self, ui: &mut egui::Ui, width: f32, c: &mut ClockConfig) {
        // Keep the last Appearance control clear of the scroll fade on laptop screens.
        let height_cap = (ui.ctx().content_rect().height() - 630.).clamp(106., 390.);
        self.clock_preview(ui, (width * 0.29).clamp(106., height_cap), *c, None);
        Frame::new()
            .fill(BG_CARD)
            .corner_radius(12)
            .stroke(Stroke::new(1., BORDER_SUBTLE))
            .inner_margin(14)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing = Vec2::new(6., 3.);
                animated_toggle_row(
                    ui,
                    "clock_enabled",
                    &mut c.enabled,
                    "Enable Desktop Clock",
                    "Show local time and date over your wallpaper.",
                );
            });
        let draft = &mut self.clock_hex;
        if width >= 1000. {
            ui.columns(3, |cols| {
                card(&mut cols[0], "Style & time", 285., |ui| typography(ui, c));
                card(&mut cols[1], "Placement", 285., |ui| placement(ui, c));
                card(&mut cols[2], "Appearance", 285., |ui| {
                    appearance(ui, c, draft)
                });
            });
        } else if width >= 590. {
            ui.columns(2, |cols| {
                card(&mut cols[0], "Style & time", 357., |ui| {
                    typography(ui, c);
                    ui.add_space(6.);
                    appearance(ui, c, draft);
                });
                card(&mut cols[1], "Placement", 357., |ui| {
                    placement(ui, c);
                    ui.add_space(6.);
                    caption(ui, "Fine adjustment");
                    ui.label(RichText::new("Drag a percentage or click to type. The clock stays inside each display.").size(12.).color(TEXT_MUTED));
                });
            });
        } else {
            card(ui, "Style & time", 0., |ui| typography(ui, c));
            card(ui, "Placement", 0., |ui| placement(ui, c));
            card(ui, "Appearance", 0., |ui| appearance(ui, c, draft));
        }
        #[cfg(test)]
        if std::env::var_os("OURWALLPAPER_CLOCK_SHOTS").is_some()
            && self.test_mode == UiTestMode::Stress
            && (610.0..635.).contains(&width)
            && ui.clip_rect().height() >= 700.
        {
            assert!(
                ui.min_rect().height() <= ui.clip_rect().height() + 1.,
                "clock controls clipped: {:?}",
                ui.min_rect()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::thumbnail::{readback_texture_rgba, with_test_device};
    use eframe::{App, egui_wgpu};

    #[test]
    fn hex_edits_never_commit_partial_or_invalid_input() {
        let mut d = HexDraft::default();
        let mut c = [1, 2, 3];
        d.sync(c);
        for bad in [
            "",
            "#",
            "#f",
            "#12345",
            "#1234567",
            "112233",
            "#+12345",
            "#xxaa88",
            "#é12aa",
            "＃FFAA00",
            "#00 000",
        ] {
            d.text = bad.into();
            assert!(!d.apply(&mut c));
            d.sync(c);
            assert_eq!(c, [1, 2, 3]);
            assert_eq!(d.text, bad);
        }
        d.text = "  #aA01fF\r\n".into();
        assert!(d.apply(&mut c));
        assert_eq!(c, [170, 1, 255]);
        d.restore(c);
        assert_eq!(d.text, "#AA01FF");
        d.text = "#d".into();
        d.sync([3, 2, 1]);
        assert_eq!(d.text, "#030201");
    }

    #[test]
    fn clock_and_settings_have_distinct_guarded_shortcuts() {
        for (key, view) in [
            (egui::Key::Num4, ActiveView::Clock),
            (egui::Key::Num5, ActiveView::Settings),
        ] {
            let events = [egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::CTRL,
            }];
            assert_eq!(workspace_shortcut(&events, false), Some(view));
            assert_eq!(workspace_shortcut(&events, true), None);
        }
    }

    #[test]
    fn rapid_clock_changes_send_the_latest_snapshot() {
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(egui::Context::default()),
            UiTestMode::Stress,
            new_smoke_state(),
            Arc::new(AtomicBool::new(true)),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        app.ipc_tx = tx;
        app.last_config_push = Instant::now();
        for x in 0..100 {
            app.local_config.clock.offset_x = x;
            app.schedule_live_config_push(false);
        }
        app.schedule_live_config_push(true);
        let UiIpcCmd::UpdateConfig { config, seq } = rx.try_iter().last().unwrap() else {
            panic!()
        };
        assert_eq!(config.clock.offset_x, 99);
        assert_eq!(seq, app.mutation_seq);
        assert!(!app.pending_config_push);
    }

    #[test]
    fn reset_clears_invalid_draft_and_only_changes_clock() {
        let ctx = egui::Context::default();
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(ctx),
            UiTestMode::Stress,
            new_smoke_state(),
            Arc::new(AtomicBool::new(true)),
        );
        app.local_config.clock = ClockConfig::default();
        let initial = serde_json::to_value(&app.local_config).unwrap();
        app.local_config.clock.enabled = true;
        app.local_config.clock.color = [1, 2, 3];
        app.clock_hex.text = "#1".into();
        app.reset_clock();
        assert_eq!(app.clock_hex.text, "#FFFFFF");
        assert_eq!(initial, serde_json::to_value(&app.local_config).unwrap());
    }

    #[test]
    fn clock_and_settings_fit_and_render_at_native_sizes() {
        let ctx = egui::Context::default();
        apply_studio_theme(&ctx);
        let mut frame = eframe::Frame::_new_kittest();
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(ctx.clone()),
            UiTestMode::Stress,
            new_smoke_state(),
            Arc::new(AtomicBool::new(true)),
        );
        app.focused_once = true;
        app.local_config.clock.enabled = true;
        with_test_device(|device, queue| {
            let format = wgpu::TextureFormat::Rgba8Unorm;
            let mut painter = egui_wgpu::Renderer::new(device, format, Default::default());
            let thumbs =
                crate::engine::thumbnail::render_builtin_shader_thumbnails(device, queue).unwrap();
            for (name, data) in thumbs {
                // Exercise poster contrast over a dark scene, warm midtones and a bright sky.
                if name == DEFAULT_WALLPAPER_ID {
                    for i in 1..=6 {
                        let mut pixels = data.clone();
                        let tint = [[164, 64, 26], [4, 26, 43], [230, 223, 210]][(i - 1) % 3];
                        for px in pixels.as_chunks_mut::<4>().0 {
                            for channel in 0..3 {
                                px[channel] =
                                    px[channel].saturating_mul(3).saturating_add(tint[channel]);
                            }
                        }
                        let img = ColorImage::from_rgba_unmultiplied([640, 360], &pixels);
                        let tex =
                            ctx.load_texture(format!("poster {i}"), img, TextureOptions::LINEAR);
                        app.ambient
                            .record(&tex, &pixels, &app.thumbnails, &app.discover_thumbs);
                        app.discover_thumbs.insert(format!("stress_{i}"), tex);
                    }
                }
                let image = ColorImage::from_rgba_unmultiplied([640, 360], &data);
                app.thumbnails.insert(
                    name,
                    ctx.load_texture("clock background", image, TextureOptions::LINEAR),
                );
            }
            let mut tick = 0;
            let capture = std::env::var_os("OURWALLPAPER_CLOCK_SHOTS").is_some();
            let scales = if capture {
                &[100, 125, 150][..]
            } else {
                &[100][..]
            };
            for &(tab, palette, stats, section) in &[
                (ActiveView::Clock, false, false, None),
                (ActiveView::Clock, false, true, None),
                (
                    ActiveView::Settings,
                    false,
                    false,
                    Some(SettingsSection::General),
                ),
                (
                    ActiveView::Settings,
                    false,
                    false,
                    Some(SettingsSection::Performance),
                ),
                (
                    ActiveView::Settings,
                    false,
                    false,
                    Some(SettingsSection::Schedule),
                ),
                (
                    ActiveView::Settings,
                    false,
                    false,
                    Some(SettingsSection::Hotkeys),
                ),
                (ActiveView::Library, false, false, None),
                (ActiveView::AddWallpaper, false, false, None),
                (ActiveView::Discover, false, false, None),
                (ActiveView::Library, true, false, None),
            ] {
                app.stats_tab = stats;
                if capture && tab == ActiveView::Clock && app.known_monitors.len() > 1 {
                    let secondary = app.known_monitors[1].widget_id().to_owned();
                    app.widget_targets = [Some(secondary.clone()), Some(app.known_monitors[0].widget_id().to_owned())];
                    app.local_config.display_clocks.insert(secondary, ClockConfig {
                        enabled: true, color: [164, 228, 255], ..Default::default()
                    });
                    app.local_config.clock.enabled = false;
                }
                app.local_config.stats.enabled = true;
                app.local_config.stats.sync_color = false;
                app.local_config.stats.color = [164, 228, 255];
                app.local_config.shortcuts.enabled = true;
                app.local_config.schedule.enabled = true;
                app.local_config.schedule.night.override_color = true;
                app.local_config.schedule.dim_percent = 15;
                app.local_config.schedule.day.wallpaper = "stress_custom_1".into();
                if palette {
                    app.open_command_palette();
                }
                for &dpi in scales {
                    let scale = dpi as f32 / 100.;
                    if tab == ActiveView::Library {
                        let id = "stress_custom_1";
                        app.local_config.active_wallpaper = id.to_owned();
                        app.selected_monitor = None;
                        let mut tuning = app.local_config.effective_tuning_for(id);
                        tuning.framing = crate::config::Framing {
                            x: 0.68,
                            y: 0.36,
                            zoom: 1.35,
                        };
                        app.local_config.set_tuning_for(id, tuning);
                        let thumb = app.discover_thumbs["stress_1"].clone();
                        app.thumbnails.insert(id.to_owned(), thumb);
                    }
                    app.view = tab;
                    for [w, h] in [[960_u32, 640_u32], [1180, 740], [2560, 1440]] {
                        let mut shapes = Vec::new();
                        for pass in 0..12 {
                            if pass == 1
                                && let Some(target) = section
                            {
                                app.settings_jump_target = Some(target);
                                app.settings_jump_highlight = target;
                            }
                            tick += 1;
                            // Exercise the real inspector scroll path on shorter windows.
                            let mut events = Vec::new();
                            if tab == ActiveView::Library
                                && !palette
                                && h < 800
                                && dpi == 125
                                && pass == 3
                            {
                                events.push(egui::Event::PointerMoved(egui::pos2(
                                    w as f32 - 60.,
                                    200.,
                                )));
                                events.push(egui::Event::MouseWheel {
                                    unit: egui::MouseWheelUnit::Point,
                                    delta: Vec2::new(0., -310.),
                                    phase: egui::TouchPhase::Move,
                                    source: egui::MouseWheelSource::Unknown,
                                    modifiers: Default::default(),
                                });
                            }
                            let mut input = egui::RawInput {
                                events,
                                screen_rect: Some(Rect::from_min_size(
                                    egui::Pos2::ZERO,
                                    Vec2::new(w as f32, h as f32),
                                )),
                                time: Some(tick as f64 / 5.),
                                ..Default::default()
                            };
                            input
                                .viewports
                                .get_mut(&egui::ViewportId::ROOT)
                                .unwrap()
                                .native_pixels_per_point = Some(scale);
                            let mut output = ctx.run_ui(input, |ui| app.ui(ui, &mut frame));
                            assert!((output.pixels_per_point - scale).abs() < 0.01);
                            for (id, deltas) in &output.textures_delta.set {
                                for delta in deltas {
                                    painter.update_texture(device, queue, *id, delta);
                                }
                            }
                            for id in &output.textures_delta.free {
                                painter.free_texture(id);
                            }
                            output.textures_delta.clear();
                            shapes = output.shapes;
                        }
                        assert!(
                            app.last_stage_content_right <= app.last_stage_viewport_right + 1.,
                            "{tab:?} {section:?} stats={stats} {w}x{h} dpi={dpi} {} > {}",
                            app.last_stage_content_right,
                            app.last_stage_viewport_right
                        );
                        for pane in [
                            app.last_left_rect,
                            app.last_center_rect,
                            app.last_right_rect,
                        ] {
                            assert!(
                                pane.top() >= 39. && pane.bottom() <= h as f32 + 1.,
                                "{tab:?}: {pane:?}"
                            );
                        }
                        assert!(app.last_right_rect.width() >= 299.);
                        assert_eq!(app.clock_preview.is_some(), tab == ActiveView::Clock);
                        if tab == ActiveView::Settings {
                            assert!(!app.last_settings_card_rects.is_empty());
                            assert!(
                                app.last_settings_card_rects
                                    .iter()
                                    .all(|(name, _, _)| !name.contains("Clock"))
                            );
                        }
                        let Some(dir) = std::env::var_os("OURWALLPAPER_CLOCK_SHOTS") else {
                            continue;
                        };
                        let view = if stats {
                            "Stats".to_owned()
                        } else if let Some(page) = section {
                            format!("{page:?}")
                        } else if palette {
                            "Palette".to_string()
                        } else {
                            format!("{tab:?}")
                        };
                        let name = format!("{view}-{w}x{h}-{dpi}.png");
                        let (w, h) = ((w as f32 * scale) as u32, (h as f32 * scale) as u32);
                        let screen = egui_wgpu::ScreenDescriptor {
                            size_in_pixels: [w, h],
                            pixels_per_point: scale,
                        };
                        let jobs = ctx.tessellate(shapes, scale);
                        let tex = device.create_texture(&wgpu::TextureDescriptor {
                            label: Some("Settings capture"),
                            size: wgpu::Extent3d {
                                width: w,
                                height: h,
                                depth_or_array_layers: 1,
                            },
                            mip_level_count: 1,
                            sample_count: 1,
                            dimension: wgpu::TextureDimension::D2,
                            format,
                            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                                | wgpu::TextureUsages::COPY_SRC,
                            view_formats: &[],
                        });
                        let view = tex.create_view(&Default::default());
                        let mut encoder = device.create_command_encoder(&Default::default());
                        queue.submit(painter.update_buffers(
                            device,
                            queue,
                            &mut encoder,
                            &jobs,
                            &screen,
                        ));
                        {
                            let mut pass = encoder
                                .begin_render_pass(&wgpu::RenderPassDescriptor {
                                    label: Some("Settings snapshot"),
                                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                        view: &view,
                                        resolve_target: None,
                                        depth_slice: None,
                                        ops: wgpu::Operations {
                                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                            store: wgpu::StoreOp::Store,
                                        },
                                    })],
                                    ..Default::default()
                                })
                                .forget_lifetime();
                            painter.render(&mut pass, &jobs, &screen);
                        }
                        let row = (4 * w).div_ceil(256) * 256;
                        let buf = device.create_buffer(&wgpu::BufferDescriptor {
                            label: None,
                            size: u64::from(row * h),
                            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                            mapped_at_creation: false,
                        });
                        let pixels =
                            readback_texture_rgba(device, queue, encoder, &tex, &buf, 4 * w, row)
                                .unwrap();
                        image::save_buffer(
                            std::path::PathBuf::from(dir).join(name),
                            &pixels,
                            w,
                            h,
                            image::ColorType::Rgba8,
                        )
                        .unwrap();
                    }
                }
            }
        });
    }
}
