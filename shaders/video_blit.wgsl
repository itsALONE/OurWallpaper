// OurWallpaper Hardware Video & Static-Image Mastering Shader (WGSL)
// Supports native GPU NV12 (Y R8Unorm + UV Rg8Unorm -> RGB) and BGRA fallback,
// Fill/Crop (0), Fit/Letterbox (1), Stretch (2), real-time GPU Visual Mastering
// (Debanding, Contrast-Adaptive Sharpening, Anime Clean-Sharp, 13-Tap Blur, Contrast,
// Luma-Preserving Saturation, Brightness), static 4K/8K Live Motion Overlays, and OLED Idle Dim/Black.

struct VideoParams {
    screen_size: vec2<f32>,
    video_size: vec2<f32>,
    scaling_mode: u32,
    pixel_format: u32, // 0 = BGRA, 1 = NV12
    brightness: f32,   // 0.30..=1.00 (<= 0.001 defaults to 1.0)
    contrast: f32,     // 0.50..=1.50 (<= 0.001 defaults to 1.0)
    saturation: f32,   // 0.00..=2.00
    blur_radius: f32,  // 0.0..=10.0
    loop_fade: f32,    // 0.0..=1.0 (<= 0.001 defaults to 1.0)
    _pad0: f32,
    framing: vec4<f32>,   // source X, Y, zoom, reserved
    luma: vec4<f32>,
    chroma: vec4<f32>,
    mastering: vec4<f32>, // x = deband (0/1), y = cas_strength (0..1), z = anime_clean (0/1), w = oled_dim (0..1)
    fx_params: vec4<f32>, // x = still_fx_mode (0..4), y = time_secs, z = cursor_nx, w = cursor_ny
};

@group(0) @binding(0)
var<uniform> vp: VideoParams;

@group(0) @binding(1)
var y_or_bgra_tex: texture_2d<f32>;

@group(0) @binding(2)
var uv_tex: texture_2d<f32>;

@group(0) @binding(3)
var video_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) screen_uv: vec2<f32>,
};

// Affine mapping runs only at the three full-screen triangle vertices.
// Clamp the crop center, never the vertices (two lie outside the viewport).
fn framed_uv(uv: vec2<f32>, screen: vec2<f32>, source: vec2<f32>, mode: u32, framing: vec3<f32>) -> vec2<f32> {
    let ratio = (screen.x * source.y) / (screen.y * source.x);
    let aspects = vec2<f32>(ratio, 1.0 / ratio);
    let one = vec2<f32>(1.0);
    var extent = one;
    if (mode == 0u) {
        extent = min(one, aspects);
    } else if (mode == 1u) {
        extent = max(one, aspects);
    }
    extent /= clamp(framing.z, 1.0, 2.5);
    let margin = min(one, extent) * 0.5;
    let center = clamp(framing.xy, margin, one - margin);
    return center + (uv - 0.5) * extent;
}

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    let x = f32(i32(vi & 1u) * 4 - 1);
    let y = f32(i32(vi & 2u) * 2 - 1);
    var out: VsOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    let uv = vec2<f32>((x + 1.0) * 0.5, (1.0 - y) * 0.5);
    out.screen_uv = uv;
    out.uv = framed_uv(uv, max(vp.screen_size, vec2<f32>(1.0)),
        max(vp.video_size, vec2<f32>(1.0)), vp.scaling_mode, vp.framing.xyz);
    return out;
}

fn sample_video_rgb(uv: vec2<f32>) -> vec3<f32> {
    let c = clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0));
    if (vp.pixel_format == 1u) {
        // Native NV12 -> negotiated RGB on GPU (62.5% less PCIe upload bandwidth for 4K)
        let y_raw = textureSampleLevel(y_or_bgra_tex, video_sampler, c, 0.0).r;
        let uv_raw = textureSampleLevel(uv_tex, video_sampler, c, 0.0).rg;
        let y = (y_raw - vp.luma.x / 255.0) * vp.luma.y;
        let cbcr = uv_raw - vec2<f32>(128.0 / 255.0);
        return clamp(
            vec3<f32>(y + vp.chroma.x * cbcr.y,
                      y + dot(vp.chroma.yz, cbcr),
                      y + vp.chroma.w * cbcr.x),
            vec3<f32>(0.0),
            vec3<f32>(1.0)
        );
    }
    return textureSampleLevel(y_or_bgra_tex, video_sampler, c, 0.0).rgb;
}

// Interleaved gradient noise for banding-free spatial jitter and micro-dither.
fn ign_hash(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

fn hash21(p: vec2<f32>) -> f32 {
    let p3 = fract(vec3<f32>(p.x, p.y, p.x) * 0.1031);
    let q = p3 + vec3<f32>(dot(p3, p3.yzx + vec3<f32>(33.33)));
    return fract((q.x + q.y) * q.z);
}

// Multi-tap rotated shader debanding: dissolves 8-bit shadow/sky staircase banding while
// preserving true detail edges whenever neighbor difference exceeds the threshold.
fn apply_deband(uv: vec2<f32>, center: vec3<f32>, frag_xy: vec2<f32>, inv_tex: vec2<f32>) -> vec3<f32> {
    let h1 = ign_hash(frag_xy);
    let h2 = ign_hash(frag_xy + vec2<f32>(17.3, 31.7));
    let angle = h1 * 6.2831853;
    let radius = (4.0 + h2 * 10.0);
    let dir = vec2<f32>(cos(angle), sin(angle)) * radius * inv_tex;
    let ortho = vec2<f32>(-dir.y, dir.x);

    let s0 = sample_video_rgb(uv + dir);
    let s1 = sample_video_rgb(uv - dir);
    let s2 = sample_video_rgb(uv + ortho);
    let s3 = sample_video_rgb(uv - ortho);

    let avg = (s0 + s1 + s2 + s3) * 0.25;
    let diff = abs(center - avg);
    let max_diff = max(diff.r, max(diff.g, diff.b));
    // Stronger blend in smooth low-contrast gradients (8-bit dark bands), zero blur across sharp edges.
    let threshold = 0.028;
    let weight = 1.0 - smoothstep(threshold * 0.35, threshold, max_diff);
    let dither = (h1 + h2 - 1.0) * (0.6 / 255.0);
    return clamp(mix(center, avg, weight) + vec3<f32>(dither), vec3<f32>(0.0), vec3<f32>(1.0));
}

// Clean-room 5-tap Contrast-Adaptive Sharpening (CAS): enhances crisp detail without haloing.
fn apply_cas_sharpen(uv: vec2<f32>, center: vec3<f32>, inv_tex: vec2<f32>, strength: f32) -> vec3<f32> {
    let n = sample_video_rgb(uv + vec2<f32>(0.0, -inv_tex.y));
    let s = sample_video_rgb(uv + vec2<f32>(0.0,  inv_tex.y));
    let w = sample_video_rgb(uv + vec2<f32>(-inv_tex.x, 0.0));
    let e = sample_video_rgb(uv + vec2<f32>( inv_tex.x, 0.0));

    let mn = min(center, min(min(n, s), min(w, e)));
    let mx = max(center, max(max(n, s), max(w, e)));
    let inv_mx = vec3<f32>(1.0) / max(mx, vec3<f32>(0.0001));
    let amp = sqrt(clamp(min(mn, vec3<f32>(1.0) - mx) * inv_mx, vec3<f32>(0.0), vec3<f32>(1.0)));

    let peak = -1.0 / mix(8.0, 5.0, clamp(strength, 0.0, 1.0));
    let weight = amp * peak;
    let rcp = vec3<f32>(1.0) / (vec3<f32>(1.0) + 4.0 * weight);
    let sharp = ((n + s + w + e) * weight + center) * rcp;
    return clamp(mix(center, sharp, clamp(strength, 0.0, 1.0)), vec3<f32>(0.0), vec3<f32>(1.0));
}

// Clean-room Anime Clean-Sharp preset: gently denoises flat cel zones while sharpening dark ink lines.
fn apply_anime_clean_sharp(uv: vec2<f32>, center: vec3<f32>, inv_tex: vec2<f32>) -> vec3<f32> {
    let n = sample_video_rgb(uv + vec2<f32>(0.0, -inv_tex.y));
    let s = sample_video_rgb(uv + vec2<f32>(0.0,  inv_tex.y));
    let w = sample_video_rgb(uv + vec2<f32>(-inv_tex.x, 0.0));
    let e = sample_video_rgb(uv + vec2<f32>( inv_tex.x, 0.0));

    let avg = (n + s + w + e) * 0.25;
    let grad = length(n - s) + length(w - e);
    // Flat cel-shaded interiors get gentle noise cleanup; high-gradient line art gets crisp edge boost.
    let flat_mask = 1.0 - smoothstep(0.03, 0.11, grad);
    let cleaned = mix(center, mix(center, avg, 0.42), flat_mask);

    let luma_c = dot(cleaned, vec3<f32>(0.2126, 0.7152, 0.0722));
    let luma_avg = dot(avg, vec3<f32>(0.2126, 0.7152, 0.0722));
    let edge_mask = smoothstep(0.05, 0.22, grad);
    let dark_line = smoothstep(0.015, 0.14, luma_avg - luma_c);
    let detail = (cleaned - avg) * (0.48 * edge_mask);
    let darkened = cleaned + detail - vec3<f32>(dark_line * 0.065);
    return clamp(darkened, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn apply_still_fx_overlay(rgb_in: vec3<f32>, suv: vec2<f32>, fx_mode: u32, t: f32) -> vec3<f32> {
    var col = rgb_in;
    let aspect = max(vp.screen_size.x, 1.0) / max(vp.screen_size.y, 1.0);
    let p = vec2<f32>((suv.x - 0.5) * aspect, suv.y - 0.5);

    if (fx_mode == 2u) {
        // Embers + Parallax: 3 depth layers of rising warm sparks
        var sparks = vec3<f32>(0.0);
        for (var layer = 0; layer < 3; layer = layer + 1) {
            let fl = f32(layer);
            let scale = mix(10.0, 22.0, fl * 0.5);
            let speed = mix(0.14, 0.30, fl * 0.5);
            var q = vec2<f32>(
                p.x * scale + sin(t * (0.6 + fl * 0.2) + suv.y * 5.0 + fl * 2.1) * 0.55,
                p.y * scale + t * speed * scale + fl * 7.3
            );
            let cell = floor(q);
            let f = fract(q) - vec2<f32>(0.5);
            let rnd = hash21(cell + vec2<f32>(fl * 19.7, 3.1));
            if (rnd > 0.72) {
                let jitter = vec2<f32>(
                    (hash21(cell + vec2<f32>(4.7, 11.3)) - 0.5) * 0.6,
                    (hash21(cell + vec2<f32>(9.1, 2.3)) - 0.5) * 0.6
                );
                let d = length(f - jitter);
                let twinkle = 0.55 + 0.45 * sin(t * (3.5 + rnd * 4.0) + rnd * 25.0);
                let glow = exp(-d * d * mix(28.0, 56.0, fl * 0.5)) * twinkle;
                let tint = mix(vec3<f32>(1.0, 0.42, 0.12), vec3<f32>(1.0, 0.82, 0.38), rnd);
                sparks += tint * glow * mix(0.45, 0.24, fl * 0.5);
            }
        }
        col += sparks;
    } else if (fx_mode == 3u) {
        // Rain + Parallax: 2 depth planes of angled streaks + soft atmospheric mist
        var rain = 0.0;
        for (var layer = 0; layer < 2; layer = layer + 1) {
            let fl = f32(layer);
            let slant = p.x * 1.0 + p.y * 0.14;
            let cols = mix(34.0, 58.0, fl);
            let rows = mix(3.4, 5.2, fl);
            let q = vec2<f32>(slant * cols + fl * 11.0, suv.y * rows - t * mix(2.3, 3.4, fl));
            let cell = floor(q);
            let f = fract(q);
            let rnd = hash21(cell + vec2<f32>(fl * 31.0, 5.0));
            if (rnd > 0.56) {
                let x_off = 0.25 + 0.5 * hash21(cell + vec2<f32>(2.1, 8.7));
                let dx = abs(f.x - x_off);
                let streak = exp(-dx * dx * 260.0) * smoothstep(0.0, 0.35, f.y) * smoothstep(1.0, 0.72, f.y);
                rain += streak * mix(0.28, 0.16, fl);
            }
        }
        let mist = smoothstep(0.55, 1.0, suv.y) * 0.045;
        col += vec3<f32>(0.76, 0.88, 1.0) * (rain + mist);
    } else if (fx_mode == 4u) {
        // Cinematic Glow: gentle drifting atmospheric light shafts + soft edge bloom
        let shaft_coord = p.x * 2.2 - p.y * 0.85 + sin(t * 0.22) * 0.45;
        let beam1 = pow(max(0.5 + 0.5 * sin(shaft_coord * 2.6 + t * 0.18), 0.0), 5.0);
        let beam2 = pow(max(0.5 + 0.5 * cos(shaft_coord * 4.1 - t * 0.14 + 1.3), 0.0), 6.0);
        let top_fade = smoothstep(0.95, 0.0, suv.y);
        let shafts = (beam1 * 0.10 + beam2 * 0.06) * top_fade;
        let pulse = 0.88 + 0.12 * sin(t * 0.55);
        col += vec3<f32>(0.82, 0.90, 1.0) * shafts * pulse;
        let luma = dot(col, vec3<f32>(0.2126, 0.7152, 0.0722));
        col += max(col - vec3<f32>(0.68), vec3<f32>(0.0)) * (0.22 * smoothstep(0.45, 0.95, luma));
    }
    return clamp(col, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn apply_visual_grade(rgb_in: vec3<f32>, brightness: f32, contrast: f32, saturation: f32) -> vec3<f32> {
    var col = clamp((rgb_in - vec3<f32>(0.5)) * contrast + vec3<f32>(0.5), vec3<f32>(0.0), vec3<f32>(1.0));
    let luma = dot(col, vec3<f32>(0.2126, 0.7152, 0.0722));
    col = mix(vec3<f32>(luma), col, saturation);
    return clamp(col, vec3<f32>(0.0), vec3<f32>(1.0)) * brightness;
}

@fragment
fn fs_main(inp: VsOut) -> @location(0) vec4<f32> {
    if (vp.mastering.w >= 0.999) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    let fx_mode = u32(round(clamp(vp.fx_params.x, 0.0, 4.0)));
    let t = vp.fx_params.y;
    var uv = inp.uv;

    // Overscan-clamped subtle breathing + cursor parallax for static 4K/8K images with Live FX active.
    if (fx_mode >= 1u) {
        let breathe = 1.035 + 0.010 * sin(t * 0.42);
        let drift = vec2<f32>(sin(t * 0.28) * 0.0045, cos(t * 0.23) * 0.0035);
        let mouse_shift = (vp.fx_params.zw - vec2<f32>(0.5)) * 0.018;
        let offset = clamp(drift + mouse_shift, vec2<f32>(-0.014), vec2<f32>(0.014));
        uv = (uv - vec2<f32>(0.5)) / breathe + vec2<f32>(0.5) - offset;
    }

    if (vp.scaling_mode == 1u && (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0)) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }

    let inv_tex = vec2<f32>(1.0) / max(vp.video_size, vec2<f32>(1.0));
    let blur = clamp(vp.blur_radius, 0.0, 10.0);
    var rgb: vec3<f32>;

    if (blur > 0.05) {
        // Lightweight single-pass 13-tap Gaussian/Kawase disk blur (zero extra render targets).
        let texel = (blur * 1.35) * inv_tex;
        let half_t = texel * 0.5;
        let diag = texel * 0.70710678;

        var acc = sample_video_rgb(uv) * 0.16;
        acc += sample_video_rgb(uv + vec2<f32>( half_t.x,  half_t.y)) * 0.09;
        acc += sample_video_rgb(uv + vec2<f32>(-half_t.x,  half_t.y)) * 0.09;
        acc += sample_video_rgb(uv + vec2<f32>( half_t.x, -half_t.y)) * 0.09;
        acc += sample_video_rgb(uv + vec2<f32>(-half_t.x, -half_t.y)) * 0.09;

        acc += sample_video_rgb(uv + vec2<f32>( texel.x,  0.0)) * 0.06;
        acc += sample_video_rgb(uv + vec2<f32>(-texel.x,  0.0)) * 0.06;
        acc += sample_video_rgb(uv + vec2<f32>( 0.0,  texel.y)) * 0.06;
        acc += sample_video_rgb(uv + vec2<f32>( 0.0, -texel.y)) * 0.06;

        acc += sample_video_rgb(uv + vec2<f32>( diag.x,  diag.y)) * 0.06;
        acc += sample_video_rgb(uv + vec2<f32>(-diag.x,  diag.y)) * 0.06;
        acc += sample_video_rgb(uv + vec2<f32>( diag.x, -diag.y)) * 0.06;
        acc += sample_video_rgb(uv + vec2<f32>(-diag.x, -diag.y)) * 0.06;
        rgb = acc;
    } else {
        rgb = sample_video_rgb(uv);
        // Zero-cost fast path: mastering stages execute ONLY when enabled by the user.
        if (vp.mastering.x > 0.5) {
            rgb = apply_deband(uv, rgb, inp.pos.xy, inv_tex);
        }
        if (vp.mastering.z > 0.5) {
            rgb = apply_anime_clean_sharp(uv, rgb, inv_tex);
        }
        if (vp.mastering.y > 0.005) {
            rgb = apply_cas_sharpen(uv, rgb, inv_tex, vp.mastering.y);
        }
    }

    if (fx_mode >= 2u) {
        rgb = apply_still_fx_overlay(rgb, inp.screen_uv, fx_mode, t);
    }

    let bright = clamp(select(vp.brightness, 1.0, vp.brightness <= 0.001), 0.0, 1.0);
    let contrast = clamp(select(vp.contrast, 1.0, vp.contrast <= 0.001), 0.5, 1.5);
    let sat = clamp(vp.saturation, 0.0, 2.0);
    let fade = clamp(select(vp.loop_fade, 1.0, vp.loop_fade <= 0.001), 0.05, 1.0);
    let oled_mul = 1.0 - clamp(vp.mastering.w, 0.0, 1.0);
    let graded = apply_visual_grade(rgb, bright * fade * oled_mul, contrast, sat);
    return vec4<f32>(graded, 1.0);
}
