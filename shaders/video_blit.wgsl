// OurWallpaper Hardware Video Presentation Shader
// Supports native GPU NV12 (Y R8Unorm + UV Rg8Unorm -> BT.709 RGB) and BGRA fallback,
// Fill/Crop (0), Fit/Letterbox (1), Stretch (2), GPU Visual Adjustments (Brightness,
// Contrast, Luma-Preserving Saturation, 13-Tap Kawase/Gaussian Blur), and Smooth Loop fade.

struct VideoParams {
    screen_size: vec2<f32>,
    video_size: vec2<f32>,
    scaling_mode: u32,
    pixel_format: u32, // 0 = BGRA, 1 = NV12 (BT.709 limited-range)
    brightness: f32,   // 0.30..=1.00 (<= 0.001 defaults to 1.0)
    contrast: f32,     // 0.50..=1.50 (<= 0.001 defaults to 1.0)
    saturation: f32,   // 0.00..=2.00
    blur_radius: f32,  // 0.0..=10.0
    loop_fade: f32,    // 0.0..=1.0 (<= 0.001 defaults to 1.0)
    _pad0: f32,
    framing: vec4<f32>, // source X, Y, zoom, reserved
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
    // Map clip space [-1, 1] -> texture UV [0, 1] with top-left origin
    let uv = vec2<f32>((x + 1.0) * 0.5, (1.0 - y) * 0.5);
    out.uv = framed_uv(uv, max(vp.screen_size, vec2<f32>(1.0)),
        max(vp.video_size, vec2<f32>(1.0)), vp.scaling_mode, vp.framing.xyz);
    return out;
}

fn sample_video_rgb(uv: vec2<f32>) -> vec3<f32> {
    let c = clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0));
    if (vp.pixel_format == 1u) {
        // Native NV12 -> BT.709 studio-range RGB on GPU (62.5% less PCIe upload bandwidth for 4K)
        let y_raw = textureSampleLevel(y_or_bgra_tex, video_sampler, c, 0.0).r;
        let uv_raw = textureSampleLevel(uv_tex, video_sampler, c, 0.0).rg;
        let y = (y_raw - (16.0 / 255.0)) * (255.0 / 219.0);
        let u = (uv_raw.x - (128.0 / 255.0)) * (255.0 / 224.0);
        let v = (uv_raw.y - (128.0 / 255.0)) * (255.0 / 224.0);
        return clamp(
            vec3<f32>(
                y + 1.5748 * v,
                y - 0.187324 * u - 0.468124 * v,
                y + 1.8556 * u
            ),
            vec3<f32>(0.0),
            vec3<f32>(1.0)
        );
    }
    return textureSampleLevel(y_or_bgra_tex, video_sampler, c, 0.0).rgb;
}

fn apply_visual_grade(rgb_in: vec3<f32>, brightness: f32, contrast: f32, saturation: f32) -> vec3<f32> {
    var col = clamp((rgb_in - vec3<f32>(0.5)) * contrast + vec3<f32>(0.5), vec3<f32>(0.0), vec3<f32>(1.0));
    let luma = dot(col, vec3<f32>(0.2126, 0.7152, 0.0722));
    col = mix(vec3<f32>(luma), col, saturation);
    return clamp(col, vec3<f32>(0.0), vec3<f32>(1.0)) * brightness;
}

@fragment
fn fs_main(inp: VsOut) -> @location(0) vec4<f32> {
    let uv = inp.uv;
    if (vp.scaling_mode == 1u && (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0)) {
        return vec4<f32>(0.02, 0.02, 0.03, 1.0);
    }

    let blur = clamp(vp.blur_radius, 0.0, 10.0);
    var rgb: vec3<f32>;
    if (blur > 0.05) {
        // Lightweight single-pass 13-tap Gaussian/Kawase disk blur (zero extra render targets).
        let texel = (blur * 1.35) / max(vp.video_size, vec2<f32>(1.0));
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
    }

    let bright = clamp(select(vp.brightness, 1.0, vp.brightness <= 0.001), 0.3, 1.0);
    let contrast = clamp(select(vp.contrast, 1.0, vp.contrast <= 0.001), 0.5, 1.5);
    let sat = clamp(vp.saturation, 0.0, 2.0);
    let fade = clamp(select(vp.loop_fade, 1.0, vp.loop_fade <= 0.001), 0.05, 1.0);
    let graded = apply_visual_grade(rgb, bright * fade, contrast, sat);
    return vec4<f32>(graded, 1.0);
}
