use super::*;
use crate::config::Framing;

#[derive(Default)]
pub(super) struct Preview {
    last_sent: Option<Instant>,
    pub(super) queued: Option<(String, Framing)>,
    // Keep one lightweight request in flight even if the daemon is busy.
    busy: Arc<AtomicBool>,
    pub(super) pending: Option<Instant>,
}

impl ControlPanelApp {
    pub(super) fn preview_crop(&mut self, id: &str, framing: Framing) {
        self.pending_config_push = true;
        self.crop_preview.pending = Some(Instant::now());
        self.crop_preview.queued = Some((id.to_owned(), framing));
        self.send_queued_crop();
    }

    pub(super) fn send_queued_crop(&mut self) {
        let preview = &mut self.crop_preview;
        if preview.queued.is_none() {
            return;
        }
        if preview
            .last_sent
            .is_some_and(|t| t.elapsed() < Duration::from_millis(33))
            || preview.busy.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let Some((wallpaper_id, framing)) = preview.queued.take() else { return };
        preview.last_sent = Some(Instant::now());
        let _ = self.ipc_tx.send(UiIpcCmd::PreviewFraming {
            wallpaper_id,
            framing,
            busy: preview.busy.clone(),
        });
    }
}

fn focal_pad(ui: &mut egui::Ui, f: &mut Framing, width: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 76.), Sense::click_and_drag());
    let response = response
        .on_hover_cursor(CursorIcon::Crosshair)
        .on_hover_text("Drag to center a subject. Zoom in to move on an uncropped axis.");
    let area = rect.shrink(9.);
    if (response.is_pointer_button_down_on() || response.clicked() || response.dragged())
        && let Some(pos) = response.interact_pointer_pos()
    {
        let p = area.clamp(pos) - area.min;
        f.x = (p.x / area.width() * 100.).round() / 100.;
        f.y = (p.y / area.height() * 100.).round() / 100.;
    }
    let p = ui.painter();
    let active = response.hovered() || response.dragged();
    let stroke = Stroke::new(1., if active { ACCENT_CYAN } else { BORDER_PANEL });
    p.rect_filled(rect, 10., BG_STAGE);
    p.rect_stroke(rect, 10., stroke, StrokeKind::Inside);
    for step in 0..=4 {
        let t = step as f32 / 4.;
        let grid = Stroke::new(
            1.,
            Color32::from_white_alpha(if step == 2 { 34 } else { 14 }),
        );
        p.vline(area.left() + area.width() * t, area.y_range(), grid);
        p.hline(area.x_range(), area.top() + area.height() * t, grid);
    }
    let point = area.min + Vec2::new(f.x * area.width(), f.y * area.height());
    let guide = Stroke::new(1., ACCENT_CYAN.gamma_multiply(0.55));
    p.vline(point.x, area.y_range(), guide);
    p.hline(area.x_range(), point.y, guide);
    p.circle_filled(point, 10., ACCENT_CYAN.gamma_multiply(0.14));
    p.circle(
        point,
        6.5,
        selected_surface(ACCENT_CYAN),
        Stroke::new(1.5, ACCENT_CYAN),
    );
    p.circle_filled(point, 2.5, Color32::WHITE);
    response
}

fn percent(ui: &mut egui::Ui, name: &str, v: &mut f32) -> egui::Response {
    ui.visuals_mut().widgets.inactive.weak_bg_fill = BG_CARD_HOVER;
    ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1., BORDER_PANEL);
    let mut value = (*v * 100.).round();
    let r = ui.add(
        egui::DragValue::new(&mut value)
            .speed(0.5)
            .range(0.0..=100.)
            .fixed_decimals(0)
            .prefix(format!("{name} "))
            .suffix("%"),
    );
    if r.changed() {
        *v = value / 100.;
    }
    r.on_hover_text("Drag or click to enter a percentage")
}

/// Return true on a finished gesture. Keyboard edits are committed after idle.
pub(super) fn controls(ui: &mut egui::Ui, id: &str, f: &mut Framing) -> bool {
    let mut finished = false;
    ui.add_space(7.);
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Smart Crop")
                .font(font_semibold(12.2))
                .color(TEXT_SECONDARY),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if compact_segment_pill(ui, ("crop_reset", id), "Reset", false)
                .on_hover_text("Center the focal point and restore 1.00× zoom")
                .clicked()
            {
                *f = Framing::default();
                finished = true;
            }
        });
    });
    ui.add_space(3.);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.;
        let width = (ui.available_width() * 0.39).clamp(86., 130.);
        let pad = focal_pad(ui, f, width);
        finished |= pad.drag_stopped() || pad.clicked();
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.;
                ui.spacing_mut().interact_size.x = (ui.available_width() - 5.) * 0.5;
                finished |= percent(ui, "X", &mut f.x).drag_stopped();
                finished |= percent(ui, "Y", &mut f.y).drag_stopped();
            });
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Zoom")
                        .font(font_semibold(11.6))
                        .color(TEXT_SECONDARY),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("{:.2}×", f.zoom))
                            .font(font_tabular(11.6))
                            .color(ACCENT_CYAN),
                    );
                });
            });
            let slider = studio_slider(
                ui,
                ("crop_zoom", id),
                &mut f.zoom,
                1.,
                2.5,
                Some(0.01),
                None,
                ACCENT_INDIGO,
                ACCENT_CYAN,
            );
            finished |= slider.drag_stopped;
        });
    });
    finished
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn span_inspector_ignores_saved_per_display_selection() {
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(egui::Context::default()),
            UiTestMode::Stress, new_smoke_state(), Arc::new(AtomicBool::new(true)),
        );
        app.local_config.active_wallpaper = "panorama".into();
        app.local_config.per_monitor_wallpapers.insert("screen".into(), "portrait".into());
        app.selected_monitor = Some("screen".into());
        app.local_config.monitor_layout = MonitorLayout::PerMonitor;
        assert_eq!(app.current_active_wallpaper_id(), "portrait");
        app.local_config.monitor_layout = MonitorLayout::SpanAll;
        assert_eq!(app.current_active_wallpaper_id(), "panorama");
    }

    #[test]
    fn pad_captures_drag_beyond_its_edges_and_releases() {
        let ctx = egui::Context::default();
        let mut framing = Framing::default();
        let mut area = Rect::NOTHING;
        let mut frame = |events| {
            let mut stopped = false;
            let mut output = ctx.run_ui(egui::RawInput { events, ..Default::default() }, |ui| {
                let response = focal_pad(ui, &mut framing, 110.);
                stopped = response.drag_stopped();
                area = response.rect;
            });
            output.textures_delta.clear();
            (area, framing, stopped)
        };
        let (rect, _, _) = frame(vec![]);
        let at = rect.center();
        let button = |pos, pressed| egui::Event::PointerButton {
            pos, button: egui::PointerButton::Primary, pressed, modifiers: Default::default(),
        };
        frame(vec![egui::Event::PointerMoved(at), button(at, true)]);
        let end = rect.right_bottom() + Vec2::splat(40.);
        let (_, f, _) = frame(vec![egui::Event::PointerMoved(end)]);
        assert_eq!((f.x, f.y), (1., 1.));
        assert!(frame(vec![button(end, false)]).2);
    }

    #[test]
    fn rapid_framing_uses_one_inflight_preview_then_commits_latest() {
        let mut app = ControlPanelApp::new(
            &eframe::CreationContext::_new_kittest(egui::Context::default()),
            UiTestMode::Stress,
            new_smoke_state(),
            Arc::new(AtomicBool::new(true)),
        );
        let (tx, rx) = std::sync::mpsc::channel();
        app.ipc_tx = tx;
        let id = "stress_custom_1";
        let mut tuning = app.local_config.effective_tuning_for(id);
        for i in 0..=100 {
            tuning.framing.x = i as f32 / 100.;
            app.local_config.set_tuning_for(id, tuning);
            app.preview_crop(id, tuning.framing);
        }
        let UiIpcCmd::PreviewFraming {
            wallpaper_id,
            framing,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!()
        };
        let msg = IpcRequest::PreviewFraming {
            wallpaper_id,
            framing,
        };
        let bytes = serde_json::to_vec(&msg).unwrap();
        let IpcRequest::PreviewFraming {
            wallpaper_id,
            framing,
        } = serde_json::from_slice(&bytes).unwrap()
        else {
            panic!()
        };
        assert_eq!(wallpaper_id, id);
        assert_eq!(framing.x, 0.);
        app.crop_preview.pending = Some(Instant::now() - Duration::from_secs(1));
        app.flush_pending_config_push(true);
        assert!(rx.try_recv().is_err());
        app.flush_pending_config_push(false);
        let UiIpcCmd::UpdateConfig { config, .. } = rx.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(config.effective_tuning_for(id).framing.x, 1.);
        assert!(!app.pending_config_push);
        assert!(rx.try_recv().is_err());
    }
}
