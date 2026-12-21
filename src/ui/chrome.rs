//! The client covers the whole window. Windows handles non-client gestures,
//! and winit's undecorated WM_NCCALCSIZE uses the monitor work area on maximize.
use super::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::ScreenToClient,
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GetClientRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT,
            HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IsZoomed, WM_NCDESTROY, WM_NCHITTEST,
        },
    },
};

const HEIGHT: f32 = 40.;
const BUTTON: f32 = 46.;
const EDGE: f32 = 5.;

fn hit(point: egui::Pos2, size: Vec2, maximized: bool) -> u32 {
    if !maximized {
        let left = point.x < EDGE;
        let right = point.x >= size.x - EDGE;
        if point.y < EDGE {
            return if left {
                HTTOPLEFT
            } else if right {
                HTTOPRIGHT
            } else {
                HTTOP
            };
        }
        if point.y >= size.y - EDGE {
            return if left {
                HTBOTTOMLEFT
            } else if right {
                HTBOTTOMRIGHT
            } else {
                HTBOTTOM
            };
        }
        if left {
            return HTLEFT;
        }
        if right {
            return HTRIGHT;
        }
    }
    if point.y < HEIGHT && point.x < size.x - 3. * BUTTON {
        HTCAPTION
    } else {
        HTCLIENT
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: Installed on this frame's own UI thread. No borrowed state survives a frame.
    // The only reference data is the effective pixels-per-point scalar.
    unsafe {
        if msg == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(window_proc), id);
        } else if msg == WM_NCHITTEST {
            let mut rect = RECT::default();
            let mut p = POINT {
                x: lp.0 as i16 as i32,
                y: (lp.0 >> 16) as i16 as i32,
            };
            let scale = f32::from_bits(data as u32);
            if GetClientRect(hwnd, &mut rect).is_ok()
                && ScreenToClient(hwnd, &mut p).as_bool()
                && p.x >= 0
                && p.x < rect.right
                && p.y >= 0
                && p.y < rect.bottom
                && scale > 0.
            {
                let pos = pos2(p.x as f32 / scale, p.y as f32 / scale);
                let size = Vec2::new(rect.right as f32, rect.bottom as f32) / scale;
                return LRESULT(hit(pos, size, IsZoomed(hwnd).as_bool()) as isize);
            }
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }
}

#[derive(Default)]
pub(super) struct Chrome {
    attached: Option<(isize, u32)>,
}

impl Chrome {
    pub(super) fn attach(&mut self, frame: &eframe::Frame, ctx: &egui::Context) {
        let Ok(handle) = frame.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(win) = handle.as_raw() else {
            return;
        };
        let key = (win.hwnd.get(), ctx.pixels_per_point().to_bits());
        if self.attached == Some(key) {
            return;
        }
        // SAFETY: the HWND comes from this live frame. Reusing the same ID updates the scale.
        let ok = unsafe {
            SetWindowSubclass(
                HWND(key.0 as *mut _),
                Some(window_proc),
                0x4f57,
                key.1 as usize,
            )
        };
        if ok.as_bool() {
            self.attached = Some(key);
        } else {
            log::warn!("Native frame hit testing unavailable, using OS decorations");
            ctx.send_viewport_cmd(ViewportCommand::Decorations(true));
        }
    }
}

pub(super) fn draw(ui: &mut egui::Ui, emblem: &TextureHandle, exit_to_tray: bool) {
    egui::Panel::top("studio_chrome")
        .resizable(false)
        .exact_size(HEIGHT)
        .show_separator_line(false)
        .frame(Frame::new().fill(BG_LEFT_RAIL))
        .show(ui, |ui| {
            let bar = ui.max_rect();
            let painter = ui.painter();
            let mid = bar.center().y;
            let left = bar.left();
            painter.image(
                emblem.id(),
                Rect::from_center_size(pos2(left + 25., mid), Vec2::splat(21.)),
                Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
                Color32::WHITE,
            );
            let title = painter.text(
                pos2(left + 44., mid),
                Align2::LEFT_CENTER,
                "OurWallpaper",
                font_semibold(13.),
                TEXT_PRIMARY,
            );
            let v = painter.layout_no_wrap(
                format!("STUDIO · v{CURRENT_VERSION}"),
                font_semibold(9.5),
                TEXT_SECONDARY,
            );
            let badge = Rect::from_min_size(
                pos2(title.right() + 10., mid - 9.),
                Vec2::new(v.size().x + 15., 18.),
            );
            painter.rect_filled(badge, 6., Color32::from_white_alpha(12));
            painter.rect_stroke(
                badge,
                6.,
                Stroke::new(1., BORDER_SUBTLE),
                StrokeKind::Inside,
            );
            painter.galley(badge.center() - v.size() * 0.5, v, TEXT_SECONDARY);
            painter.hline(
                bar.x_range(),
                bar.bottom() - 0.5,
                Stroke::new(1., BORDER_SUBTLE),
            );

            let max = ui.input(|i| i.viewport().maximized.unwrap_or(false));
            for (index, label, cmd) in [
                if exit_to_tray {
                    (3, "Minimize to tray", ViewportCommand::Close)
                } else {
                    (3, "Minimize", ViewportCommand::Minimized(true))
                },
                (
                    2,
                    if max { "Restore" } else { "Maximize" },
                    ViewportCommand::Maximized(!max),
                ),
                (1, "Close", ViewportCommand::Close),
            ] {
                let r = Rect::from_min_size(
                    pos2(bar.right() - BUTTON * index as f32, bar.top()),
                    Vec2::new(BUTTON, HEIGHT),
                );
                let response = ui.interact(r, ui.scope_id().with(index), Sense::click());
                let hot = response.hovered() || response.has_focus();
                if hot {
                    painter.rect_filled(
                        r,
                        0.,
                        if index == 1 {
                            Color32::from_rgb(208, 33, 51)
                        } else {
                            BG_CARD_HOVER
                        },
                    );
                }
                let c = r.center();
                let pen = Stroke::new(1.15, if hot { Color32::WHITE } else { TEXT_SECONDARY });
                match index {
                    3 => {
                        painter.hline(c.x - 5. ..=c.x + 5., c.y, pen);
                    }
                    2 => {
                        let box_rect =
                            Rect::from_center_size(c, Vec2::splat(if max { 9. } else { 11. }));
                        if max {
                            let back = box_rect.translate(Vec2::new(1.5, -1.5));
                            painter.line_segment([back.left_top(), back.right_top()], pen);
                            painter.line_segment([back.right_top(), back.right_bottom()], pen);
                        }
                        let front = if max {
                            box_rect.translate(Vec2::new(-1.5, 1.5))
                        } else {
                            box_rect
                        };
                        painter.rect_stroke(front, 1., pen, StrokeKind::Inside);
                    }
                    _ => {
                        for d in [Vec2::new(5., 5.), Vec2::new(5., -5.)] {
                            painter.line_segment([c - d, c + d], pen);
                        }
                    }
                }
                if response.clicked() {
                    ui.ctx().send_viewport_cmd(cmd);
                }
                response.on_hover_text(label);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caption_and_buttons_keep_distinct_hit_targets() {
        for size in [
            Vec2::new(960., 640.),
            Vec2::new(1180., 740.),
            Vec2::new(2560., 1440.),
        ] {
            for max in [true, false] {
                assert_eq!(hit(pos2(200., 20.), size, max), HTCAPTION);
                for x in [23., 69., 115.] {
                    assert_eq!(hit(pos2(size.x - x, 20.), size, max), HTCLIENT);
                }
                assert_eq!(hit(pos2(200., HEIGHT), size, max), HTCLIENT);
            }
        }
    }
    #[test]
    fn edges_follow_dpi_and_disable_on_maximize() {
        for dpi in [1.0_f32, 1.25, 1.5] {
            let size = Vec2::new(960., 640.);
            for (x, y, zone) in [
                (2., 2., HTTOPLEFT),
                (958., 2., HTTOPRIGHT),
                (2., 638., HTBOTTOMLEFT),
                (958., 638., HTBOTTOMRIGHT),
                (300., 2., HTTOP),
                (300., 638., HTBOTTOM),
                (2., 300., HTLEFT),
                (958., 300., HTRIGHT),
            ] {
                let p = pos2((x * dpi).round() / dpi, (y * dpi).round() / dpi);
                assert_eq!(hit(p, size, false), zone);
                assert!(matches!(hit(p, size, true), HTCLIENT | HTCAPTION));
            }
        }
    }
}
