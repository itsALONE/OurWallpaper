//! Reproducible 4x4 supersampled (16 samples/pixel) brand asset generator for OurWallpaper.
//!
//! Run with: `cargo run --release --example generate_brand_assets`
//!
//! Produces:
//! - `assets/icon_1024.png` (master high-resolution flagship emblem)
//! - `assets/icon_128.png`  (compact embedded PNG for Control Panel window & Left Sidebar badge)
//! - `assets/icon_32.png`   (compact embedded PNG tuned for Windows 11 dark & light system tray)
//! - `assets/icon.ico`      (7-size PNG-compressed Windows ICO: 16, 24, 32, 48, 64, 128, 256)
//! - `assets/banner_bg.png` (1280x640 studio nebula canvas with composited emblem for `scripts/compose_banner.ps1`)
//! - `target/icon_contact_sheet.png` (visual QA sheet across 256/128/64/32/24/16px on dark & light taskbars)

use image::imageops::FilterType;
use image::{ImageEncoder, Rgba, RgbaImage};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

#[inline]
fn clamp01(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = clamp01((x - edge0) / (edge1 - edge0));
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        lerp(a[0], b[0], t),
        lerp(a[1], b[1], t),
        lerp(a[2], b[2], t),
    ]
}

/// Signed distance to a rounded box centered at `(cx, cy)` with half-extents `(hx, hy)` and corner radius `r`.
#[inline]
fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Signed distance to a smooth Apple/Linear-style superellipse squircle (n = 4.6).
#[inline]
fn sd_squircle(px: f32, py: f32, half_size: f32, power: f32) -> f32 {
    let ax = (px.abs() / half_size).max(1e-6);
    let ay = (py.abs() / half_size).max(1e-6);
    let lp = (ax.powf(power) + ay.powf(power)).powf(1.0 / power);
    (lp - 1.0) * half_size
}

/// Signed distance to an arbitrary triangle `(a, b, c)` (negative inside).
#[inline]
fn sd_triangle(p: [f32; 2], a: [f32; 2], b: [f32; 2], c: [f32; 2]) -> f32 {
    let e0 = [b[0] - a[0], b[1] - a[1]];
    let e1 = [c[0] - b[0], c[1] - b[1]];
    let e2 = [a[0] - c[0], a[1] - c[1]];
    let v0 = [p[0] - a[0], p[1] - a[1]];
    let v1 = [p[0] - b[0], p[1] - b[1]];
    let v2 = [p[0] - c[0], p[1] - c[1]];

    let dot = |u: [f32; 2], v: [f32; 2]| u[0] * v[0] + u[1] * v[1];
    let cross = |u: [f32; 2], v: [f32; 2]| u[0] * v[1] - u[1] * v[0];

    let t0 = clamp01(dot(v0, e0) / dot(e0, e0));
    let t1 = clamp01(dot(v1, e1) / dot(e1, e1));
    let t2 = clamp01(dot(v2, e2) / dot(e2, e2));

    let pq0 = [v0[0] - e0[0] * t0, v0[1] - e0[1] * t0];
    let pq1 = [v1[0] - e1[0] * t1, v1[1] - e1[1] * t1];
    let pq2 = [v2[0] - e2[0] * t2, v2[1] - e2[1] * t2];

    let s = cross(e0, e2).signum();
    let d0 = dot(pq0, pq0);
    let d1 = dot(pq1, pq1);
    let d2 = dot(pq2, pq2);
    let min_d = d0.min(d1).min(d2);

    let s0 = s * cross(v0, e0);
    let s1 = s * cross(v1, e1);
    let s2 = s * cross(v2, e2);
    let min_s = s0.min(s1).min(s2);

    -min_d.sqrt() * min_s.signum()
}

/// Evaluate one supersampled point `(x, y)` in normalized `[-1, 1] x [-1, 1]` icon coordinates.
/// Returns premultiplied-ready linear-ish `[r, g, b, a]` in `0.0..=1.0`.
fn eval_icon_sample(x: f32, y: f32, aa: f32) -> [f32; 4] {
    // Palette matching OurWallpaper Studio UI
    let cyan = [56.0 / 255.0, 189.0 / 255.0, 248.0 / 255.0]; // #38BDF8
    let indigo = [99.0 / 255.0, 102.0 / 255.0, 241.0 / 255.0]; // #6366F1
    let violet = [168.0 / 255.0, 85.0 / 255.0, 247.0 / 255.0]; // #A855F7
    let ice = [224.0 / 255.0, 246.0 / 255.0, 1.0];

    // 1. Outer Obsidian Squircle Container
    let squircle_d = sd_squircle(x, y, 0.92, 4.8);
    let outer_alpha = 1.0 - smoothstep(-aa, aa, squircle_d);
    if outer_alpha <= 0.0005 {
        return [0.0; 4];
    }

    // Deep obsidian base with subtle radial top-center elevation gradient (#0B101B -> #131B2E)
    let rad_top = ((x * 0.85).hypot(y + 0.42) / 1.45).clamp(0.0, 1.0);
    let mut col = lerp3(
        [22.0 / 255.0, 31.0 / 255.0, 52.0 / 255.0],
        [9.0 / 255.0, 13.0 / 255.0, 23.0 / 255.0],
        rad_top.powf(0.9),
    );

    // Subtle ambient cyan/indigo halo inside the obsidian squircle behind the display portal
    let halo_c = (-(x + 0.25).powi(2) * 2.2 - (y - 0.02).powi(2) * 2.6).exp();
    let halo_i = (-(x - 0.28).powi(2) * 2.0 - (y + 0.14).powi(2) * 2.4).exp();
    col[0] += cyan[0] * halo_c * 0.18 + indigo[0] * halo_i * 0.18;
    col[1] += cyan[1] * halo_c * 0.18 + indigo[1] * halo_i * 0.18;
    col[2] += cyan[2] * halo_c * 0.20 + indigo[2] * halo_i * 0.22;

    // 2. Back 3D Layered Depth Portal Card (elevated behind the primary widescreen monitor)
    let back_d = sd_rounded_box(x, y, 0.0, -0.22, 0.56, 0.34, 0.12);
    let back_mask = 1.0 - smoothstep(-aa, aa, back_d);
    if back_mask > 0.0 {
        let bt = clamp01((x + 0.56) / 1.12);
        let back_tint = lerp3(indigo, violet, bt);
        let back_fill = lerp3(
            [18.0 / 255.0, 24.0 / 255.0, 44.0 / 255.0],
            back_tint,
            0.30,
        );
        // Specular top edge highlight on the back 3D layer
        let back_edge = (1.0 - smoothstep(0.0, 0.032, back_d.abs()))
            * smoothstep(-0.15, -0.56, y);
        let bcol = [
            back_fill[0] + back_tint[0] * back_edge * 0.65,
            back_fill[1] + back_tint[1] * back_edge * 0.65,
            back_fill[2] + back_tint[2] * back_edge * 0.72,
        ];
        col = lerp3(col, bcol, back_mask * 0.92);
    }

    // Soft drop shadow cast by primary widescreen display onto the obsidian backdrop
    let shadow_d = sd_rounded_box(x, y, 0.0, 0.04, 0.72, 0.45, 0.14);
    let shadow = (1.0 - smoothstep(-0.04, 0.14, shadow_d)) * 0.46;
    col[0] *= 1.0 - shadow;
    col[1] *= 1.0 - shadow;
    col[2] *= 1.0 - shadow;

    // 3. Sleek Floating Horizon / Monitor Stand Glow Bar underneath the display
    let stand_d = sd_rounded_box(x, y, 0.0, 0.59, 0.27, 0.038, 0.036);
    let stand_mask = 1.0 - smoothstep(-aa, aa, stand_d);
    let stand_glow = (-((y - 0.59) / 0.095).powi(2) - (x / 0.42).powi(2)).exp();
    let st = clamp01((x + 0.30) / 0.60);
    let stand_col = lerp3(cyan, indigo, st);
    col[0] += stand_col[0] * stand_glow * 0.32;
    col[1] += stand_col[1] * stand_glow * 0.32;
    col[2] += stand_col[2] * stand_glow * 0.35;
    if stand_mask > 0.0 {
        let bar_bright = lerp3(stand_col, [1.0, 1.0, 1.0], 0.35);
        col = lerp3(col, bar_bright, stand_mask * 0.95);
    }

    // 4. Primary Widescreen 3D Display Portal Frame
    let frame_d = sd_rounded_box(x, y, 0.0, -0.02, 0.72, 0.46, 0.13);
    let frame_mask = 1.0 - smoothstep(-aa, aa, frame_d);
    if frame_mask > 0.0 {
        let screen_d = sd_rounded_box(x, y, 0.0, -0.02, 0.655, 0.395, 0.09);
        let screen_mask = 1.0 - smoothstep(-aa, aa, screen_d);

        // Bezel metallic cyan->indigo->violet gradient
        let fx = clamp01((x + 0.72) / 1.44);
        let fy = clamp01((y + 0.48) / 0.92);
        let bezel_accent = if fx < 0.55 {
            lerp3(cyan, indigo, fx / 0.55)
        } else {
            lerp3(indigo, violet, (fx - 0.55) / 0.45)
        };
        let top_sheen = (1.0 - fy).powf(1.8) * 0.55 + 0.45;
        let bezel_col = lerp3(
            [18.0 / 255.0, 26.0 / 255.0, 44.0 / 255.0],
            bezel_accent,
            0.78 * top_sheen,
        );

        // Interior Live Wallpaper Canvas: Deep Space + Glowing Multi-Band Aurora Nebula Wave
        let sx = x / 0.655; // [-1, 1]
        let sy = (y + 0.02) / 0.395; // [-1, 1]

        // Deep cosmic slate base inside display
        let mut sc = lerp3(
            [10.0 / 255.0, 16.0 / 255.0, 34.0 / 255.0],
            [20.0 / 255.0, 18.0 / 255.0, 48.0 / 255.0],
            clamp01(sx * 0.5 + 0.5),
        );

        // Primary flowing aurora ribbon (rich saturated cyan -> electric indigo -> violet, no blowout)
        let wave1_y = 0.28 * (sx * 2.25 - 0.35).sin() - 0.14 * sx + 0.16;
        let dist1 = sy - wave1_y;
        let ribbon1_core = (-dist1 * dist1 * 16.0).exp();
        let ribbon1_glow = (-dist1 * dist1 * 3.2).exp();

        // Secondary upper aurora curtain
        let wave2_y = -0.22 * (sx * 2.5 + 0.65).cos() - 0.34;
        let dist2 = sy - wave2_y;
        let ribbon2_core = (-dist2 * dist2 * 18.0).exp();
        let ribbon2_glow = (-dist2 * dist2 * 4.0).exp();

        // Lower horizon nebula pool
        let lower_glow = (-(sy - 0.78).powi(2) * 2.8).exp();

        let grad_t = clamp01(sx * 0.5 + 0.5);
        let aurora_col = if grad_t < 0.52 {
            lerp3(cyan, indigo, grad_t / 0.52)
        } else {
            lerp3(indigo, violet, (grad_t - 0.52) / 0.48)
        };
        let upper_col = lerp3(cyan, violet, clamp01(grad_t * 0.85 + 0.15));

        // Combine rich luminous aurora layers (keep vibrant cyan/indigo/violet saturation!)
        sc[0] += aurora_col[0] * (ribbon1_core * 0.78 + ribbon1_glow * 0.42)
            + upper_col[0] * (ribbon2_core * 0.48 + ribbon2_glow * 0.24)
            + indigo[0] * lower_glow * 0.34;
        sc[1] += aurora_col[1] * (ribbon1_core * 0.80 + ribbon1_glow * 0.42)
            + upper_col[1] * (ribbon2_core * 0.48 + ribbon2_glow * 0.24)
            + cyan[1] * lower_glow * 0.26;
        sc[2] += aurora_col[2] * (ribbon1_core * 0.90 + ribbon1_glow * 0.48)
            + upper_col[2] * (ribbon2_core * 0.54 + ribbon2_glow * 0.28)
            + violet[2] * lower_glow * 0.44;

        // Subtle crisp wave crest sheen (restrained so the central play prism pops starkly!)
        let crest = (-dist1 * dist1 * 64.0).exp() * 0.20;
        sc[0] += ice[0] * crest;
        sc[1] += ice[1] * crest;
        sc[2] += ice[2] * crest;

        // Crisp pinpoint cosmic stars inside upper display corners
        for &(stx, sty, strad, stbright) in &[
            (-0.72f32, -0.60f32, 0.024f32, 0.95f32),
            (-0.48, -0.74, 0.017, 0.78),
            (0.70, -0.64, 0.022, 0.92),
            (0.54, -0.36, 0.015, 0.72),
            (-0.75, 0.48, 0.017, 0.65),
            (0.76, 0.44, 0.019, 0.75),
        ] {
            let sd = (sx - stx).hypot(sy - sty);
            let s_glow = (-((sd / strad).powi(2)) * 2.5).exp() * stbright;
            sc[0] += ice[0] * s_glow;
            sc[1] += ice[1] * s_glow;
            sc[2] += ice[2] * s_glow;
        }

        // Diagonal top-left glass reflection sheen over the display portal
        let diag = (sx * 0.55 + sy * 0.85 + 0.55).clamp(-1.0, 1.0);
        let glass_sheen = (1.0 - smoothstep(-0.08, 0.22, diag)) * 0.10;
        sc[0] += glass_sheen;
        sc[1] += glass_sheen * 1.08;
        sc[2] += glass_sheen * 1.15;

        // Deep subtle backdrop contrast well behind central play prism so silhouette is razor-sharp at 16px!
        let center_d = (x - 0.02).hypot(y + 0.02);
        let contrast_well = (-(center_d / 0.36).powi(2)).exp() * 0.48;
        sc[0] *= 1.0 - contrast_well;
        sc[1] *= 1.0 - contrast_well;
        sc[2] *= 1.0 - contrast_well;

        let mut portal_col = lerp3(bezel_col, sc, screen_mask);

        // Crisp inner specular rim along display opening
        let inner_rim = 1.0 - smoothstep(0.0, 0.016, screen_d.abs());
        let inner_rim_col = lerp3(ice, cyan, 0.5);
        portal_col = lerp3(portal_col, inner_rim_col, inner_rim * 0.34);

        col = lerp3(col, portal_col, frame_mask);
    }

    // 5. Luminous Rounded Motion / Play Prism at the Center ("Live Animated Wallpapers")
    // Optically centered slightly right (+0.03) with smooth rounded corners (`-0.040` fillet)
    let p_a = [-0.150, -0.215];
    let p_b = [-0.150, 0.175];
    let p_c = [0.235, -0.020];
    let tri_d = sd_triangle([x, y], p_a, p_b, p_c) - 0.040;

    // Crisp drop shadow right behind the play prism for instant figure-ground separation at 16px
    let tri_shadow_d = sd_triangle([x, y - 0.025], p_a, p_b, p_c) - 0.045;
    let tri_shadow = (1.0 - smoothstep(-0.02, 0.11, tri_shadow_d)) * 0.62;
    col[0] *= 1.0 - tri_shadow;
    col[1] *= 1.0 - tri_shadow;
    col[2] *= 1.0 - tri_shadow;

    // Subtle electric cyan rim aura around play prism
    let prism_glow = (-(tri_d.max(0.0) / 0.11).powi(2)).exp() * 0.36;
    col[0] += cyan[0] * prism_glow * 0.80;
    col[1] += cyan[1] * prism_glow * 0.92;
    col[2] += cyan[2] * prism_glow * 1.05;

    let prism_mask = 1.0 - smoothstep(-aa, aa, tri_d);
    if prism_mask > 0.0 {
        let pt = clamp01((y + 0.24) / 0.45);
        let px_t = clamp01((x + 0.18) / 0.45);
        let mut prism_col = lerp3([1.0, 1.0, 1.0], ice, pt * 0.45 + px_t * 0.22);
        let edge_t = smoothstep(-0.070, -0.005, tri_d) * pt;
        prism_col = lerp3(prism_col, cyan, edge_t * 0.30);
        col = lerp3(col, prism_col, prism_mask);
    }

    // 6. Crisp Thin Outer Squircle Specular Glass Rim Highlight
    let rim_band = (1.0 - smoothstep(0.0, 0.019, (squircle_d + 0.010).abs()))
        * (1.0 - smoothstep(-aa, aa, squircle_d));
    if rim_band > 0.0 {
        let rim_dir = clamp01((-x * 0.55 - y * 0.85) * 0.5 + 0.5);
        let rim_col = lerp3(
            [40.0 / 255.0, 54.0 / 255.0, 86.0 / 255.0],
            lerp3(cyan, [1.0, 1.0, 1.0], 0.48),
            rim_dir.powf(1.25),
        );
        col = lerp3(col, rim_col, rim_band * (0.42 + 0.48 * rim_dir));
    }

    [
        clamp01(col[0]),
        clamp01(col[1]),
        clamp01(col[2]),
        clamp01(outer_alpha),
    ]
}

fn render_master_icon(size: u32) -> RgbaImage {
    let mut img = RgbaImage::new(size, size);
    let ss = 4usize; // 4x4 = 16x supersampling AA
    let inv_size = 2.0 / size as f32;
    let inv_ss = 1.0 / ss as f32;
    let aa = (1.15 / size as f32).max(0.0012);

    for py in 0..size {
        for px in 0..size {
            let mut acc_r = 0.0f32;
            let mut acc_g = 0.0f32;
            let mut acc_b = 0.0f32;
            let mut acc_a = 0.0f32;
            for sy in 0..ss {
                let fy = (py as f32 + (sy as f32 + 0.5) * inv_ss) * inv_size - 1.0;
                for sx in 0..ss {
                    let fx = (px as f32 + (sx as f32 + 0.5) * inv_ss) * inv_size - 1.0;
                    let s = eval_icon_sample(fx, fy, aa);
                    // Premultiply RGB by alpha for halo-free anti-aliasing
                    acc_r += s[0] * s[3];
                    acc_g += s[1] * s[3];
                    acc_b += s[2] * s[3];
                    acc_a += s[3];
                }
            }
            let n = (ss * ss) as f32;
            let a = (acc_a / n).clamp(0.0, 1.0);
            let (r, g, b) = if a > 0.0005 {
                (
                    (acc_r / acc_a).clamp(0.0, 1.0),
                    (acc_g / acc_a).clamp(0.0, 1.0),
                    (acc_b / acc_a).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 0.0, 0.0)
            };
            img.put_pixel(
                px,
                py,
                Rgba([
                    (r * 255.0).round() as u8,
                    (g * 255.0).round() as u8,
                    (b * 255.0).round() as u8,
                    (a * 255.0).round() as u8,
                ]),
            );
        }
    }
    img
}

/// Downscale cleanly with Lanczos3, applying subtle optical contrast & crisp rim lift at small
/// sizes (16px..32px) so the emblem reads razor-sharp in the Windows System Tray and Titlebar.
fn make_sized_icon(master: &RgbaImage, size: u32) -> RgbaImage {
    let mut resized = image::imageops::resize(master, size, size, FilterType::Lanczos3);
    if size <= 32 {
        let boost = if size <= 16 { 1.16f32 } else { 1.08f32 };
        for p in resized.pixels_mut() {
            if p[3] > 20 {
                // Slight vibrancy/contrast lift so small 16px/24px/32px tray icons never look muddy
                for c in 0..3 {
                    let v = p[c] as f32 / 255.0;
                    let lifted = ((v - 0.06) * boost + 0.06).clamp(0.0, 1.0);
                    p[c] = (lifted * 255.0).round() as u8;
                }
            }
        }
    }
    resized
}

fn encode_png_bytes(img: &RgbaImage) -> Vec<u8> {
    let mut buf = Vec::new();
    let enc = image::codecs::png::PngEncoder::new_with_quality(
        &mut buf,
        image::codecs::png::CompressionType::Best,
        image::codecs::png::FilterType::Adaptive,
    );
    enc.write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        image::ExtendedColorType::Rgba8,
    )
    .expect("PNG encode failed");
    buf
}

/// Pack PNG-compressed multi-resolution Windows ICO (`16, 24, 32, 48, 64, 128, 256`).
fn write_multi_res_ico(path: &Path, frames: &[(u32, Vec<u8>)]) {
    let count = frames.len() as u16;
    let mut out = Vec::new();
    // ICONDIR header (6 bytes)
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6u32 + (frames.len() as u32) * 16u32;
    for (size, png) in frames {
        let dim_byte = if *size >= 256 { 0u8 } else { *size as u8 };
        out.push(dim_byte); // width
        out.push(dim_byte); // height
        out.push(0u8); // color count
        out.push(0u8); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // color planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&offset.to_le_bytes());
        offset += png.len() as u32;
    }
    for (_, png) in frames {
        out.extend_from_slice(png);
    }

    let mut f = File::create(path).expect("Failed to create assets/icon.ico");
    f.write_all(&out).expect("Failed to write assets/icon.ico");
}

/// Render a rich 1280x640 deep obsidian nebula + aurora horizon backdrop with the flagship
/// emblem composited on the left, ready for crisp native Windows 11 typography overlay.
fn render_banner_background(master_icon: &RgbaImage) -> RgbaImage {
    let w = 1280u32;
    let h = 640u32;
    let mut img = RgbaImage::new(w, h);

    let cyan = [56.0 / 255.0, 189.0 / 255.0, 248.0 / 255.0];
    let indigo = [99.0 / 255.0, 102.0 / 255.0, 241.0 / 255.0];
    let violet = [168.0 / 255.0, 85.0 / 255.0, 247.0 / 255.0];

    // Deterministic starfield hash
    let mut stars: Vec<(f32, f32, f32, f32)> = Vec::new();
    let mut seed: u64 = 0x5EED_4099_1234_ABCD;
    let mut next_f32 = || -> f32 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((seed >> 40) as f32) / ((1u64 << 24) as f32)
    };
    for _ in 0..170 {
        let sx = next_f32() * w as f32;
        let sy = next_f32() * h as f32;
        let sr = 0.7 + next_f32() * 1.9;
        let sb = 0.25 + next_f32() * 0.75;
        stars.push((sx, sy, sr, sb));
    }

    for py in 0..h {
        let v = py as f32 / h as f32;
        for px in 0..w {
            let u = px as f32 / w as f32;

            // Deep studio obsidian canvas (#050810 -> #0A101D) for crisp high-contrast typography
            let mut r = lerp(5.0 / 255.0, 10.0 / 255.0, (1.0 - v) * 0.55 + u * 0.18);
            let mut g = lerp(8.0 / 255.0, 15.0 / 255.0, (1.0 - v) * 0.55 + u * 0.18);
            let mut b = lerp(16.0 / 255.0, 29.0 / 255.0, (1.0 - v) * 0.55 + u * 0.22);

            // Soft luminous emblem halo behind left emblem center (u=0.22, v=0.50)
            let dx_e = (u - 0.22) * 2.0;
            let dy_e = v - 0.50;
            let emblem_glow = (-dx_e * dx_e * 2.9 - dy_e * dy_e * 4.2).exp();
            r += cyan[0] * emblem_glow * 0.20 + indigo[0] * emblem_glow * 0.14;
            g += cyan[1] * emblem_glow * 0.22 + indigo[1] * emblem_glow * 0.12;
            b += cyan[2] * emblem_glow * 0.26 + indigo[2] * emblem_glow * 0.20;

            // Sweeping atmospheric aurora nebula ribbon kept subtle behind right-side copy
            let wave_a = 0.64 + 0.14 * (u * 5.0 - 0.8).sin() - 0.20 * u;
            let da = v - wave_a;
            let aura_a = (-da * da * 18.0).exp() * 0.20 + (-da * da * 4.5).exp() * 0.10;
            let wave_b = 0.24 - 0.09 * (u * 4.2 + 0.9).cos() + 0.12 * u;
            let db = v - wave_b;
            let aura_b = (-db * db * 22.0).exp() * 0.14 + (-db * db * 5.5).exp() * 0.07;

            let ct = clamp01(u * 1.1 - 0.05);
            let wave_col = if ct < 0.55 {
                lerp3(cyan, indigo, ct / 0.55)
            } else {
                lerp3(indigo, violet, (ct - 0.55) / 0.45)
            };
            r += wave_col[0] * aura_a + violet[0] * aura_b * 0.72;
            g += wave_col[1] * aura_a + cyan[1] * aura_b * 0.50;
            b += wave_col[2] * aura_a + indigo[2] * aura_b * 0.95;

            // Subtle architectural studio dot-grid texture (very faint 3% opacity)
            let gx = (px % 32) as f32;
            let gy = (py % 32) as f32;
            if gx < 1.2 && gy < 1.2 {
                let grid_fade = (1.0 - (u - 0.55).abs() * 1.4).clamp(0.0, 1.0)
                    * (1.0 - (v - 0.5).abs() * 1.5).clamp(0.0, 1.0);
                r += 0.032 * grid_fade;
                g += 0.048 * grid_fade;
                b += 0.072 * grid_fade;
            }

            // Subtle geometric orbital ring accent radiating softly from the emblem
            let ring_dist = ((px as f32 - 280.0).hypot(py as f32 - 320.0) - 210.0).abs();
            let ring = (1.0 - smoothstep(0.0, 2.2, ring_dist)) * 0.14;
            let ring2_dist = ((px as f32 - 280.0).hypot(py as f32 - 320.0) - 295.0).abs();
            let ring2 = (1.0 - smoothstep(0.0, 1.8, ring2_dist)) * 0.07;
            r += cyan[0] * ring + indigo[0] * ring2;
            g += cyan[1] * ring + indigo[1] * ring2;
            b += cyan[2] * ring + indigo[2] * ring2;

            // Gentle corner vignette for premium studio focus
            let vig = 1.0 - (((u - 0.5) * 1.35).powi(2) + ((v - 0.5) * 1.35).powi(2)) * 0.34;
            let vig = vig.clamp(0.55, 1.0);

            img.put_pixel(
                px,
                py,
                Rgba([
                    (clamp01(r * vig) * 255.0).round() as u8,
                    (clamp01(g * vig) * 255.0).round() as u8,
                    (clamp01(b * vig) * 255.0).round() as u8,
                    255,
                ]),
            );
        }
    }

    // Paint crisp stars
    for &(sx, sy, sr, sb) in &stars {
        let x0 = (sx - sr * 2.5).floor().max(0.0) as u32;
        let x1 = (sx + sr * 2.5).ceil().min((w - 1) as f32) as u32;
        let y0 = (sy - sr * 2.5).floor().max(0.0) as u32;
        let y1 = (sy + sr * 2.5).ceil().min((h - 1) as f32) as u32;
        for py in y0..=y1 {
            for px in x0..=x1 {
                let d = (px as f32 - sx).hypot(py as f32 - sy);
                let g = (-((d / sr).powi(2)) * 2.2).exp() * sb * 0.85;
                if g > 0.01 {
                    let p = img.get_pixel_mut(px, py);
                    p[0] = (p[0] as f32 + g * 215.0).min(255.0) as u8;
                    p[1] = (p[1] as f32 + g * 235.0).min(255.0) as u8;
                    p[2] = (p[2] as f32 + g * 255.0).min(255.0) as u8;
                }
            }
        }
    }

    // Composite the 300x300 flagship emblem cleanly on the left (center at x=280, y=320)
    let icon_sz = 300u32;
    let emblem = image::imageops::resize(master_icon, icon_sz, icon_sz, FilterType::Lanczos3);
    let ox = 280 - (icon_sz as i32 / 2);
    let oy = 320 - (icon_sz as i32 / 2);
    for ey in 0..icon_sz {
        for ex in 0..icon_sz {
            let src = emblem.get_pixel(ex, ey);
            let a = src[3] as f32 / 255.0;
            if a <= 0.002 {
                continue;
            }
            let bx = ox + ex as i32;
            let by = oy + ey as i32;
            if bx >= 0 && bx < w as i32 && by >= 0 && by < h as i32 {
                let dst = img.get_pixel_mut(bx as u32, by as u32);
                dst[0] = (src[0] as f32 * a + dst[0] as f32 * (1.0 - a)).round() as u8;
                dst[1] = (src[1] as f32 * a + dst[1] as f32 * (1.0 - a)).round() as u8;
                dst[2] = (src[2] as f32 * a + dst[2] as f32 * (1.0 - a)).round() as u8;
            }
        }
    }

    img
}

/// Visual QA contact sheet showing the icon across all Windows resolutions on BOTH dark and light taskbars.
fn render_contact_sheet(frames: &[(u32, RgbaImage)]) -> RgbaImage {
    let w = 960u32;
    let h = 420u32;
    let mut sheet = RgbaImage::new(w, h);
    for y in 0..h {
        let bg = if y < h / 2 {
            Rgba([14, 18, 28, 255]) // Windows 11 Dark Taskbar
        } else {
            Rgba([238, 241, 247, 255]) // Windows 11 Light Taskbar
        };
        for x in 0..w {
            sheet.put_pixel(x, y, bg);
        }
    }
    let mut cur_x = 32u32;
    for &(sz, ref img) in frames.iter().rev() {
        let draw_sz = sz.min(180);
        let scaled = if sz == draw_sz {
            img.clone()
        } else {
            image::imageops::resize(img, draw_sz, draw_sz, FilterType::Lanczos3)
        };
        for row in 0..2u32 {
            let cy = if row == 0 { h / 4 } else { (h * 3) / 4 };
            let oy = cy.saturating_sub(draw_sz / 2);
            for iy in 0..draw_sz {
                for ix in 0..draw_sz {
                    let s = scaled.get_pixel(ix, iy);
                    let a = s[3] as f32 / 255.0;
                    if a <= 0.002 {
                        continue;
                    }
                    let px = cur_x + ix;
                    let py = oy + iy;
                    if px < w && py < h {
                        let d = sheet.get_pixel_mut(px, py);
                        d[0] = (s[0] as f32 * a + d[0] as f32 * (1.0 - a)).round() as u8;
                        d[1] = (s[1] as f32 * a + d[1] as f32 * (1.0 - a)).round() as u8;
                        d[2] = (s[2] as f32 * a + d[2] as f32 * (1.0 - a)).round() as u8;
                    }
                }
            }
        }
        cur_x += draw_sz + 32;
    }
    sheet
}

fn main() {
    let assets_dir = Path::new("assets");
    fs::create_dir_all(assets_dir).expect("Failed to create assets/");

    println!("Rendering 1024x1024 flagship OurWallpaper emblem (4x4 = 16x SSAA)...");
    let master = render_master_icon(1024);
    let master_png = encode_png_bytes(&master);
    fs::write(assets_dir.join("icon_1024.png"), &master_png).expect("write icon_1024.png");
    println!("  Wrote assets/icon_1024.png ({} bytes)", master_png.len());

    let ico_sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let mut ico_frames_png: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut sheet_frames: Vec<(u32, RgbaImage)> = Vec::new();

    for &sz in &ico_sizes {
        let img = make_sized_icon(&master, sz);
        let png = encode_png_bytes(&img);
        if sz == 128 {
            fs::write(assets_dir.join("icon_128.png"), &png).expect("write icon_128.png");
            println!("  Wrote assets/icon_128.png ({} bytes)", png.len());
        } else if sz == 32 {
            fs::write(assets_dir.join("icon_32.png"), &png).expect("write icon_32.png");
            println!("  Wrote assets/icon_32.png ({} bytes)", png.len());
        }
        sheet_frames.push((sz, img));
        ico_frames_png.push((sz, png));
    }

    let ico_path = assets_dir.join("icon.ico");
    write_multi_res_ico(&ico_path, &ico_frames_png);
    let ico_len = fs::metadata(&ico_path).map(|m| m.len()).unwrap_or(0);
    println!(
        "  Wrote assets/icon.ico ({ico_len} bytes, {} resolutions: {:?})",
        ico_sizes.len(),
        ico_sizes
    );

    println!("Rendering 1280x640 studio banner canvas...");
    let banner_bg = render_banner_background(&master);
    fs::create_dir_all("target").ok();
    fs::write("target/banner_bg.png", encode_png_bytes(&banner_bg)).expect("write target/banner_bg.png");
    let sheet = render_contact_sheet(&sheet_frames);
    fs::write("target/icon_contact_sheet.png", encode_png_bytes(&sheet))
        .expect("write target/icon_contact_sheet.png");
    println!("Done!");
}
