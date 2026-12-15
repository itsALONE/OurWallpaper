//! Reproducible brand asset pipeline for OurWallpaper.
//!
//! Run with: `cargo run --release --example generate_brand_assets`
//!
//! If `assets/icon_custom.png` or `assets/icon_custom.png.png` exists, it ingests that
//! official logo artwork using border-seeded exterior flood-fill (preserving 100% solid
//! opaque inner white geometry), edge de-fringing, tight trim + 4.5% Windows 11 margin,
//! and 16-bit premultiplied-alpha Lanczos3 resampling. Otherwise it loads the already-
//! exported `assets/icon_1024.png` master to regenerate derived icon sizes & banner assets.
//!
//! Produces:
//! - `assets/icon_1024.png` (1024x1024 transparent RGBA master)
//! - `assets/icon_128.png`  (128x128 embedded PNG for Control Panel titlebar/taskbar & Sidebar)
//! - `assets/icon_32.png`   (32x32 embedded PNG for Windows 11 dark & light system tray)
//! - `assets/icon.ico`      (7-size PNG-compressed Windows ICO: 16, 24, 32, 48, 64, 128, 256)
//! - `target/banner_bg.png` (1280x640 studio backdrop with composited emblem for `scripts/compose_banner.ps1`)
//! - `target/icon_contact_sheet.png` (QA sheet across 256..16px on dark & light taskbars)

use image::imageops::FilterType;
use image::{ImageBuffer, ImageEncoder, Rgba, RgbaImage};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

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

/// Returns `true` if a pixel reachable from the outer image border belongs to the exterior
/// background (either transparent/faint AI-cutout dust OR solid/near-white exterior paper).
/// Strictly rejects saturated blue foreground pixels so BFS never crosses into the icon interior.
#[inline]
fn is_exterior_background_pixel(p: Rgba<u8>) -> bool {
    let [r, g, b, a] = p.0;
    if a <= 48 {
        return true;
    }
    let max_c = r.max(g).max(b);
    let min_c = r.min(g).min(b);
    let chroma = max_c - min_c;
    // Near-white low-chroma exterior background (never reached inside the closed blue perimeter)
    r >= 225 && g >= 225 && b >= 225 && chroma <= 26
}

/// Premultiplied-alpha 16-bit Lanczos3 resampling: guarantees zero dark/white edge haloing
/// when downscaling transparent icons to any target dimension.
fn resize_premultiplied_lanczos3(src: &RgbaImage, dst_w: u32, dst_h: u32) -> RgbaImage {
    let (sw, sh) = src.dimensions();
    let mut pm: ImageBuffer<Rgba<u16>, Vec<u16>> = ImageBuffer::new(sw, sh);
    for (x, y, p) in src.enumerate_pixels() {
        let a = p[3] as f32 / 255.0;
        let r = ((p[0] as f32 / 255.0) * a * 65535.0).round() as u16;
        let g = ((p[1] as f32 / 255.0) * a * 65535.0).round() as u16;
        let b = ((p[2] as f32 / 255.0) * a * 65535.0).round() as u16;
        let a16 = (a * 65535.0).round() as u16;
        pm.put_pixel(x, y, Rgba([r, g, b, a16]));
    }

    let resized_pm = image::imageops::resize(&pm, dst_w, dst_h, FilterType::Lanczos3);
    let mut out = RgbaImage::new(dst_w, dst_h);
    for (x, y, p) in resized_pm.enumerate_pixels() {
        let a = p[3] as f32 / 65535.0;
        if a <= 0.002 {
            out.put_pixel(x, y, Rgba([0, 0, 0, 0]));
        } else {
            let r = ((p[0] as f32 / 65535.0) / a).clamp(0.0, 1.0);
            let g = ((p[1] as f32 / 65535.0) / a).clamp(0.0, 1.0);
            let b = ((p[2] as f32 / 65535.0) / a).clamp(0.0, 1.0);
            out.put_pixel(
                x,
                y,
                Rgba([
                    (r * 255.0).round() as u8,
                    (g * 255.0).round() as u8,
                    (b * 255.0).round() as u8,
                    (a.clamp(0.0, 1.0) * 255.0).round() as u8,
                ]),
            );
        }
    }
    out
}

/// Process a raw logo image into a crisp 1024x1024 transparent RGBA master:
/// 1. Border-seeded flood-fill marks ONLY exterior pixels outside the cobalt rounded square.
/// 2. Interior white emblem & cobalt square are sealed 100% opaque (never touched by keying).
/// 3. Outer 2px anti-aliased boundary is color-defringed toward true local cobalt blue so there
///    is zero white/gray halo on dark or light Windows 11 taskbars.
/// 4. Tightly trimmed to the squircle bounds and centered in 1024x1024 with ~4.5% balanced padding.
fn process_custom_logo_to_master(src_path: &Path) -> RgbaImage {
    let mut img = image::open(src_path)
        .unwrap_or_else(|e| panic!("Failed to open custom icon {}: {e}", src_path.display()))
        .to_rgba8();
    let (w, h) = img.dimensions();
    let total = (w as usize) * (h as usize);

    // 1. Border-seeded BFS flood-fill (4-connected) strictly over exterior background pixels.
    let mut exterior = vec![false; total];
    let mut queue: VecDeque<(u32, u32)> = VecDeque::new();

    let try_seed = |x: u32, y: u32, ext: &mut [bool], q: &mut VecDeque<(u32, u32)>| {
        let idx = (y as usize) * (w as usize) + (x as usize);
        if !ext[idx] && is_exterior_background_pixel(*img.get_pixel(x, y)) {
            ext[idx] = true;
            q.push_back((x, y));
        }
    };

    for x in 0..w {
        try_seed(x, 0, &mut exterior, &mut queue);
        try_seed(x, h - 1, &mut exterior, &mut queue);
    }
    for y in 0..h {
        try_seed(0, y, &mut exterior, &mut queue);
        try_seed(w - 1, y, &mut exterior, &mut queue);
    }

    while let Some((x, y)) = queue.pop_front() {
        let neighbors = [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ];
        for (nx, ny) in neighbors {
            if nx < w && ny < h {
                let nidx = (ny as usize) * (w as usize) + (nx as usize);
                if !exterior[nidx] && is_exterior_background_pixel(*img.get_pixel(nx, ny)) {
                    exterior[nidx] = true;
                    queue.push_back((nx, ny));
                }
            }
        }
    }

    // 2. Compute distance (0..=4) from exterior so we distinguish:
    //    - Pure exterior (exterior == true)
    //    - 2px outer AA transition rim (distance 1..=2 inside, or 1 outside with blue chroma)
    //    - Deep interior (distance >= 3 inside -> seal 100% opaque A=255)
    let mut near_exterior = vec![false; total];
    for y in 0..h {
        for x in 0..w {
            let idx = (y as usize) * (w as usize) + (x as usize);
            if exterior[idx] {
                continue;
            }
            let mut touches_ext = false;
            'outer: for dy in -2i32..=2 {
                for dx in -2i32..=2 {
                    let nx = x as i32 + dx;
                    let ny = y as i32 + dy;
                    if nx >= 0 && nx < w as i32 && ny >= 0 && ny < h as i32 {
                        let nidx = (ny as usize) * (w as usize) + (nx as usize);
                        if exterior[nidx] {
                            touches_ext = true;
                            break 'outer;
                        }
                    }
                }
            }
            near_exterior[idx] = touches_ext;
        }
    }

    // Sample average pure opaque rim color from clean interior pixels just behind the AA rim (3..=6px in)
    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut cnt = 0u64;
    for y in 0..h {
        for x in 0..w {
            let idx = (y as usize) * (w as usize) + (x as usize);
            if !exterior[idx] && !near_exterior[idx] {
                let p = *img.get_pixel(x, y);
                // Only count saturated cobalt rim pixels (skip interior white emblem)
                if p[3] >= 250 && p[2] > p[0].saturating_add(80) {
                    sum_r += p[0] as u64;
                    sum_g += p[1] as u64;
                    sum_b += p[2] as u64;
                    cnt += 1;
                }
            }
        }
    }
    let rim_rgb: [u8; 3] = [
        sum_r.checked_div(cnt).unwrap_or(40) as u8,
        sum_g.checked_div(cnt).unwrap_or(66) as u8,
        sum_b.checked_div(cnt).unwrap_or(226) as u8,
    ];
    println!(
        "  Detected solid cobalt rim color: RGB({}, {}, {}) from {} samples",
        rim_rgb[0], rim_rgb[1], rim_rgb[2], cnt
    );

    // 3. Clean exterior dust, defringe outer AA rim, and seal deep interior to A=255.
    let src_copy = img.clone();
    for y in 0..h {
        for x in 0..w {
            let idx = (y as usize) * (w as usize) + (x as usize);
            let p = *src_copy.get_pixel(x, y);
            if exterior[idx] {
                // Check if this exterior pixel is immediately adjacent (1px) to solid interior AND
                // already holds a valid bluish AA sub-pixel (not stray gray/white dust).
                let mut adj_interior = false;
                for (dx, dy) in [(-1i32, 0), (1, 0), (0, -1), (0, 1)] {
                    let nx = x as i32 + dx;
                    let ny = y as i32 + dy;
                    if nx >= 0 && nx < w as i32 && ny >= 0 && ny < h as i32 {
                        let nidx = (ny as usize) * (w as usize) + (nx as usize);
                        if !exterior[nidx] {
                            adj_interior = true;
                            break;
                        }
                    }
                }
                if adj_interior && p[3] > 2 && p[2] > p[0].saturating_add(40) {
                    // Preserve smooth outer sub-pixel alpha but replace contaminated RGB with pure cobalt!
                    img.put_pixel(x, y, Rgba([rim_rgb[0], rim_rgb[1], rim_rgb[2], p[3]]));
                } else {
                    img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
                }
            } else if near_exterior[idx] {
                // On the outer 2px boundary of the cobalt squircle:
                // If original was matte-blended against white (`A == 255` with elevated R/G), recover alpha;
                // otherwise keep smooth alpha and replace RGB with clean cobalt rim color to kill any halo.
                let alpha = if p[3] < 252 {
                    p[3]
                } else {
                    // Check if white-matted (R & G lifted proportionally toward 255 compared to rim_rgb)
                    let lift_r = (p[0] as f32 - rim_rgb[0] as f32) / (255.0 - rim_rgb[0] as f32);
                    let lift_g = (p[1] as f32 - rim_rgb[1] as f32) / (255.0 - rim_rgb[1] as f32);
                    let white_frac = lift_r.min(lift_g).clamp(0.0, 1.0);
                    if white_frac > 0.08 {
                        ((1.0 - white_frac) * 255.0).round() as u8
                    } else {
                        255
                    }
                };
                if alpha < 252 {
                    img.put_pixel(x, y, Rgba([rim_rgb[0], rim_rgb[1], rim_rgb[2], alpha]));
                } else {
                    img.put_pixel(x, y, Rgba([p[0], p[1], p[2], 255]));
                }
            } else {
                // Deep interior (cobalt body + pure white interlocking frames): guarantee 100% solid opaque!
                img.put_pixel(x, y, Rgba([p[0], p[1], p[2], 255]));
            }
        }
    }

    // 4. Tightly measure opaque bounding box (`A >= 128`) and keep +2px AA margin around it.
    let mut min_x = w;
    let mut max_x = 0u32;
    let mut min_y = h;
    let mut max_y = 0u32;
    for y in 0..h {
        for x in 0..w {
            if img.get_pixel(x, y)[3] >= 128 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    assert!(min_x < max_x && min_y < max_y, "Custom icon appears empty");

    let crop_x0 = min_x.saturating_sub(2);
    let crop_y0 = min_y.saturating_sub(2);
    let crop_x1 = (max_x + 2).min(w - 1);
    let crop_y1 = (max_y + 2).min(h - 1);
    let cw = crop_x1 - crop_x0 + 1;
    let ch = crop_y1 - crop_y0 + 1;
    let side = cw.max(ch);

    // Center cropped emblem into an exact square before scaling so aspect ratio is 100% preserved.
    let mut square = RgbaImage::from_pixel(side, side, Rgba([0, 0, 0, 0]));
    let off_x = (side - cw) / 2;
    let off_y = (side - ch) / 2;
    for y in 0..ch {
        for x in 0..cw {
            let p = *img.get_pixel(crop_x0 + x, crop_y0 + y);
            square.put_pixel(off_x + x, off_y + y, p);
        }
    }

    // 5. Place into 1024x1024 master with ~4.5% balanced padding (46px each side -> 932x932 emblem),
    // matching native Windows 11 taskbar / Fluent icon optical scale.
    let master_sz = 1024u32;
    let pad = 46u32; // 46 / 1024 = 4.49% margin
    let inner_sz = master_sz - pad * 2; // 932x932
    let scaled = resize_premultiplied_lanczos3(&square, inner_sz, inner_sz);

    let mut master = RgbaImage::from_pixel(master_sz, master_sz, Rgba([0, 0, 0, 0]));
    for y in 0..inner_sz {
        for x in 0..inner_sz {
            master.put_pixel(pad + x, pad + y, *scaled.get_pixel(x, y));
        }
    }
    println!(
        "  Trimmed ({w}x{h} -> bbox {min_x}..{max_x}, {min_y}..{max_y}) -> 1024x1024 with 4.5% padding ({inner_sz}x{inner_sz} emblem)"
    );
    master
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

/// Render a rich 1280x640 deep obsidian nebula + cobalt/cyan horizon backdrop with the official
/// OurWallpaper cobalt emblem composited on the left with subtle ambient glow and soft shadow.
fn render_banner_background(master_icon: &RgbaImage) -> RgbaImage {
    let w = 1280u32;
    let h = 640u32;
    let mut img = RgbaImage::new(w, h);

    let cobalt = [40.0 / 255.0, 66.0 / 255.0, 226.0 / 255.0]; // #2842E2 official icon blue
    let cyan = [56.0 / 255.0, 189.0 / 255.0, 248.0 / 255.0]; // #38BDF8 studio cyan
    let indigo = [99.0 / 255.0, 102.0 / 255.0, 241.0 / 255.0]; // #6366F1 studio indigo
    let violet = [139.0 / 255.0, 92.0 / 255.0, 246.0 / 255.0]; // #8B5CF6 accent violet

    // Deterministic starfield hash
    let mut stars: Vec<(f32, f32, f32, f32)> = Vec::new();
    let mut seed: u64 = 0x5EED_4099_1234_ABCD;
    let mut next_f32 = || -> f32 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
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

            // Deep studio obsidian canvas (#050810 -> #0A101F)
            let mut r = lerp(5.0 / 255.0, 10.0 / 255.0, (1.0 - v) * 0.55 + u * 0.18);
            let mut g = lerp(8.0 / 255.0, 15.0 / 255.0, (1.0 - v) * 0.55 + u * 0.18);
            let mut b = lerp(16.0 / 255.0, 31.0 / 255.0, (1.0 - v) * 0.55 + u * 0.22);

            // Cohesive cobalt + electric-cyan halo behind the official emblem center (u=0.22, v=0.50)
            let dx_e = (u - 0.22) * 2.0;
            let dy_e = v - 0.50;
            let emblem_glow = (-dx_e * dx_e * 2.8 - dy_e * dy_e * 4.0).exp();
            r += cobalt[0] * emblem_glow * 0.34 + cyan[0] * emblem_glow * 0.14;
            g += cobalt[1] * emblem_glow * 0.34 + cyan[1] * emblem_glow * 0.16;
            b += cobalt[2] * emblem_glow * 0.40 + cyan[2] * emblem_glow * 0.18;

            // Sweeping atmospheric aurora nebula ribbon kept subtle behind right-side copy
            let wave_a = 0.64 + 0.14 * (u * 5.0 - 0.8).sin() - 0.20 * u;
            let da = v - wave_a;
            let aura_a = (-da * da * 18.0).exp() * 0.20 + (-da * da * 4.5).exp() * 0.10;
            let wave_b = 0.24 - 0.09 * (u * 4.2 + 0.9).cos() + 0.12 * u;
            let db = v - wave_b;
            let aura_b = (-db * db * 22.0).exp() * 0.13 + (-db * db * 5.5).exp() * 0.06;

            let ct = clamp01(u * 1.1 - 0.05);
            let wave_col = if ct < 0.55 {
                lerp3(cyan, cobalt, ct / 0.55)
            } else {
                lerp3(cobalt, violet, (ct - 0.55) / 0.45)
            };
            r += wave_col[0] * aura_a + violet[0] * aura_b * 0.65;
            g += wave_col[1] * aura_a + indigo[1] * aura_b * 0.48;
            b += wave_col[2] * aura_a + cobalt[2] * aura_b * 0.95;

            // Subtle architectural studio dot-grid texture
            let gx = (px % 32) as f32;
            let gy = (py % 32) as f32;
            if gx < 1.2 && gy < 1.2 {
                let grid_fade = (1.0 - (u - 0.55).abs() * 1.4).clamp(0.0, 1.0)
                    * (1.0 - (v - 0.5).abs() * 1.5).clamp(0.0, 1.0);
                r += 0.030 * grid_fade;
                g += 0.046 * grid_fade;
                b += 0.078 * grid_fade;
            }

            // Geometric orbital ring accents radiating softly around the emblem
            let dist_emblem = (px as f32 - 280.0).hypot(py as f32 - 320.0);
            let ring = (1.0 - smoothstep(0.0, 2.2, (dist_emblem - 210.0).abs())) * 0.15;
            let ring2 = (1.0 - smoothstep(0.0, 1.8, (dist_emblem - 295.0).abs())) * 0.07;
            r += cyan[0] * ring + cobalt[0] * ring2;
            g += cyan[1] * ring + cobalt[1] * ring2;
            b += cyan[2] * ring + cobalt[2] * ring2;

            // Soft grounding elevation shadow behind the cobalt emblem (offset +16px down)
            let sh_dx = (px as f32 - 280.0) / 145.0;
            let sh_dy = (py as f32 - 338.0) / 145.0;
            let shadow = (-sh_dx * sh_dx * 1.65 - sh_dy * sh_dy * 1.65).exp() * 0.42;

            // Gentle corner vignette
            let vig = 1.0 - (((u - 0.5) * 1.35).powi(2) + ((v - 0.5) * 1.35).powi(2)) * 0.34;
            let vig = vig.clamp(0.55, 1.0) * (1.0 - shadow);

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

    // Composite the 300x300 official emblem cleanly on the left (center at x=280, y=320)
    let icon_sz = 300u32;
    let emblem = resize_premultiplied_lanczos3(master_icon, icon_sz, icon_sz);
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

/// Visual QA contact sheet showing the icon across all 7 Windows resolutions on BOTH dark
/// (`#0E121C`) and light (`#EEF1F7`) Windows 11 taskbars so any white/gray halo is impossible to miss.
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
            resize_premultiplied_lanczos3(img, draw_sz, draw_sz)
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

fn find_custom_source(assets_dir: &Path) -> Option<PathBuf> {
    for name in ["icon_custom.png", "icon_custom.png.png"] {
        let p = assets_dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn main() {
    let assets_dir = Path::new("assets");
    fs::create_dir_all(assets_dir).expect("Failed to create assets/");

    let master = if let Some(custom_src) = find_custom_source(assets_dir) {
        println!(
            "Processing official logo from {} (border-seeded exterior cleanup + 16-bit premultiplied Lanczos3)...",
            custom_src.display()
        );
        let processed = process_custom_logo_to_master(&custom_src);
        let master_png = encode_png_bytes(&processed);
        fs::write(assets_dir.join("icon_1024.png"), &master_png).expect("write icon_1024.png");
        println!("  Wrote assets/icon_1024.png ({} bytes)", master_png.len());
        processed
    } else {
        let master_path = assets_dir.join("icon_1024.png");
        println!(
            "Loading existing master emblem {}...",
            master_path.display()
        );
        image::open(&master_path)
            .expect("assets/icon_1024.png must exist when no custom source is present")
            .to_rgba8()
    };

    let ico_sizes = [16u32, 24, 32, 48, 64, 128, 256];
    let mut ico_frames_png: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut sheet_frames: Vec<(u32, RgbaImage)> = Vec::new();

    for &sz in &ico_sizes {
        let img = resize_premultiplied_lanczos3(&master, sz, sz);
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
    fs::write("target/banner_bg.png", encode_png_bytes(&banner_bg))
        .expect("write target/banner_bg.png");
    let sheet = render_contact_sheet(&sheet_frames);
    fs::write("target/icon_contact_sheet.png", encode_png_bytes(&sheet))
        .expect("write target/icon_contact_sheet.png");
    println!("Done!");
}
