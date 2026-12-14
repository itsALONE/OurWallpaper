// OurWallpaper Hardware Video Presentation Shader
// Supports native GPU NV12 (Y R8Unorm + UV Rg8Unorm -> BT.709 RGB) and BGRA fallback,
// plus Fill/Crop (0), Fit/Letterbox (1), and Stretch (2) aspect scaling modes.

struct VideoParams {
    screen_size: vec2<f32>,
    video_size: vec2<f32>,
    scaling_mode: u32,
    pixel_format: u32, // 0 = BGRA, 1 = NV12 (BT.709 limited-range)
    brightness: f32,   // 0.30..=1.00 (<= 0.001 defaults to 1.0)
    _pad0: u32,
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

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    let x = f32(i32(vi & 1u) * 4 - 1);
    let y = f32(i32(vi & 2u) * 2 - 1);
    var out: VsOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    // Map clip space [-1, 1] -> texture UV [0, 1] with top-left origin
    out.uv = vec2<f32>((x + 1.0) * 0.5, (1.0 - y) * 0.5);
    return out;
}

@fragment
fn fs_main(inp: VsOut) -> @location(0) vec4<f32> {
    let screen_aspect = max(vp.screen_size.x, 1.0) / max(vp.screen_size.y, 1.0);
    let video_aspect = max(vp.video_size.x, 1.0) / max(vp.video_size.y, 1.0);

    var uv = inp.uv;
    if (vp.scaling_mode == 0u) {
        // Fill / Crop
        if (screen_aspect > video_aspect) {
            let scale = video_aspect / screen_aspect;
            uv.y = (uv.y - 0.5) * scale + 0.5;
        } else {
            let scale = screen_aspect / video_aspect;
            uv.x = (uv.x - 0.5) * scale + 0.5;
        }
    } else if (vp.scaling_mode == 1u) {
        // Fit / Letterbox
        if (screen_aspect > video_aspect) {
            let scale = screen_aspect / video_aspect;
            uv.x = (uv.x - 0.5) * scale + 0.5;
        } else {
            let scale = video_aspect / screen_aspect;
            uv.y = (uv.y - 0.5) * scale + 0.5;
        }
    }
    // mode == 2u: Stretch uses uv directly

    let clamped_uv = clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0));
    var rgb: vec3<f32>;

    if (vp.pixel_format == 1u) {
        // Native NV12 -> BT.709 studio-range RGB on GPU (62.5% less PCIe upload bandwidth for 4K)
        let y_raw = textureSample(y_or_bgra_tex, video_sampler, clamped_uv).r;
        let uv_raw = textureSample(uv_tex, video_sampler, clamped_uv).rg;
        let y = (y_raw - (16.0 / 255.0)) * (255.0 / 219.0);
        let u = (uv_raw.x - (128.0 / 255.0)) * (255.0 / 224.0);
        let v = (uv_raw.y - (128.0 / 255.0)) * (255.0 / 224.0);
        rgb = clamp(
            vec3<f32>(
                y + 1.5748 * v,
                y - 0.187324 * u - 0.468124 * v,
                y + 1.8556 * u
            ),
            vec3<f32>(0.0),
            vec3<f32>(1.0)
        );
    } else {
        rgb = textureSample(y_or_bgra_tex, video_sampler, clamped_uv).rgb;
    }

    if (vp.scaling_mode == 1u && (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0)) {
        return vec4<f32>(0.02, 0.02, 0.03, 1.0);
    }

    let bright = select(vp.brightness, 1.0, vp.brightness <= 0.001);
    return vec4<f32>(rgb * clamp(bright, 0.3, 1.0), 1.0);
}
