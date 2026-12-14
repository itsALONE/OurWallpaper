// OurWallpaper Hardware Video Presentation Shader
// Supports Fill/Crop (0), Fit/Letterbox (1), and Stretch (2) aspect scaling modes.

struct VideoParams {
    screen_size: vec2<f32>,
    video_size: vec2<f32>,
    scaling_mode: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
};

@group(0) @binding(0)
var<uniform> vp: VideoParams;

@group(0) @binding(1)
var video_tex: texture_2d<f32>;

@group(0) @binding(2)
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
        if (uv.x < 0.0 || uv.x > 1.0 || uv.y < 0.0 || uv.y > 1.0) {
            return vec4<f32>(0.02, 0.02, 0.03, 1.0);
        }
    }
    // mode == 2u: Stretch uses uv directly

    let color = textureSample(video_tex, video_sampler, clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0)));
    return vec4<f32>(color.rgb, 1.0);
}
