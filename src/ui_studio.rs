use crate::config::{CustomWallpaperKind, infer_wallpaper_kind_from_path};
use crate::platform::win32_desktop::MonitorDesc;
use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily, FontId,
    Mesh, Order, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, TextureId, Vec2, epaint::Vertex,
    pos2,
};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

// Shared Deep Obsidian Studio Color Tokens (synchronized with ui.rs)
pub const STUDIO_CYAN: Color32 = Color32::from_rgb(160, 183, 255);
pub const STUDIO_EMERALD: Color32 = Color32::from_rgb(70, 208, 166);
pub const STUDIO_AMBER: Color32 = Color32::from_rgb(251, 191, 36);
pub const STUDIO_ROSE: Color32 = Color32::from_rgb(244, 63, 94);
pub const STUDIO_TEXT_PRIMARY: Color32 = Color32::from_rgb(244, 244, 245);
pub const STUDIO_TEXT_MUTED: Color32 = Color32::from_rgb(161, 161, 170);

pub const SEMIBOLD_FAMILY: &str = "studio_semibold";

#[inline]
pub fn font_semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(Arc::from(SEMIBOLD_FAMILY)))
}

#[inline]
pub fn font_tabular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

// =============================================================================
// 1. NATIVE WINDOWS 11 SYSTEM FONT LOADER (ZERO BINARY BLOAT)
// =============================================================================

#[derive(Debug, Clone, Default)]
pub struct LoadedFontReport {
    pub primary_ui: Option<String>,
    pub semibold_ui: Option<String>,
    pub tabular_mono: Option<String>,
    pub unicode_fallbacks: Vec<String>,
}

/// Load crisp native Windows 11 system fonts (`SegUIVar.ttf` / `segoeui.ttf`, `seguisb.ttf`,
/// `CascadiaMono.ttf` / `consola.ttf`, plus Arabic/Symbol/CJK fallbacks) directly from disk
/// so the release binary stays lean (< 20 MB) while replacing stock Ubuntu-Light completely.
pub fn load_windows_studio_fonts() -> (FontDefinitions, LoadedFontReport) {
    let win_dir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    load_windows_studio_fonts_from_dir(&win_dir.join("Fonts"))
}

pub fn load_windows_studio_fonts_from_dir(fonts_dir: &Path) -> (FontDefinitions, LoadedFontReport) {
    let mut defs = FontDefinitions::default();
    let mut report = LoadedFontReport::default();

    let try_insert = |defs: &mut FontDefinitions, key: &str, filename: &str| -> bool {
        let path = fonts_dir.join(filename);
        let Ok(bytes) = std::fs::read(&path) else {
            return false;
        };
        // Check face zero (including TTCs) before letting egui cache the family.
        if ab_glyph::FontRef::try_from_slice(&bytes).is_err() {
            log::warn!("Skipping invalid Studio font {filename}");
            return false;
        }
        let face = Arc::new(FontData::from_owned(bytes));
        // epaint also uses its own shaper. Exercise its lazy face installation
        // in isolation so a parser disagreement cannot poison the live context.
        let mut probe = FontDefinitions::empty();
        probe.font_data.insert(key.into(), face.clone());
        probe.families.insert(FontFamily::Proportional, vec![key.into()]);
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut fonts = egui::epaint::text::Fonts::new(Default::default(), probe);
            fonts.has_glyph(&FontId::proportional(14.0), 'A')
        })).is_err() {
            log::warn!("Skipping unsupported Studio font {filename}");
            return false;
        }
        defs.font_data
            .insert(key.to_string(), face);
        true
    };

    // Primary UI proportional face: Windows 11 Segoe UI Variable -> classic Segoe UI -> Arial
    let mut prop_chain: Vec<String> = Vec::new();
    let mut has_segoe_var = false;
    if try_insert(&mut defs, "win_ui_primary", "SegUIVar.ttf") {
        prop_chain.push("win_ui_primary".to_string());
        report.primary_ui = Some("SegUIVar.ttf".to_string());
        has_segoe_var = true;
    } else if try_insert(&mut defs, "win_ui_primary", "segoeui.ttf") {
        prop_chain.push("win_ui_primary".to_string());
        report.primary_ui = Some("segoeui.ttf".to_string());
    } else if try_insert(&mut defs, "win_ui_primary", "arial.ttf") {
        prop_chain.push("win_ui_primary".to_string());
        report.primary_ui = Some("arial.ttf".to_string());
    }

    // Dedicated Semibold face for headings, card titles & active pills
    let mut semi_chain: Vec<String> = Vec::new();
    if try_insert(&mut defs, "win_ui_semibold", "seguisb.ttf") {
        semi_chain.push("win_ui_semibold".to_string());
        report.semibold_ui = Some("seguisb.ttf".to_string());
    } else if try_insert(&mut defs, "win_ui_semibold", "segoeuib.ttf") {
        semi_chain.push("win_ui_semibold".to_string());
        report.semibold_ui = Some("segoeuib.ttf".to_string());
    } else if !prop_chain.is_empty() {
        semi_chain.push(prop_chain[0].clone());
    }

    // Tabular monospace face for live FPS, MB/s, resolutions, percentages & counters
    let mut mono_chain: Vec<String> = Vec::new();
    if try_insert(&mut defs, "win_mono_tabular", "CascadiaMono.ttf") {
        mono_chain.push("win_mono_tabular".to_string());
        report.tabular_mono = Some("CascadiaMono.ttf".to_string());
    } else if try_insert(&mut defs, "win_mono_tabular", "consola.ttf") {
        mono_chain.push("win_mono_tabular".to_string());
        report.tabular_mono = Some("consola.ttf".to_string());
    }

    // Unicode / Arabic / Cyrillic / Symbol / CJK fallbacks (keep small & fast on startup)
    let mut fallback_keys: Vec<String> = Vec::new();
    if has_segoe_var && try_insert(&mut defs, "win_fb_segoe", "segoeui.ttf") {
        fallback_keys.push("win_fb_segoe".to_string());
        report.unicode_fallbacks.push("segoeui.ttf".to_string());
    }
    if try_insert(&mut defs, "win_fb_symbol", "seguisym.ttf") {
        fallback_keys.push("win_fb_symbol".to_string());
        report.unicode_fallbacks.push("seguisym.ttf".to_string());
    }
    // Load one CJK fallback (Japanese/Chinese/Korean) if present on the machine
    for (key, filename) in [
        ("win_fb_cjk", "YuGothR.ttc"),
        ("win_fb_cjk", "msyh.ttc"),
        ("win_fb_cjk", "malgun.ttf"),
    ] {
        if try_insert(&mut defs, key, filename) {
            fallback_keys.push(key.to_string());
            report.unicode_fallbacks.push(filename.to_string());
            break;
        }
    }

    // Prepend Windows fonts ahead of egui's built-in defaults (never removing built-in fallbacks)
    let existing_prop = defs
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let existing_mono = defs
        .families
        .get(&FontFamily::Monospace)
        .cloned()
        .unwrap_or_default();

    let mut full_prop = prop_chain.clone();
    full_prop.extend(fallback_keys.iter().cloned());
    full_prop.extend(existing_prop.iter().cloned());
    defs.families.insert(FontFamily::Proportional, full_prop);

    let mut full_semi = semi_chain;
    for k in &prop_chain {
        if !full_semi.contains(k) {
            full_semi.push(k.clone());
        }
    }
    full_semi.extend(fallback_keys.iter().cloned());
    full_semi.extend(existing_prop);
    defs.families
        .insert(FontFamily::Name(Arc::from(SEMIBOLD_FAMILY)), full_semi);

    let mut full_mono = mono_chain;
    full_mono.extend(fallback_keys);
    full_mono.extend(existing_mono);
    defs.families.insert(FontFamily::Monospace, full_mono);

    (defs, report)
}

// =============================================================================
// 2. UNIFIED 1.5PX-STROKE VECTOR ICON SYSTEM (ZERO RAW ASCII/UNICODE UI GLYPHS)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum StudioIcon {
    Close,
    Star,
    StarFilled,
    Check,
    Trash,
    Folder,
    Edit,
    Download,
    Play,
    Pause,
    Monitor,
    Info,
}

pub fn paint_studio_icon(painter: &egui::Painter, rect: Rect, icon: StudioIcon, color: Color32) {
    let c = rect.center();
    let r = (rect.width().min(rect.height()) * 0.5).max(3.0);
    let sw = (r * 0.21).clamp(1.25, 1.75);
    let stroke = Stroke::new(sw, color);

    match icon {
        StudioIcon::Close => {
            let d = r * 0.54;
            painter.line_segment([pos2(c.x - d, c.y - d), pos2(c.x + d, c.y + d)], stroke);
            painter.line_segment([pos2(c.x + d, c.y - d), pos2(c.x - d, c.y + d)], stroke);
        }
        StudioIcon::Star | StudioIcon::StarFilled => {
            let mut pts = Vec::with_capacity(10);
            let outer = r * 0.88;
            let inner = r * 0.39;
            for i in 0..10 {
                let angle = -std::f32::consts::FRAC_PI_2 + i as f32 * (std::f32::consts::PI / 5.0);
                let rad = if i % 2 == 0 { outer } else { inner };
                pts.push(pos2(c.x + angle.cos() * rad, c.y + angle.sin() * rad));
            }
            if icon == StudioIcon::StarFilled {
                // Paint crisp filled 5-point star as 10 triangles radiating from center
                let mut mesh = Mesh::default();
                mesh.vertices.push(Vertex {
                    pos: c,
                    uv: Pos2::ZERO,
                    color,
                });
                for &p in &pts {
                    mesh.vertices.push(Vertex {
                        pos: p,
                        uv: Pos2::ZERO,
                        color,
                    });
                }
                for i in 0..10u32 {
                    mesh.indices.push(0);
                    mesh.indices.push(1 + i);
                    mesh.indices.push(1 + (i + 1) % 10);
                }
                painter.add(Shape::mesh(mesh));
            } else {
                painter.add(Shape::closed_line(pts, stroke));
            }
        }
        StudioIcon::Check => {
            let p0 = pos2(c.x - r * 0.62, c.y + r * 0.04);
            let p1 = pos2(c.x - r * 0.14, c.y + r * 0.52);
            let p2 = pos2(c.x + r * 0.68, c.y - r * 0.48);
            painter.line_segment([p0, p1], stroke);
            painter.line_segment([p1, p2], stroke);
        }
        StudioIcon::Trash => {
            // Lid + top handle
            let lid_y = c.y - r * 0.42;
            painter.line_segment(
                [pos2(c.x - r * 0.68, lid_y), pos2(c.x + r * 0.68, lid_y)],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(c.x - r * 0.26, lid_y),
                    pos2(c.x - r * 0.22, c.y - r * 0.72),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(c.x - r * 0.22, c.y - r * 0.72),
                    pos2(c.x + r * 0.22, c.y - r * 0.72),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(c.x + r * 0.22, c.y - r * 0.72),
                    pos2(c.x + r * 0.26, lid_y),
                ],
                stroke,
            );
            // Tapered bin body
            let tl = pos2(c.x - r * 0.52, lid_y);
            let tr = pos2(c.x + r * 0.52, lid_y);
            let br = pos2(c.x + r * 0.40, c.y + r * 0.76);
            let bl = pos2(c.x - r * 0.40, c.y + r * 0.76);
            painter.line_segment([tl, bl], stroke);
            painter.line_segment([bl, br], stroke);
            painter.line_segment([br, tr], stroke);
            // Inner ribs
            let rib = Stroke::new((sw * 0.85).max(1.0), color);
            painter.line_segment(
                [
                    pos2(c.x - r * 0.17, c.y - r * 0.14),
                    pos2(c.x - r * 0.14, c.y + r * 0.48),
                ],
                rib,
            );
            painter.line_segment(
                [
                    pos2(c.x + r * 0.17, c.y - r * 0.14),
                    pos2(c.x + r * 0.14, c.y + r * 0.48),
                ],
                rib,
            );
        }
        StudioIcon::Folder => {
            let pts = vec![
                pos2(c.x - r * 0.78, c.y - r * 0.56),
                pos2(c.x - r * 0.16, c.y - r * 0.56),
                pos2(c.x + r * 0.02, c.y - r * 0.34),
                pos2(c.x + r * 0.78, c.y - r * 0.34),
                pos2(c.x + r * 0.78, c.y + r * 0.62),
                pos2(c.x - r * 0.78, c.y + r * 0.62),
            ];
            painter.add(Shape::closed_line(pts, stroke));
        }
        StudioIcon::Edit => {
            // Angled pencil + short baseline
            let tip = pos2(c.x - r * 0.62, c.y + r * 0.62);
            let b1 = pos2(c.x - r * 0.46, c.y + r * 0.16);
            let t1 = pos2(c.x + r * 0.28, c.y - r * 0.58);
            let t2 = pos2(c.x + r * 0.62, c.y - r * 0.24);
            let b2 = pos2(c.x - r * 0.12, c.y + r * 0.50);
            painter.add(Shape::closed_line(vec![tip, b1, t1, t2, b2], stroke));
            painter.line_segment(
                [pos2(c.x + r * 0.12, c.y + r * 0.66), pos2(c.x + r * 0.72, c.y + r * 0.66)],
                stroke,
            );
        }
        StudioIcon::Download => {
            // Downward shaft + chevron + tray
            painter.line_segment(
                [pos2(c.x, c.y - r * 0.72), pos2(c.x, c.y + r * 0.28)],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(c.x - r * 0.40, c.y - r * 0.08),
                    pos2(c.x, c.y + r * 0.32),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(c.x + r * 0.40, c.y - r * 0.08),
                    pos2(c.x, c.y + r * 0.32),
                ],
                stroke,
            );
            let tray_y = c.y + r * 0.68;
            painter.line_segment(
                [pos2(c.x - r * 0.68, c.y + r * 0.34), pos2(c.x - r * 0.68, tray_y)],
                stroke,
            );
            painter.line_segment(
                [pos2(c.x - r * 0.68, tray_y), pos2(c.x + r * 0.68, tray_y)],
                stroke,
            );
            painter.line_segment(
                [pos2(c.x + r * 0.68, tray_y), pos2(c.x + r * 0.68, c.y + r * 0.34)],
                stroke,
            );
        }
        StudioIcon::Play => {
            let pts = vec![
                pos2(c.x - r * 0.42, c.y - r * 0.62),
                pos2(c.x + r * 0.64, c.y),
                pos2(c.x - r * 0.42, c.y + r * 0.62),
            ];
            painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        StudioIcon::Pause => {
            let bw = (r * 0.34).max(2.0);
            let bh = r * 1.18;
            painter.rect_filled(
                Rect::from_center_size(pos2(c.x - r * 0.34, c.y), Vec2::new(bw, bh)),
                CornerRadius::same(1),
                color,
            );
            painter.rect_filled(
                Rect::from_center_size(pos2(c.x + r * 0.34, c.y), Vec2::new(bw, bh)),
                CornerRadius::same(1),
                color,
            );
        }
        StudioIcon::Monitor => {
            let screen = Rect::from_center_size(
                pos2(c.x, c.y - r * 0.14),
                Vec2::new(r * 1.56, r * 1.04),
            );
            painter.rect_stroke(screen, CornerRadius::same(2), stroke, StrokeKind::Inside);
            painter.line_segment(
                [
                    pos2(c.x, screen.bottom()),
                    pos2(c.x, c.y + r * 0.72),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    pos2(c.x - r * 0.42, c.y + r * 0.72),
                    pos2(c.x + r * 0.42, c.y + r * 0.72),
                ],
                stroke,
            );
        }
        StudioIcon::Info => {
            painter.circle_stroke(c, r * 0.80, stroke);
            painter.circle_filled(pos2(c.x, c.y - r * 0.32), (sw * 0.7).max(1.0), color);
            painter.line_segment(
                [pos2(c.x, c.y - r * 0.04), pos2(c.x, c.y + r * 0.44)],
                stroke,
            );
        }
    }
}

/// Sleek clickable vector icon button (used for clear search `×`, toast dismiss, sidebar cancel).
#[allow(clippy::too_many_arguments)]
pub fn vector_icon_button(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    icon: StudioIcon,
    size: f32,
    idle_color: Color32,
    hover_color: Color32,
    hover_bg: Color32,
    tooltip: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    let id = ui.scope_id().with("vbtn").with(id_salt);
    let hov_t = ui.ctx().animate_bool_with_time(id, resp.hovered(), 0.11);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if hov_t > 0.02 {
        let bg = Color32::from_rgba_unmultiplied(
            hover_bg.r(),
            hover_bg.g(),
            hover_bg.b(),
            (hover_bg.a() as f32 * hov_t).round() as u8,
        );
        ui.painter()
            .rect_filled(rect, CornerRadius::same((size * 0.28) as u8), bg);
    }
    let col = mix_color(idle_color, hover_color, hov_t);
    paint_studio_icon(ui.painter(), rect.shrink(size * 0.18), icon, col);
    if !tooltip.is_empty() {
        resp.on_hover_text(tooltip)
    } else {
        resp
    }
}

#[inline]
pub fn mix_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| -> u8 { (x as f32 + (y as f32 - x as f32) * t).round() as u8 };
    Color32::from_rgba_unmultiplied(
        m(a.r(), b.r()),
        m(a.g(), b.g()),
        m(a.b(), b.b()),
        m(a.a(), b.a()),
    )
}

// =============================================================================
// 3. CRISP ROUNDED ARTWORK CLIPPING & VERTEX-COLORED GPU GRADIENT SCRIMS
// =============================================================================

fn rounded_rect_perimeter(rect: Rect, rounding: CornerRadius, segments_per_corner: usize) -> Vec<Pos2> {
    // A scrim cap has square top corners. Its bottom arcs can use the full
    // height, so its perimeter coincides with the artwork underneath.
    let height_limit = if rounding.nw == 0 && rounding.ne == 0 {
        rect.height()
    } else {
        rect.height() * 0.5
    };
    let max_r = (rect.width() * 0.5).min(height_limit).max(0.);
    let nw = (rounding.nw as f32).min(max_r);
    let ne = (rounding.ne as f32).min(max_r);
    let se = (rounding.se as f32).min(max_r);
    let sw = (rounding.sw as f32).min(max_r);
    let segs = segments_per_corner.max(1);

    let mut pts = Vec::with_capacity((segs + 1) * 4);
    let push_arc = |pts: &mut Vec<Pos2>, center: Pos2, rad: f32, start_a: f32, end_a: f32| {
        if rad <= 0.25 {
            pts.push(center);
            return;
        }
        for i in 0..=segs {
            let t = i as f32 / segs as f32;
            let a = start_a + (end_a - start_a) * t;
            pts.push(pos2(center.x + a.cos() * rad, center.y + a.sin() * rad));
        }
    };

    use std::f32::consts::{FRAC_PI_2, PI};
    push_arc(&mut pts, pos2(rect.left() + nw, rect.top() + nw), nw, PI, PI + FRAC_PI_2);
    push_arc(&mut pts, pos2(rect.right() - ne, rect.top() + ne), ne, -FRAC_PI_2, 0.0);
    push_arc(&mut pts, pos2(rect.right() - se, rect.bottom() - se), se, 0.0, FRAC_PI_2);
    push_arc(&mut pts, pos2(rect.left() + sw, rect.bottom() - sw), sw, FRAC_PI_2, PI);
    pts
}

/// Render a textured quad clipped mathematically to `rounding` using a GPU triangle fan `Mesh`
/// so card/preview artwork NEVER bleeds sharp 90-degree corners behind rounded borders.
pub fn paint_rounded_image(
    painter: &egui::Painter,
    rect: Rect,
    tex_id: TextureId,
    rounding: CornerRadius,
    tint: Color32,
) {
    let w = rect.width();
    let h = rect.height();
    if w <= 0.5 || h <= 0.5 {
        return;
    }

    let perim = rounded_rect_perimeter(rect, rounding, 7);
    if perim.len() < 3 {
        return;
    }

    let mut mesh = Mesh::with_texture(tex_id);
    mesh.vertices.reserve(perim.len() + 1);
    mesh.indices.reserve(perim.len() * 3);

    mesh.vertices.push(Vertex {
        pos: rect.center(),
        uv: pos2(0.5, 0.5),
        color: tint,
    });
    for &p in &perim {
        let u = ((p.x - rect.left()) / w).clamp(0.0, 1.0);
        let v = ((p.y - rect.top()) / h).clamp(0.0, 1.0);
        mesh.vertices.push(Vertex {
            pos: p,
            uv: pos2(u, v),
            color: tint,
        });
    }

    let n = perim.len() as u32;
    for i in 0..n {
        mesh.indices.push(0);
        mesh.indices.push(1 + i);
        mesh.indices.push(1 + (i + 1) % n);
    }
    painter.add(Shape::mesh(mesh));
}

/// Subtle `1px` top-edge glass sheen along the upper inner lip of rounded artwork surfaces.
pub fn paint_top_glass_highlight(painter: &egui::Painter, rect: Rect, rounding: CornerRadius) {
    let inset_l = (rounding.nw as f32).clamp(4.0, rect.width() * 0.25);
    let inset_r = (rounding.ne as f32).clamp(4.0, rect.width() * 0.25);
    if rect.right() - inset_r > rect.left() + inset_l {
        painter.line_segment(
            [
                pos2(rect.left() + inset_l, rect.top() + 1.0),
                pos2(rect.right() - inset_r, rect.top() + 1.0),
            ],
            Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
        );
    }
}

/// True vertex-colored GPU alpha gradient scrim clipped cleanly to the card's rounded bottom
/// corners — completely eliminating horizontal banding on bright/white artwork.
pub fn paint_smooth_bottom_scrim(painter: &egui::Painter, rect: Rect, rounding: CornerRadius) {
    let h = rect.height();
    let w = rect.width();
    if h <= 4.0 || w <= 4.0 {
        return;
    }

    let y_top = rect.bottom() - (h * 0.67).max(98.).min(h);
    let y_bot = rect.bottom();
    let scrim_h = (y_bot - y_top).max(1.0);
    let r_se = (rounding.se as f32).min(w * 0.45).min(scrim_h * 0.45);
    let r_sw = (rounding.sw as f32).min(w * 0.45).min(scrim_h * 0.45);
    let y_mid = (y_top + scrim_h * 0.52).min(y_bot - r_se.max(r_sw) - 1.0);
    let y_arc_top = (y_bot - r_se.max(r_sw)).max(y_mid + 0.5);

    let alpha_at = |y: f32| -> Color32 {
        let t = ((y - y_top) / scrim_h).clamp(0.0, 1.0);
        // Preserve artwork above the title, including on very small, bright posters.
        let opacity = t * t * (3.0 - 2.0 * t);
        Color32::from_black_alpha((opacity * 235.).round() as u8)
    };

    let mut mesh = Mesh::default();
    let push_band = |mesh: &mut Mesh, y0: f32, y1: f32| {
        if y1 <= y0 + 0.05 {
            return;
        }
        let base = mesh.vertices.len() as u32;
        let c0 = alpha_at(y0);
        let c1 = alpha_at(y1);
        mesh.vertices.push(Vertex { pos: pos2(rect.left(), y0), uv: Pos2::ZERO, color: c0 });
        mesh.vertices.push(Vertex { pos: pos2(rect.right(), y0), uv: Pos2::ZERO, color: c0 });
        mesh.vertices.push(Vertex { pos: pos2(rect.right(), y1), uv: Pos2::ZERO, color: c1 });
        mesh.vertices.push(Vertex { pos: pos2(rect.left(), y1), uv: Pos2::ZERO, color: c1 });
        mesh.indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    };

    let step = (y_arc_top - y_top) / 10.;
    for i in 0..10 {
        let y = y_top + i as f32 * step;
        push_band(&mut mesh, y, y + step);
    }

    // Bottom rounded-corner cap tessellated from top-center of cap to SE/SW arcs
    let cap_rect = Rect::from_min_max(pos2(rect.left(), y_arc_top), rect.max);
    let cap_rounding = CornerRadius {
        nw: 0,
        ne: 0,
        se: r_se.round() as u8,
        sw: r_sw.round() as u8,
    };
    let cap_pts = rounded_rect_perimeter(cap_rect, cap_rounding, 7);
    if cap_pts.len() >= 3 {
        let center_idx = mesh.vertices.len() as u32;
        let center_pos = cap_rect.center();
        mesh.vertices.push(Vertex {
            pos: center_pos,
            uv: Pos2::ZERO,
            color: alpha_at(center_pos.y),
        });
        for &p in &cap_pts {
            mesh.vertices.push(Vertex {
                pos: p,
                uv: Pos2::ZERO,
                color: alpha_at(p.y),
            });
        }
        let n = cap_pts.len() as u32;
        for i in 0..n {
            mesh.indices.push(center_idx);
            mesh.indices.push(center_idx + 1 + i);
            mesh.indices.push(center_idx + 1 + (i + 1) % n);
        }
    }

    painter.add(Shape::mesh(mesh));
}

// =============================================================================
// 4. CUSTOM STUDIO SLIDER (GLOWING GRADIENT TRACK, DETENT TICK, ANIMATED THUMB)
// =============================================================================

#[derive(Debug, Clone, Copy)]
pub struct StudioSliderResponse {
    pub changed: bool,
    pub drag_stopped: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn studio_slider(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    value: &mut f32,
    min: f32,
    max: f32,
    step: Option<f32>,
    detent: Option<f32>,
    accent_start: Color32,
    accent_end: Color32,
) -> StudioSliderResponse {
    let width = ui.available_width().max(120.0);
    let height = 22.0;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click_and_drag());
    let id = ui.scope_id().with("studio_slider").with(id_salt);

    if resp.hovered() || resp.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }

    let pad_x = 9.0;
    let track_left = rect.left() + pad_x;
    let track_right = (rect.right() - pad_x).max(track_left + 8.0);
    let track_w = track_right - track_left;
    let span = (max - min).max(f32::EPSILON);

    let mut changed = false;
    let mut reset_double_clicked = false;
    if resp.double_clicked()
        && let Some(d) = detent
    {
        let next = d.clamp(min, max);
        if (next - *value).abs() > 1e-4 {
            *value = next;
            changed = true;
            reset_double_clicked = true;
        }
    } else if (resp.clicked() || resp.dragged())
        && let Some(ptr) = resp.interact_pointer_pos()
    {
        let t = ((ptr.x - track_left) / track_w).clamp(0.0, 1.0);
        let mut next = min + t * span;
        if let Some(d) = detent
            && (next - d).abs() <= span * 0.025
        {
            next = d;
        } else if let Some(st) = step
            && st > 0.0
        {
            next = (next / st).round() * st;
        }
        next = next.clamp(min, max);
        if (next - *value).abs() > 1e-4 {
            *value = next;
            changed = true;
        }
    }

    let norm = ((*value - min) / span).clamp(0.0, 1.0);
    let thumb_x = track_left + norm * track_w;
    let cy = rect.center().y;

    let active_t = ui
        .ctx()
        .animate_bool_with_time(id, resp.hovered() || resp.dragged(), 0.12);

    // Keep the fill and track on the same subpixel grid.
    let rail_rect = Rect::from_min_max(pos2(track_left, cy - 1.5), pos2(track_right, cy + 1.5));
    ui.painter().rect_filled(rail_rect, CornerRadius::same(2), Color32::from_rgb(54, 54, 62));

    // 2. Subtle detent tick mark (e.g. `1.0×` on Playback Speed)
    if let Some(d) = detent
        && d > min
        && d < max
    {
        let dt = ((d - min) / span).clamp(0.0, 1.0);
        let dx = track_left + dt * track_w;
        let at_detent = (*value - d).abs() <= span * 0.012;
        let tick_col = if at_detent {
            STUDIO_CYAN
        } else {
            Color32::from_rgb(79, 79, 86)
        };
        ui.painter().line_segment(
            [pos2(dx, cy - 5.5), pos2(dx, cy + 5.5)],
            Stroke::new(if at_detent { 1.6 } else { 1.1 }, tick_col),
        );
    }

    // 3. Glowing gradient active track fill
    if thumb_x > track_left + 1.5 {
        let fill_rect = Rect::from_min_max(rail_rect.min, pos2(thumb_x, rail_rect.bottom()));
        // Soft ambient glow behind active fill
        ui.painter().rect_filled(
            fill_rect.expand(1.5),
            CornerRadius::same(3),
            Color32::from_rgba_unmultiplied(
                accent_end.r(),
                accent_end.g(),
                accent_end.b(),
                (34.0 + active_t * 28.0) as u8,
            ),
        );
        // Smooth horizontal gradient mesh
        let mut grad = Mesh::default();
        grad.vertices.push(Vertex { pos: fill_rect.left_top(), uv: Pos2::ZERO, color: accent_start });
        grad.vertices.push(Vertex { pos: fill_rect.right_top(), uv: Pos2::ZERO, color: accent_end });
        grad.vertices.push(Vertex { pos: fill_rect.right_bottom(), uv: Pos2::ZERO, color: accent_end });
        grad.vertices.push(Vertex { pos: fill_rect.left_bottom(), uv: Pos2::ZERO, color: accent_start });
        grad.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
        ui.painter().add(Shape::mesh(grad));
    }

    // 4. Crisp animated circular thumb with cyan halo
    let thumb_center = pos2(thumb_x, cy);
    let thumb_r = 5.25 + active_t * 1.25;
    if active_t > 0.02 {
        ui.painter().circle_filled(
            thumb_center,
            thumb_r + 3.5 * active_t,
            Color32::from_rgba_unmultiplied(
                accent_end.r(),
                accent_end.g(),
                accent_end.b(),
                (active_t * 58.0) as u8,
            ),
        );
    }
    ui.painter()
        .circle_filled(thumb_center, thumb_r, Color32::from_rgb(245, 249, 255));
    ui.painter().circle_stroke(
        thumb_center,
        thumb_r,
        Stroke::new(1.0, if resp.has_focus() { accent_end } else { Color32::from_black_alpha(72) }),
    );

    StudioSliderResponse {
        changed,
        drag_stopped: resp.drag_stopped() || reset_double_clicked || (resp.clicked() && changed),
    }
}

// =============================================================================
// 5. PROPORTIONAL SPATIAL MULTI-MONITOR TOPOLOGY LAYOUT
// =============================================================================

/// Compute proportional, centered clickable display rectangles inside `canvas` reflecting
/// every connected monitor's real `(x, y, width, height)` virtual desktop arrangement.
pub fn compute_monitor_topology_rects(monitors: &[MonitorDesc], canvas: Rect) -> Vec<Rect> {
    if monitors.is_empty() {
        return Vec::new();
    }

    let inner = canvas.shrink(8.0);
    if inner.width() <= 8.0 || inner.height() <= 8.0 {
        return vec![canvas; monitors.len()];
    }

    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    for m in monitors {
        let w = (m.width.max(320)) as i64;
        let h = (m.height.max(240)) as i64;
        min_x = min_x.min(m.x as i64);
        min_y = min_y.min(m.y as i64);
        max_x = max_x.max(m.x as i64 + w);
        max_y = max_y.max(m.y as i64 + h);
    }

    let bbox_w = (max_x - min_x).max(1) as f32;
    let bbox_h = (max_y - min_y).max(1) as f32;
    let scale = (inner.width() / bbox_w).min(inner.height() / bbox_h);

    let drawn_w = bbox_w * scale;
    let drawn_h = bbox_h * scale;
    let origin_x = inner.left() + (inner.width() - drawn_w) * 0.5;
    let origin_y = inner.top() + (inner.height() - drawn_h) * 0.5;
    let inset = if monitors.len() > 1 { 2.5 } else { 0.0 };

    monitors
        .iter()
        .map(|m| {
            let x0 = origin_x + (m.x as i64 - min_x) as f32 * scale;
            let y0 = origin_y + (m.y as i64 - min_y) as f32 * scale;
            let w = (m.width.max(320) as f32 * scale).max(28.0);
            let h = (m.height.max(240) as f32 * scale).max(20.0);
            let raw = Rect::from_min_size(pos2(x0, y0), Vec2::new(w, h));
            if raw.width() > 34.0 && raw.height() > 26.0 {
                raw.shrink(inset)
            } else {
                raw
            }
        })
        .collect()
}

// =============================================================================
// 6. BOTTOM-RIGHT SLIDE-IN TOAST NOTIFICATION STACK
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Success,
    Info,
    Error,
}

#[derive(Debug, Clone)]
pub struct ToastEntry {
    pub id: u64,
    pub kind: ToastKind,
    pub message: String,
    pub created_at: Instant,
    pub lifetime: Duration,
}

pub struct ToastQueue {
    next_id: u64,
    items: VecDeque<ToastEntry>,
}

impl Default for ToastQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl ToastQueue {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            items: VecDeque::new(),
        }
    }

    pub fn push(&mut self, kind: ToastKind, message: impl Into<String>) {
        self.push_at(kind, message, Instant::now());
    }

    pub fn push_at(&mut self, kind: ToastKind, message: impl Into<String>, now: Instant) {
        let msg = message.into();
        if msg.trim().is_empty() {
            return;
        }
        // Deduplicate rapid identical toast messages within 600 ms
        if let Some(last) = self.items.back_mut()
            && last.message == msg
            && last.kind == kind
            && now.saturating_duration_since(last.created_at) < Duration::from_millis(600)
        {
            last.created_at = now;
            return;
        }

        let lifetime = match kind {
            ToastKind::Error => Duration::from_millis(4800),
            ToastKind::Success | ToastKind::Info => Duration::from_millis(3200),
        };
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        self.items.push_back(ToastEntry {
            id,
            kind,
            message: msg,
            created_at: now,
            lifetime,
        });
        while self.items.len() > 3 {
            self.items.pop_front();
        }
    }

    pub fn tick(&mut self, now: Instant) {
        self.items
            .retain(|t| now.saturating_duration_since(t.created_at) < t.lifetime);
    }

    pub fn dismiss(&mut self, id: u64) {
        self.items.retain(|t| t.id != id);
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    pub fn messages(&self) -> Vec<&str> {
        self.items.iter().map(|t| t.message.as_str()).collect()
    }

    /// Render the non-blocking floating toast stack in the bottom-right corner of `anchor_rect`.
    pub fn render(&mut self, ctx: &egui::Context, anchor_rect: Rect) {
        let now = Instant::now();
        self.tick(now);
        if self.items.is_empty() {
            return;
        }

        let mut dismiss_id: Option<u64> = None;
        let toast_w = 340.0f32.min((anchor_rect.width() - 32.0).max(200.0));
        let mut cursor_bottom = anchor_rect.bottom() - 16.0;

        for toast in self.items.iter().rev() {
            let elapsed = now.saturating_duration_since(toast.created_at).as_secs_f32();
            let total = toast.lifetime.as_secs_f32().max(0.5);
            let enter_t = (elapsed / 0.18).clamp(0.0, 1.0);
            let exit_t = ((total - elapsed) / 0.26).clamp(0.0, 1.0);
            let ease_enter = 1.0 - (1.0 - enter_t).powi(3);
            let alpha = (ease_enter * exit_t).clamp(0.0, 1.0);
            let slide_x = (1.0 - ease_enter) * 14.0;

            let (accent, icon) = match toast.kind {
                ToastKind::Success => (STUDIO_EMERALD, StudioIcon::Check),
                ToastKind::Info => (STUDIO_CYAN, StudioIcon::Info),
                ToastKind::Error => (STUDIO_ROSE, StudioIcon::Close),
            };

            let text_max_w = (toast_w - 72.0).max(120.0);
            let approx_two_line = toast.message.chars().count() > 42;
            let toast_h = if approx_two_line { 54.0 } else { 44.0 };
            let pos = pos2(
                (anchor_rect.right() - toast_w - 16.0 + slide_x)
                    .min(anchor_rect.right() - toast_w - 4.0),
                cursor_bottom - toast_h,
            );
            cursor_bottom -= toast_h + 8.0;

            egui::Area::new(egui::Id::unique(("studio_toast", toast.id)))
                .fixed_pos(pos)
                .order(Order::Foreground)
                .interactable(true)
                .show(ctx, |ui| {
                    let bg = Color32::from_rgba_unmultiplied(15, 22, 36, (alpha * 246.0) as u8);
                    let border = Color32::from_rgba_unmultiplied(
                        accent.r(),
                        accent.g(),
                        accent.b(),
                        (alpha * 145.0) as u8,
                    );
                    let fg = Color32::from_rgba_unmultiplied(
                        STUDIO_TEXT_PRIMARY.r(),
                        STUDIO_TEXT_PRIMARY.g(),
                        STUDIO_TEXT_PRIMARY.b(),
                        (alpha * 255.0) as u8,
                    );
                    let accent_a = Color32::from_rgba_unmultiplied(
                        accent.r(),
                        accent.g(),
                        accent.b(),
                        (alpha * 255.0) as u8,
                    );

                    let (rect, toast_resp) =
                        ui.allocate_exact_size(Vec2::new(toast_w, toast_h), Sense::hover());
                    ui.painter().rect_filled(
                        rect.expand(1.0),
                        CornerRadius::same(10),
                        Color32::from_rgba_unmultiplied(0, 0, 0, (alpha * 70.0) as u8),
                    );
                    ui.painter().rect_filled(rect, CornerRadius::same(9), bg);
                    ui.painter().rect_stroke(
                        rect,
                        CornerRadius::same(9),
                        Stroke::new(1.0, border),
                        StrokeKind::Inside,
                    );
                    // Left colored accent bar
                    let bar = Rect::from_min_size(
                        pos2(rect.left() + 3.0, rect.top() + 8.0),
                        Vec2::new(3.0, toast_h - 16.0),
                    );
                    ui.painter()
                        .rect_filled(bar, CornerRadius::same(2), accent_a);

                    // Icon medallion
                    let icon_box = Rect::from_center_size(
                        pos2(rect.left() + 24.0, rect.center().y),
                        Vec2::splat(20.0),
                    );
                    ui.painter().rect_filled(
                        icon_box,
                        CornerRadius::same(6),
                        Color32::from_rgba_unmultiplied(
                            accent.r(),
                            accent.g(),
                            accent.b(),
                            (alpha * 34.0) as u8,
                        ),
                    );
                    paint_studio_icon(ui.painter(), icon_box.shrink(3.5), icon, accent_a);

                    // Message text (up to 2 crisp wrapped lines with full hover tooltip)
                    let text_rect = Rect::from_min_max(
                        pos2(rect.left() + 40.0, rect.top() + 6.0),
                        pos2(rect.left() + 40.0 + text_max_w, rect.bottom() - 6.0),
                    );
                    let mut text_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(text_rect)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    let label_resp = text_ui.add(
                        egui::Label::new(
                            egui::RichText::new(&toast.message)
                                .font(FontId::proportional(11.8))
                                .color(fg),
                        )
                        .wrap()
                        .selectable(false),
                    );
                    if approx_two_line {
                        let _ = label_resp.on_hover_text(&toast.message);
                        let _ = toast_resp.on_hover_text(&toast.message);
                    }

                    // Close vector icon button
                    let close_rect = Rect::from_center_size(
                        pos2(rect.right() - 16.0, rect.center().y),
                        Vec2::splat(20.0),
                    );
                    let close_resp = ui.interact(
                        close_rect,
                        egui::Id::unique(("toast_close", toast.id)),
                        Sense::click(),
                    );
                    if close_resp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    paint_studio_icon(
                        ui.painter(),
                        close_rect.shrink(4.5),
                        StudioIcon::Close,
                        if close_resp.hovered() {
                            fg
                        } else {
                            Color32::from_rgba_unmultiplied(
                                STUDIO_TEXT_MUTED.r(),
                                STUDIO_TEXT_MUTED.g(),
                                STUDIO_TEXT_MUTED.b(),
                                (alpha * 220.0) as u8,
                            )
                        },
                    );
                    if close_resp.clicked() {
                        dismiss_id = Some(toast.id);
                    }
                });
        }

        if let Some(id) = dismiss_id {
            self.dismiss(id);
        }
        ctx.request_repaint_after(Duration::from_millis(32));
    }
}

// =============================================================================
// 7. GLOBAL DRAG-AND-DROP IMPORT CLASSIFIER & OVERLAY
// =============================================================================

/// Filter dropped OS file/directory paths into supported wallpaper import candidates
/// (`.mp4`, `.mkv`, `.webm`, `.mov`, `.avi`, `.glb`, `.gltf`, `.html`, `.htm`, or 3D scene folders).
pub fn classify_dropped_wallpaper_paths(paths: &[PathBuf]) -> Vec<(PathBuf, CustomWallpaperKind)> {
    let mut out = Vec::new();
    for path in paths {
        if path.is_dir() {
            let parallax = path.join("ourwallpaper_parallax.json");
            let web_idx = path.join("index.html");
            if parallax.is_file() {
                out.push((parallax, CustomWallpaperKind::Parallax3D));
                continue;
            }
            if web_idx.is_file() {
                out.push((web_idx, CustomWallpaperKind::Web3D));
                continue;
            }
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_file()
                        && p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                            ext.eq_ignore_ascii_case("glb") || ext.eq_ignore_ascii_case("gltf")
                        })
                    {
                        out.push((p, CustomWallpaperKind::Scene3D));
                        break;
                    }
                }
            }
            continue;
        }

        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let supported = matches!(
            ext.to_ascii_lowercase().as_str(),
            "jpg" | "jpeg" | "png" | "webp" | "mp4" | "mkv" | "webm" | "mov" | "avi" | "glb" | "gltf" | "html" | "htm"
        );
        if supported {
            let kind = infer_wallpaper_kind_from_path(path, false);
            out.push((path.clone(), kind));
        }
    }
    out
}

/// Full-window translucent glowing drop-zone veil shown while dragging files over the Control Panel.
pub fn paint_dnd_overlay(ctx: &egui::Context, hovered_count: usize) {
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::unique("studio_dnd_overlay"))
        .fixed_pos(screen.min)
        .order(Order::Foreground)
        .interactable(false)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen.size(), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(
                rect,
                CornerRadius::ZERO,
                Color32::from_rgba_unmultiplied(7, 11, 20, 214),
            );
            let box_rect = rect.shrink(22.0);
            painter.rect_filled(
                box_rect,
                CornerRadius::same(16),
                Color32::from_rgba_unmultiplied(56, 189, 248, 16),
            );
            painter.rect_stroke(
                box_rect,
                CornerRadius::same(16),
                Stroke::new(2.0, STUDIO_CYAN),
                StrokeKind::Inside,
            );
            painter.rect_stroke(
                box_rect.expand(2.5),
                CornerRadius::same(18),
                Stroke::new(3.0, Color32::from_rgba_unmultiplied(56, 189, 248, 52)),
                StrokeKind::Outside,
            );

            let c = box_rect.center();
            let badge = Rect::from_center_size(pos2(c.x, c.y - 34.0), Vec2::splat(56.0));
            painter.rect_filled(
                badge,
                CornerRadius::same(16),
                Color32::from_rgba_unmultiplied(56, 189, 248, 30),
            );
            painter.rect_stroke(
                badge,
                CornerRadius::same(16),
                Stroke::new(1.4, STUDIO_CYAN),
                StrokeKind::Inside,
            );
            paint_studio_icon(painter, badge.shrink(14.0), StudioIcon::Download, STUDIO_CYAN);

            let headline = if hovered_count > 1 {
                format!("Drop {hovered_count} items to import & apply")
            } else {
                "Drop video or 3D scene to import & apply".to_string()
            };
            painter.text(
                pos2(c.x, c.y + 18.0),
                Align2::CENTER_CENTER,
                headline,
                font_semibold(18.0),
                STUDIO_TEXT_PRIMARY,
            );
            painter.text(
                pos2(c.x, c.y + 44.0),
                Align2::CENTER_CENTER,
                "Supports videos, JPG, PNG, WebP, 3D models & scene folders",
                FontId::proportional(12.5),
                STUDIO_TEXT_MUTED,
            );
        });
}

// =============================================================================
// 8. HOVER PREVIEW PULSE BADGE, FUZZY COMMAND SCORING & SHORTCUT GUARDS
// =============================================================================

/// Subtle 6px breathing cyan/emerald indicator dot rendered cleanly beside a card's title
/// while a live hover motion preview is loading or playing (eliminates stacked top-left pills).
pub fn paint_preview_breathing_dot(
    painter: &egui::Painter,
    center: Pos2,
    playing: bool,
    time_secs: f64,
) {
    let pulse = ((time_secs * 4.2).sin() as f32 * 0.5 + 0.5).clamp(0.0, 1.0);
    let base = if playing { STUDIO_CYAN } else { Color32::from_rgb(129, 140, 248) };
    let halo_alpha = (38.0 + pulse * 58.0) as u8;
    painter.circle_filled(
        center,
        4.8 + pulse * 1.4,
        Color32::from_rgba_unmultiplied(base.r(), base.g(), base.b(), halo_alpha),
    );
    painter.circle_filled(center, 3.0, base);
}

/// Draw a sleek dashed rounded border around a drop-zone rectangle (used in `Add Wallpaper` P2 footer).
pub fn paint_dashed_rounded_rect(
    painter: &egui::Painter,
    rect: Rect,
    radius: f32,
    stroke: Stroke,
    dash_len: f32,
    gap_len: f32,
) {
    let r = radius.min(rect.width() * 0.5).min(rect.height() * 0.5);
    let step = (dash_len + gap_len).max(2.0);
    let draw_edge = |p0: Pos2, p1: Pos2| {
        let delta = p1 - p0;
        let len = delta.length();
        if len < 1.0 {
            return;
        }
        let dir = delta / len;
        let mut t = 0.0f32;
        while t < len {
            let end = (t + dash_len).min(len);
            painter.line_segment([p0 + dir * t, p0 + dir * end], stroke);
            t += step;
        }
    };
    draw_edge(
        pos2(rect.left() + r, rect.top()),
        pos2(rect.right() - r, rect.top()),
    );
    draw_edge(
        pos2(rect.left() + r, rect.bottom()),
        pos2(rect.right() - r, rect.bottom()),
    );
    draw_edge(
        pos2(rect.left(), rect.top() + r),
        pos2(rect.left(), rect.bottom() - r),
    );
    draw_edge(
        pos2(rect.right(), rect.top() + r),
        pos2(rect.right(), rect.bottom() - r),
    );
    // Subtle corner ticks
    for (cx, cy, a0, a1) in [
        (rect.left() + r, rect.top() + r, std::f32::consts::PI, 1.5 * std::f32::consts::PI),
        (rect.right() - r, rect.top() + r, 1.5 * std::f32::consts::PI, 2.0 * std::f32::consts::PI),
        (rect.right() - r, rect.bottom() - r, 0.0, 0.5 * std::f32::consts::PI),
        (rect.left() + r, rect.bottom() - r, 0.5 * std::f32::consts::PI, std::f32::consts::PI),
    ] {
        let mid_a = (a0 + a1) * 0.5;
        let p_a = pos2(cx + (mid_a - 0.32).cos() * r, cy + (mid_a - 0.32).sin() * r);
        let p_b = pos2(cx + (mid_a + 0.32).cos() * r, cy + (mid_a + 0.32).sin() * r);
        painter.line_segment([p_a, p_b], stroke);
    }
}

/// Unicode-safe fuzzy matcher for the `Ctrl+K` Command Palette.
/// Returns `Some(score)` (higher = better match) or `None` if `query` does not match.
pub fn fuzzy_score_command(query: &str, title: &str, subtitle: &str, keywords: &str) -> Option<i32> {
    let q: Vec<char> = query
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    if q.is_empty() {
        return Some(0);
    }

    let score_field = |text: &str, weight: i32| -> Option<i32> {
        let hay_str = text.to_lowercase();
        let q_str: String = q.iter().collect();
        if hay_str == q_str {
            return Some(1200 + weight);
        }
        if hay_str.starts_with(&q_str) {
            return Some(950 + weight);
        }
        if let Some(byte_idx) = hay_str.find(&q_str) {
            let boundary_bonus = if byte_idx == 0
                || hay_str[..byte_idx]
                    .chars()
                    .last()
                    .is_some_and(|c| !c.is_alphanumeric())
            {
                140
            } else {
                0
            };
            return Some(620 + weight + boundary_bonus - (byte_idx.min(80) as i32));
        }

        // Character subsequence fuzzy match (e.g., "sn" -> "Starfield Nebula")
        let hay: Vec<char> = hay_str.chars().collect();
        let mut qi = 0usize;
        let mut score = 200 + weight;
        let mut last_match: Option<usize> = None;
        for (hi, &ch) in hay.iter().enumerate() {
            if ch == q[qi] {
                if hi == 0 || !hay[hi - 1].is_alphanumeric() {
                    score += 45;
                }
                if last_match.is_some_and(|prev| prev + 1 == hi) {
                    score += 30;
                }
                last_match = Some(hi);
                qi += 1;
                if qi == q.len() {
                    return Some(score - (hi.min(120) as i32));
                }
            }
        }
        None
    };

    [
        score_field(title, 180),
        score_field(keywords, 80),
        score_field(subtitle, 0),
    ]
    .into_iter()
    .flatten()
    .max()
}

/// Guard ensuring `Space` pauses/resumes the wallpaper engine ONLY when the user is NOT
/// typing in any text field, rename dialog, or Command Palette and holds no modifier keys.
pub fn should_trigger_space_pause(
    wants_keyboard_input: bool,
    modal_open: bool,
    has_modifiers: bool,
) -> bool {
    !wants_keyboard_input && !modal_open && !has_modifiers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poster_and_gradient_share_the_same_lower_arcs() {
        let panel = Rect::from_min_size(Pos2::ZERO, Vec2::new(320., 180.));
        let cap = Rect::from_min_max(pos2(0., 168.), panel.max);
        let full = rounded_rect_perimeter(panel, CornerRadius::same(12), 7);
        let lower = rounded_rect_perimeter(cap, CornerRadius { nw: 0, ne: 0, sw: 12, se: 12 }, 7);
        assert_eq!(&full[16..], &lower[2..]);
    }

    #[test]
    fn malformed_system_fonts_keep_bundled_fallbacks() {
        let dir = std::env::temp_dir().join(format!("ow-font-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SegUIVar.ttf"), [0u8; 8192]).unwrap();
        std::fs::write(dir.join("segoeui.ttf"), b"ttcf").unwrap();
        let (defs, report) = load_windows_studio_fonts_from_dir(&dir);
        assert!(report.primary_ui.is_none());
        assert!(!defs.font_data.contains_key("win_ui_primary"));
        let mut fonts = egui::epaint::text::Fonts::new(Default::default(), defs);
        assert!(fonts.has_glyph(&FontId::proportional(14.0), 'A'));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn font_loader_loads_windows_system_fonts_and_falls_back_gracefully() {
        // Real Windows Fonts directory on Windows 10/11
        let (defs, report) = load_windows_studio_fonts();
        assert!(
            report.primary_ui.is_some(),
            "Expected Windows primary UI font (SegUIVar/segoeui/arial) to load"
        );
        assert!(
            report.tabular_mono.is_some(),
            "Expected Windows tabular monospace font (CascadiaMono/consola) to load"
        );
        assert!(
            defs.families
                .contains_key(&FontFamily::Name(Arc::from(SEMIBOLD_FAMILY))),
            "Expected semibold font family to be registered"
        );

        // Missing directory must fall back cleanly to built-in egui fonts without panicking
        let missing = PathBuf::from(r"C:\nonexistent_ourwallpaper_fonts_dir_99999");
        let (fb_defs, fb_report) = load_windows_studio_fonts_from_dir(&missing);
        assert!(fb_report.primary_ui.is_none());
        assert!(
            !fb_defs
                .families
                .get(&FontFamily::Proportional)
                .is_none_or(Vec::is_empty),
            "Fallback Proportional family must retain built-in egui defaults"
        );
    }

    #[test]
    fn monitor_topology_preserves_proportions_negative_offsets_and_portrait() {
        let monitors = vec![
            MonitorDesc {
                interface_id: String::new(),
                index: 0,
                device_name: r"\\.\DISPLAY1".to_string(),
                x: 0,
                y: 0,
                width: 2560,
                height: 1440,
                is_primary: true,
            },
            MonitorDesc {
                interface_id: String::new(),
                index: 1,
                device_name: r"\\.\DISPLAY2".to_string(),
                x: -1080,
                y: -200,
                width: 1080,
                height: 1920,
                is_primary: false,
            },
        ];
        let canvas = Rect::from_min_size(pos2(0.0, 0.0), Vec2::new(268.0, 108.0));
        let rects = compute_monitor_topology_rects(&monitors, canvas);
        assert_eq!(rects.len(), 2);

        // Display 2 is physically to the left (negative x) and portrait (height > width)
        assert!(rects[1].right() <= rects[0].left() + 0.5);
        assert!(rects[1].height() > rects[1].width());
        // Display 1 is landscape (width > height) and stays inside canvas
        assert!(rects[0].width() > rects[0].height());
        for r in &rects {
            assert!(canvas.contains_rect(*r), "rect {r:?} exceeded canvas {canvas:?}");
        }
    }

    #[test]
    fn drag_and_drop_classifier_filters_supported_files_and_scene_dirs() {
        let dir = std::env::temp_dir().join(format!(
            "ourwallpaper_dnd_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let web_dir = dir.join("neon_web");
        std::fs::create_dir_all(&web_dir).unwrap();
        std::fs::write(web_dir.join("index.html"), b"<html></html>").unwrap();

        let paths = vec![
            dir.join("clip.mp4"),
            dir.join("mesh.GLB"),
            dir.join("readme.txt"),
            dir.join("notes.pdf"),
            web_dir.clone(),
        ];
        let classified = classify_dropped_wallpaper_paths(&paths);
        assert_eq!(classified.len(), 3);
        assert_eq!(classified[0].1, CustomWallpaperKind::Video);
        assert_eq!(classified[1].1, CustomWallpaperKind::Scene3D);
        assert_eq!(classified[2].1, CustomWallpaperKind::Web3D);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toast_queue_deduplicates_caps_at_three_and_expires_cleanly() {
        let t0 = Instant::now();
        let mut q = ToastQueue::new();
        q.push_at(ToastKind::Success, "Applied 'Mr. Robot'", t0);
        // Rapid duplicate within 600ms is deduplicated
        q.push_at(
            ToastKind::Success,
            "Applied 'Mr. Robot'",
            t0 + Duration::from_millis(200),
        );
        assert_eq!(q.len(), 1);

        q.push_at(ToastKind::Info, "Toast 2", t0 + Duration::from_millis(300));
        q.push_at(ToastKind::Info, "Toast 3", t0 + Duration::from_millis(400));
        q.push_at(ToastKind::Error, "Toast 4", t0 + Duration::from_millis(500));
        // Max 3 visible
        assert_eq!(q.len(), 3);
        assert_eq!(q.messages(), vec!["Toast 2", "Toast 3", "Toast 4"]);

        // Info toasts expire after 3.2s; Error lasts 4.8s
        q.tick(t0 + Duration::from_millis(4000));
        assert_eq!(q.messages(), vec!["Toast 4"]);

        q.tick(t0 + Duration::from_millis(6000));
        assert!(q.is_empty());
    }

    #[test]
    fn command_palette_fuzzy_ranking_and_space_shortcut_guard_work() {
        let exact = fuzzy_score_command("starfield", "Starfield Nebula", "Shader", "reset").unwrap();
        let subseq = fuzzy_score_command("sn", "Starfield Nebula", "Shader", "reset").unwrap();
        let kw = fuzzy_score_command("pause", "Engine State", "Toggle", "pause resume").unwrap();
        assert!(exact > subseq);
        assert!(kw > 0);
        assert!(fuzzy_score_command("zzzzzz", "Starfield Nebula", "Shader", "").is_none());
        // Multi-byte Unicode query must work cleanly without panicking
        assert!(fuzzy_score_command("خلف", "خلفية نيون 4K", "Video", "").is_some());

        // Exact keyword match must outscore weak title subsequence
        let kw_strong =
            fuzzy_score_command("pause", "Performance & Rules", "View", "pause").unwrap();
        let weak_only =
            fuzzy_score_command("pause", "Performance & Rules", "View", "settings").unwrap_or(0);
        assert!(kw_strong > weak_only);

        // Space must NEVER trigger pause when typing or when a modal/modifier is active
        assert!(should_trigger_space_pause(false, false, false));
        assert!(!should_trigger_space_pause(true, false, false));
        assert!(!should_trigger_space_pause(false, true, false));
        assert!(!should_trigger_space_pause(false, false, true));
    }
}
