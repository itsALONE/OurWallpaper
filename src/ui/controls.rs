use super::clock_card::{caption, choice};
use super::*;
use crate::automation::{ACTIONS, Period, Transition, TransitionStyle};

fn hint(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(12.).color(TEXT_MUTED));
}

fn card(ui: &mut egui::Ui, content: impl FnOnce(&mut egui::Ui)) -> egui::Response {
    Frame::new()
        .fill(BG_CARD)
        .corner_radius(12)
        .stroke(Stroke::new(1., BORDER_SUBTLE))
        .inner_margin(18)
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 4.).max(0.));
            ui.spacing_mut().item_spacing = Vec2::new(8., 7.);
            content(ui)
        })
        .response
}

fn time_editor(ui: &mut egui::Ui, start: &mut u16) -> [Rect; 2] {
    let (mut h, mut m) = (*start / 60, *start % 60);
    ui.spacing_mut().item_spacing.x = 3.;
    fn field(value: &mut u16, max: u16) -> egui::DragValue<'_> {
        egui::DragValue::new(value)
            .range(0..=max)
            .speed(0.15)
            .custom_formatter(|v, _| format!("{v:02.0}"))
    }
    // This row is right-aligned. Keep the input order chronological and the two
    // time fields in their own left-to-right layout, including on a narrow card.
    let rects = ui
        .allocate_ui_with_layout(
            Vec2::new(94., 20.),
            Layout::left_to_right(Align::Center),
            |ui| {
                let hours = ui.add(field(&mut h, 23)).on_hover_text("Hour · 00–23");
                caption(ui, ":");
                let minutes = ui.add(field(&mut m, 59)).on_hover_text("Minute · 00–59");
                [hours.rect, minutes.rect]
            },
        )
        .inner;
    *start = h * 60 + m;
    rects
}

fn period_ui(ui: &mut egui::Ui, title: &str, p: &mut Period, library: &[CustomWallpaper]) {
    ui.push_id(title, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(title)
                    .font(font_semibold(13.))
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                time_editor(ui, &mut p.start);
            });
        });
        let selected = library
            .iter()
            .find(|w| w.id == p.wallpaper)
            .map(|w| w.name.as_str())
            .or_else(|| find_builtin(&p.wallpaper).map(|b| b.name))
            .unwrap_or("Choose wallpaper");
        let width = ui.available_width().min(520.);
        egui::ComboBox::from_id_salt("wallpaper")
            .width(width)
            .truncate()
            .selected_text(selected)
            .show_ui(ui, |ui| {
                ui.set_max_width((width - 16.).max(80.));
                for sh in crate::engine::shaders::BUILTIN_SHADERS {
                    if ui.selectable_label(p.wallpaper == sh.id, sh.name).clicked() {
                        p.wallpaper = sh.id.into()
                    }
                }
                for w in library {
                    if ui
                        .add(egui::Button::selectable(p.wallpaper == w.id, &w.name).truncate())
                        .on_hover_text(&w.name)
                        .clicked()
                    {
                        p.wallpaper.clone_from(&w.id);
                    }
                }
            })
            .response
            .on_hover_text(selected);
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut p.override_color, "Override clock color");
            if p.override_color {
                ui.color_edit_button_srgb(&mut p.color);
            }
        });
    });
}

impl ControlPanelApp {
    pub(super) fn transition_control(&mut self, ui: &mut egui::Ui) -> bool {
        let t = &mut self.local_config.transition;
        let old = *t;
        choice(
            ui,
            "Wallpaper transition",
            t,
            &[
                (Transition::Off, "Instant"),
                (Transition::Fast, "Fast (0.4s)"),
                (Transition::Smooth, "Smooth (0.8s)"),
                (Transition::Cinematic, "Cinematic (1.4s)"),
            ],
        );
        let mut changed = old != *t;
        if *t != Transition::Off {
            ui.add_space(4.0);
            let style = &mut self.local_config.transition_style;
            let old_style = *style;
            choice(
                ui,
                "Transition style",
                style,
                &[
                    (TransitionStyle::Crossfade, TransitionStyle::Crossfade.label()),
                    (TransitionStyle::BlurDissolve, TransitionStyle::BlurDissolve.label()),
                ],
            );
            changed |= old_style != *style;
        }
        changed
    }

    pub(super) fn automation_cards(&mut self, ui: &mut egui::Ui, jump: Option<SettingsSection>) {
        let c = &mut self.local_config;
        let s = &mut c.schedule;
        let old = s.clone();
        let keys = &mut c.shortcuts;
        let previous = *keys;
        let width = ui.available_width();
        let schedule = card(ui, |ui| {
            animated_toggle_row(
                ui,
                "schedule",
                &mut s.enabled,
                "Day / Night Schedule",
                "Use Windows local time. Auto-Cycle waits while this is on.",
            );
            ui.add_space(2.);
            if ui.available_width() >= 540. {
                ui.columns(2, |cols| {
                    period_ui(
                        &mut cols[0],
                        "Day wallpaper",
                        &mut s.day,
                        &c.custom_wallpapers,
                    );
                    period_ui(
                        &mut cols[1],
                        "Night wallpaper",
                        &mut s.night,
                        &c.custom_wallpapers,
                    );
                });
            } else {
                period_ui(ui, "Day wallpaper", &mut s.day, &c.custom_wallpapers);
                ui.add_space(4.);
                period_ui(ui, "Night wallpaper", &mut s.night, &c.custom_wallpapers);
            }
            ui.add_space(2.);
            inspector_divider(ui);
            ui.horizontal_wrapped(|ui| {
                caption(ui, "Target");
                if compact_segment_pill(ui, "schedule_all", "All Displays", s.monitor.is_none())
                    .clicked()
                {
                    s.monitor = None
                }
                if c.monitor_layout == MonitorLayout::PerMonitor {
                    for (i, m) in self.known_monitors.iter().enumerate() {
                        let label = format!("Display {}", m.index + 1);
                        if compact_segment_pill(
                            ui,
                            ("schedule_display", i),
                            &label,
                            s.monitor.as_ref() == Some(&m.device_name),
                        )
                        .on_hover_text(format!(
                            "{} × {}{}",
                            m.width,
                            m.height,
                            if m.is_primary { " · Primary" } else { "" }
                        ))
                        .clicked()
                        {
                            s.monitor = Some(m.device_name.clone());
                        }
                    }
                }
            });
            ui.horizontal(|ui| {
                caption(ui, "Night dimming");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.visuals_mut().override_text_color = Some(ACCENT_CYAN);
                    ui.add(
                        egui::DragValue::new(&mut s.dim_percent)
                            .range(0..=50)
                            .suffix("%"),
                    );
                });
            });
            let mut dim = f32::from(s.dim_percent);
            studio_slider(
                ui,
                "schedule_dim",
                &mut dim,
                0.,
                50.,
                Some(1.),
                Some(0.),
                ACCENT_INDIGO,
                ACCENT_CYAN,
            );
            s.dim_percent = dim.round() as u8;
            if s.day.start == s.night.start {
                ui.colored_label(
                    STUDIO_AMBER,
                    "Choose different start times to activate the schedule.",
                );
            } else if s.monitor.as_ref().is_some_and(|name| {
                c.monitor_layout == MonitorLayout::SpanAll
                    || !self.known_monitors.iter().any(|m| &m.device_name == name)
            }) {
                ui.colored_label(
                    STUDIO_AMBER,
                    "Target unavailable. Select All Displays or reconnect the display.",
                );
            } else if let Some(t) = &self.telemetry {
                hint(ui, &t.schedule_status);
            }
        });
        if jump == Some(SettingsSection::Schedule) {
            schedule.scroll_to_me(Some(Align::TOP));
        }
        self.last_settings_card_rects
            .push(("Day / Night", schedule.rect, width));
        ui.add_space(12.);
        let hotkeys = card(ui, |ui| {
            animated_toggle_row(
                ui,
                "shortcuts",
                &mut keys.enabled,
                "Global Hotkeys",
                "Use Ctrl + Alt plus a letter or number, even when Studio is closed.",
            );
            if !keys.enabled {
                return;
            }
            for (i, action) in ACTIONS.iter().enumerate() {
                ui.horizontal_wrapped(|ui| {
                    caption(ui, action);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        egui::ComboBox::from_id_salt(("hotkey", i))
                            .width(56.)
                            .height(190.)
                            .selected_text(keys.keys[i].to_string())
                            .show_ui(ui, |ui| {
                                for ch in ('A'..='Z').chain('0'..='9') {
                                    let used = keys
                                        .keys
                                        .iter()
                                        .enumerate()
                                        .any(|(j, &v)| j != i && v.eq_ignore_ascii_case(&ch));
                                    ui.add_enabled_ui(!used, |ui| {
                                        ui.selectable_value(&mut keys.keys[i], ch, ch.to_string())
                                    });
                                }
                            });
                        caption(ui, "Ctrl + Alt +");
                    });
                });
                if self
                    .telemetry
                    .as_ref()
                    .is_some_and(|t| t.config.shortcuts == *keys && t.shortcut_issues[i])
                {
                    ui.colored_label(STUDIO_AMBER, "Shortcut unavailable. Choose another key.");
                }
            }
        });
        if jump == Some(SettingsSection::Hotkeys) {
            hotkeys.scroll_to_me(Some(Align::TOP));
        }
        self.last_settings_card_rects
            .push(("Hotkeys", hotkeys.rect, width));
        if old != *s || previous != *keys {
            self.schedule_live_config_push(!ui.input(|i| i.pointer.primary_down()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_aligned_start_times_keep_hours_on_the_left() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            for mut start in [360, 1080, 1439] {
                let expected = start;
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let [hours, minutes] = time_editor(ui, &mut start);
                    assert!(hours.right() < minutes.left());
                    assert_eq!(start, expected);
                });
            }
        });
        output.textures_delta.clear();
    }
}
