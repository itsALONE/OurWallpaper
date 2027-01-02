// OurWallpaper 2.5D/3D Multi-Layer Depth Parallax Scene Shader (WGSL)
// Renders depth-ordered image layers extracted from Steam Workshop Scene `.pkg`
// packages with smooth cursor parallax, gentle idle camera breathing, and GPU Visual Adjustments.

struct ParallaxUniforms {
    screen_size: vec2<f32>,
    tex_size: vec2<f32>,
    mouse_offset: vec2<f32>,  // smoothed normalized cursor offset (-1..1)
    depth_scale: vec2<f32>,   // x = depth parallax factor (0..1), y = over-zoom scale (>= 1.05)
    time_bright: vec4<f32>,   // x = elapsed time, y = brightness (0.30..1.00), z = layer_idx, w = oled_dim (0..1)
    visual_params: vec4<f32>, // x = contrast, y = saturation, z = blur_radius, w = active_flag (1.0)
};

@group(0) @binding(0)
var<uniform> u_par: ParallaxUniforms;

@group(0) @binding(1)
var layer_tex: texture_2d<f32>;

@group(0) @binding(2)
var layer_sampler: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(3.0, 1.0),
        vec2<f32>(-1.0, 1.0),
    );
    let p = positions[vid];
    var out: VsOut;
    out.pos = vec4<f32>(p, 0.0, 1.0);
    out.uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let oled_mul = 1.0 - clamp(u_par.time_bright.w, 0.0, 1.0);
    if (oled_mul <= 0.001) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    let screen_aspect = max(u_par.screen_size.x, 1.0) / max(u_par.screen_size.y, 1.0);
    let tex_aspect = max(u_par.tex_size.x, 1.0) / max(u_par.tex_size.y, 1.0);

    // Fill/crop cover mapping
    var uv = in.uv - vec2<f32>(0.5, 0.5);
    if (tex_aspect > screen_aspect) {
        uv.x *= screen_aspect / tex_aspect;
    } else {
        uv.y *= tex_aspect / screen_aspect;
    }

    // Over-zoom slightly so parallax shift never reveals hard borders
    let zoom = max(u_par.depth_scale.y, 1.06);
    uv /= zoom;

    let t = u_par.time_bright.x;
    let depth = u_par.depth_scale.x;
    let drift = vec2<f32>(sin(t * 0.45 + u_par.time_bright.z) * 0.008, cos(t * 0.35) * 0.006) * depth;
    let shift = u_par.mouse_offset * (0.045 * depth) + drift;
    uv += vec2<f32>(0.5, 0.5) - shift;

    let has_vis = u_par.visual_params.w > 0.5;
    let contrast = clamp(select(1.0, u_par.visual_params.x, has_vis), 0.5, 1.5);
    let saturation = clamp(select(1.0, u_par.visual_params.y, has_vis), 0.0, 2.0);
    let blur = clamp(select(0.0, u_par.visual_params.z, has_vis), 0.0, 10.0);

    let cuv = clamp(uv, vec2<f32>(0.0), vec2<f32>(1.0));
    var sampled: vec4<f32>;
    if (blur > 0.05) {
        let step = (blur * 1.3) / max(u_par.tex_size, vec2<f32>(1.0));
        let d = step * 0.70710678;
        sampled = textureSampleLevel(layer_tex, layer_sampler, cuv, 0.0) * 0.24
            + textureSampleLevel(layer_tex, layer_sampler, clamp(cuv + vec2<f32>( step.x, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0) * 0.11
            + textureSampleLevel(layer_tex, layer_sampler, clamp(cuv + vec2<f32>(-step.x, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0) * 0.11
            + textureSampleLevel(layer_tex, layer_sampler, clamp(cuv + vec2<f32>(0.0,  step.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0) * 0.11
            + textureSampleLevel(layer_tex, layer_sampler, clamp(cuv + vec2<f32>(0.0, -step.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0) * 0.11
            + textureSampleLevel(layer_tex, layer_sampler, clamp(cuv + vec2<f32>( d.x,  d.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0) * 0.08
            + textureSampleLevel(layer_tex, layer_sampler, clamp(cuv + vec2<f32>(-d.x,  d.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0) * 0.08
            + textureSampleLevel(layer_tex, layer_sampler, clamp(cuv + vec2<f32>( d.x, -d.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0) * 0.08
            + textureSampleLevel(layer_tex, layer_sampler, clamp(cuv + vec2<f32>(-d.x, -d.y), vec2<f32>(0.0), vec2<f32>(1.0)), 0.0) * 0.08;
    } else {
        sampled = textureSampleLevel(layer_tex, layer_sampler, cuv, 0.0);
    }

    var rgb = clamp((sampled.rgb - vec3<f32>(0.5)) * contrast + vec3<f32>(0.5), vec3<f32>(0.0), vec3<f32>(1.0));
    let luma = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    rgb = clamp(mix(vec3<f32>(luma), rgb, saturation), vec3<f32>(0.0), vec3<f32>(1.0));
    let bright = clamp(u_par.time_bright.y, 0.0, 1.0) * oled_mul;
    return vec4<f32>(rgb * bright, sampled.a);
}
