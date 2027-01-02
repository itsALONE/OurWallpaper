// OurWallpaper Native 3D Renderer Shader (WGSL)
// Supports both studio obsidian backdrop pass (vs_bg/fs_bg) and
// depth-buffered PBR-inspired 3D mesh rendering (vs_main/fs_main) with
// directional key light, dual cyan/indigo rim lights, ACES tone mapping,
// and live Brightness uniform control.

struct FrameUniforms {
    mvp: mat4x4<f32>,
    model: mat4x4<f32>,
    normal_mat: mat4x4<f32>,
    camera_pos: vec4<f32>,      // xyz = world camera pos, w = elapsed time
    light_dir: vec4<f32>,       // xyz = key light dir (normalized), w = brightness (0.30..1.00)
    rim_color_a: vec4<f32>,     // rgb = cyan rim color, w = intensity
    rim_color_b: vec4<f32>,     // rgb = violet/indigo rim color, w = iridescence factor
    viewport_params: vec4<f32>, // x = width, y = height, z = mouse_nx, w = mouse_ny
    visual_params: vec4<f32>,   // x = contrast, y = saturation, z = blur_radius, w = active_flag (1.0)
};

struct MaterialUniforms {
    base_color: vec4<f32>,      // linear/srgb base color factor (rgba)
    params: vec4<f32>,          // x = metallic, y = roughness, z = has_texture (>0.5), w = emissive_strength
};

@group(0) @binding(0)
var<uniform> u_frame: FrameUniforms;

@group(1) @binding(0)
var<uniform> u_mat: MaterialUniforms;

@group(1) @binding(1)
var base_tex: texture_2d<f32>;

@group(1) @binding(2)
var base_sampler: sampler;

// -----------------------------------------------------------------------------
// Studio Obsidian Backdrop Pass (fullscreen triangle, depth write disabled)
// -----------------------------------------------------------------------------
struct BgOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_bg(@builtin(vertex_index) vid: u32) -> BgOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(3.0, 1.0),
        vec2<f32>(-1.0, 1.0),
    );
    let p = positions[vid];
    var out: BgOut;
    out.pos = vec4<f32>(p, 0.9999, 1.0);
    out.uv = vec2<f32>(p.x * 0.5 + 0.5, 0.5 - p.y * 0.5);
    return out;
}

fn safe_normalize(v: vec3<f32>) -> vec3<f32> {
    let l = length(v);
    return select(vec3<f32>(0.0, 1.0, 0.0), v / l, l > 1e-6);
}

fn aces_tonemap(x: vec3<f32>) -> vec3<f32> {
    let a = 2.51;
    let b = 0.03;
    let c = 2.43;
    let d = 0.59;
    let e = 0.14;
    return clamp((x * (a * x + b)) / (x * (c * x + d) + e), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn apply_visual_grade_3d(srgb_in: vec3<f32>) -> vec3<f32> {
    let has_vis = u_frame.visual_params.w > 0.5;
    let contrast = clamp(select(1.0, u_frame.visual_params.x, has_vis), 0.5, 1.5);
    let saturation = clamp(select(1.0, u_frame.visual_params.y, has_vis), 0.0, 2.0);
    var col = clamp((srgb_in - vec3<f32>(0.5)) * contrast + vec3<f32>(0.5), vec3<f32>(0.0), vec3<f32>(1.0));
    let luma = dot(col, vec3<f32>(0.2126, 0.7152, 0.0722));
    return clamp(mix(vec3<f32>(luma), col, saturation), vec3<f32>(0.0), vec3<f32>(1.0));
}

@fragment
fn fs_bg(in: BgOut) -> @location(0) vec4<f32> {
    if (u_frame.light_dir.w <= 0.001) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    let aspect = max(u_frame.viewport_params.x, 1.0) / max(u_frame.viewport_params.y, 1.0);
    let mx = (u_frame.viewport_params.z - 0.5) * 0.18;
    let my = (u_frame.viewport_params.w - 0.5) * 0.14;
    let p = vec2<f32>((in.uv.x - 0.5) * aspect - mx, in.uv.y - 0.5 - my);
    let t = u_frame.camera_pos.w;

    // Deep studio obsidian canvas with twin floating volumetric light halos
    let base_top = vec3<f32>(0.018, 0.025, 0.048);
    let base_bot = vec3<f32>(0.008, 0.011, 0.022);
    var col = mix(base_top, base_bot, clamp(in.uv.y * 1.15, 0.0, 1.0));

    let orb1_center = vec2<f32>(-0.32 + sin(t * 0.25) * 0.08, -0.10 + cos(t * 0.20) * 0.06);
    let orb2_center = vec2<f32>(0.36 + cos(t * 0.22) * 0.08, 0.14 + sin(t * 0.19) * 0.05);
    let glow1 = exp(-dot(p - orb1_center, p - orb1_center) * 3.8);
    let glow2 = exp(-dot(p - orb2_center, p - orb2_center) * 3.4);
    let core_halo = exp(-dot(p, p) * 2.4);

    col += u_frame.rim_color_a.rgb * glow1 * 0.18;
    col += u_frame.rim_color_b.rgb * glow2 * 0.20;
    col += vec3<f32>(0.05, 0.11, 0.18) * core_halo * 0.45;

    // Subtle studio floor horizon grid fade (use squared product to avoid negative pow() UB)
    let floor_d = (in.uv.y - 0.78) * 5.2;
    let floor_band = exp(-(floor_d * floor_d)) * exp(-abs(p.x) * 1.4);
    col += vec3<f32>(0.08, 0.18, 0.28) * floor_band * 0.22;

    // Gentle edge vignette
    let vig = 1.0 - smoothstep(0.45, 1.35, length(p));
    col *= (0.72 + 0.28 * vig);

    let mapped = aces_tonemap(col) * clamp(u_frame.light_dir.w, 0.0, 1.0);
    let srgb = select(vec3<f32>(0.0), pow(max(mapped, vec3<f32>(0.0001)), vec3<f32>(1.0 / 2.2)), u_frame.light_dir.w > 0.001);
    let black_gate = smoothstep(0.0, 0.015, u_frame.light_dir.w);
    return vec4<f32>(apply_visual_grade_3d(srgb) * black_gate, 1.0);
}

// -----------------------------------------------------------------------------
// Depth-Buffered 3D Mesh Pass
// -----------------------------------------------------------------------------
struct VertexIn {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) color: vec4<f32>,
};

struct VertexOut {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) world_pos: vec3<f32>,
    @location(1) world_normal: vec3<f32>,
    @location(2) uv: vec2<f32>,
    @location(3) color: vec4<f32>,
};

@vertex
fn vs_main(in: VertexIn) -> VertexOut {
    var out: VertexOut;
    let wp = u_frame.model * vec4<f32>(in.position, 1.0);
    out.clip_pos = u_frame.mvp * vec4<f32>(in.position, 1.0);
    out.world_pos = wp.xyz;
    out.world_normal = safe_normalize((u_frame.normal_mat * vec4<f32>(in.normal, 0.0)).xyz);
    out.uv = in.uv;
    out.color = in.color;
    return out;
}

@fragment
fn fs_main(in: VertexOut, @builtin(front_facing) is_front: bool) -> @location(0) vec4<f32> {
    if (u_frame.light_dir.w <= 0.001) {
        return vec4<f32>(0.0, 0.0, 0.0, clamp(u_mat.base_color.a * in.color.a, 0.0, 1.0));
    }
    let raw_n = safe_normalize(in.world_normal);
    let n = select(-raw_n, raw_n, is_front);
    let v = safe_normalize(u_frame.camera_pos.xyz - in.world_pos);
    let t = u_frame.camera_pos.w;

    var albedo = u_mat.base_color.rgb * in.color.rgb;
    var alpha = clamp(u_mat.base_color.a * in.color.a, 0.0, 1.0);
    if (u_mat.params.z > 0.5) {
        let tex_sample = textureSample(base_tex, base_sampler, in.uv);
        // Convert sRGB texture color to linear space for physically consistent lighting
        let tex_lin = pow(max(tex_sample.rgb, vec3<f32>(0.0001)), vec3<f32>(2.2));
        albedo *= tex_lin;
        alpha *= clamp(tex_sample.a, 0.0, 1.0);
    }

    let metallic = clamp(u_mat.params.x, 0.0, 1.0);
    let roughness = clamp(u_mat.params.y, 0.06, 1.0);
    let emissive_strength = u_mat.params.w;

    // 1. Key directional light (soft warm-white studio key)
    let l_key = safe_normalize(u_frame.light_dir.xyz);
    let h_key = safe_normalize(l_key + v);
    let ndl_key = max(dot(n, l_key), 0.0);
    let ndh_key = max(dot(n, h_key), 0.0001);
    let spec_pow = mix(128.0, 12.0, roughness * roughness);
    let spec_key = pow(ndh_key, spec_pow) * (0.45 + 0.85 * metallic);

    // 2. Dual colored rim lights (cyan left-back & indigo/violet right-low)
    let l_rim_a = safe_normalize(vec3<f32>(-0.82, 0.36, -0.45));
    let l_rim_b = safe_normalize(vec3<f32>(0.78, -0.42, -0.46));
    let ndl_a = max(dot(n, l_rim_a), 0.0);
    let ndl_b = max(dot(n, l_rim_b), 0.0);
    let spec_a = pow(max(dot(n, safe_normalize(l_rim_a + v)), 0.0001), spec_pow * 0.7);
    let spec_b = pow(max(dot(n, safe_normalize(l_rim_b + v)), 0.0001), spec_pow * 0.7);

    // 3. Fresnel edge iridescence for obsidian/crystal craft
    let ndv = clamp(dot(n, v), 0.0, 1.0);
    let fresnel = pow(max(1.0 - ndv, 0.0001), 3.2);
    let iri_phase = ndv * 5.2 + in.world_pos.y * 1.4 + t * 0.55;
    let iridescence = 0.5 + 0.5 * vec3<f32>(
        sin(iri_phase + 0.0),
        sin(iri_phase + 2.094),
        sin(iri_phase + 4.188)
    );
    let iri_tint = mix(vec3<f32>(1.0), iridescence, clamp(u_frame.rim_color_b.w, 0.0, 1.0));

    // 4. Hemisphere ambient bounce
    let hemi = n.y * 0.5 + 0.5;
    let ambient = mix(vec3<f32>(0.05, 0.06, 0.11), vec3<f32>(0.18, 0.24, 0.34), hemi);

    let f0 = mix(vec3<f32>(0.04), albedo, metallic);
    let diffuse_albedo = albedo * (1.0 - metallic * 0.78);

    var lit = diffuse_albedo * (
        ambient * 1.15
        + vec3<f32>(1.05, 1.02, 0.98) * ndl_key * 1.35
        + u_frame.rim_color_a.rgb * ndl_a * u_frame.rim_color_a.w * 0.85
        + u_frame.rim_color_b.rgb * ndl_b * u_frame.rim_color_a.w * 0.75
    );

    lit += f0 * vec3<f32>(1.08, 1.06, 1.02) * spec_key * 1.35;
    lit += mix(f0, u_frame.rim_color_a.rgb, 0.65) * spec_a * u_frame.rim_color_a.w * 1.25;
    lit += mix(f0, u_frame.rim_color_b.rgb, 0.65) * spec_b * u_frame.rim_color_a.w * 1.10;

    // Fresnel rim sheen
    let rim_mix = mix(u_frame.rim_color_a.rgb, u_frame.rim_color_b.rgb, clamp(0.5 + n.x * 0.5, 0.0, 1.0));
    lit += rim_mix * iri_tint * fresnel * (0.55 + 0.95 * metallic);

    // Emissive contribution (for crystal energy core / glowing accents)
    lit += albedo * emissive_strength;

    let mapped = aces_tonemap(lit) * clamp(u_frame.light_dir.w, 0.0, 1.0);
    let srgb = select(vec3<f32>(0.0), pow(max(mapped, vec3<f32>(0.0001)), vec3<f32>(1.0 / 2.2)), u_frame.light_dir.w > 0.001);
    let black_gate = smoothstep(0.0, 0.015, u_frame.light_dir.w);
    return vec4<f32>(apply_visual_grade_3d(srgb) * black_gate, alpha);
}
