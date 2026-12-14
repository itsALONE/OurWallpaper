// OurWallpaper Built-In Showcase Shader #2: Neon Plasma
// Smooth liquid violet/cyan iridescence with recursive organic domain warping.

struct Uniforms {
    iResolution: vec4<f32>,
    iTimeParams: vec4<f32>,
    iMouse: vec4<f32>,
    iAudioLevels: vec4<f32>,
    iAudio: array<vec4<f32>, 16>,
};

@group(0) @binding(0)
var<uniform> u: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {
    let x = f32(i32(vi & 1u) * 4 - 1);
    let y = f32(i32(vi & 2u) * 2 - 1);
    var out: VsOut;
    out.pos = vec4<f32>(x, y, 0.0, 1.0);
    return out;
}

fn hash2(p: vec2<f32>) -> vec2<f32> {
    let q = vec2<f32>(
        dot(p, vec2<f32>(127.1, 311.7)),
        dot(p, vec2<f32>(269.5, 183.3))
    );
    return fract(sin(q) * 43758.5453);
}

fn vnoise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u2 = f * f * (3.0 - 2.0 * f);
    let a = dot(hash2(i + vec2<f32>(0.0, 0.0)) - 0.5, f - vec2<f32>(0.0, 0.0));
    let b = dot(hash2(i + vec2<f32>(1.0, 0.0)) - 0.5, f - vec2<f32>(1.0, 0.0));
    let c = dot(hash2(i + vec2<f32>(0.0, 1.0)) - 0.5, f - vec2<f32>(0.0, 1.0));
    let d = dot(hash2(i + vec2<f32>(1.0, 1.0)) - 0.5, f - vec2<f32>(1.0, 1.0));
    return mix(mix(a, b, u2.x), mix(c, d, u2.x), u2.y) + 0.5;
}

fn fbm(p_in: vec2<f32>) -> f32 {
    var p = p_in;
    var f = 0.0;
    var amp = 0.5;
    let m = mat2x2<f32>(0.80, 0.60, -0.60, 0.80);
    for (var i = 0; i < 4; i = i + 1) {
        f = f + amp * vnoise(p);
        p = m * p * 2.02;
        amp = amp * 0.5;
    }
    return f;
}

fn warp_field(p: vec2<f32>, t: f32) -> vec3<f32> {
    let q = vec2<f32>(
        fbm(p + vec2<f32>(0.0, 0.0) + vec2<f32>(t * 0.14, -t * 0.09)),
        fbm(p + vec2<f32>(5.2, 1.3) + vec2<f32>(-t * 0.11, t * 0.13))
    );
    let r = vec2<f32>(
        fbm(p + 3.2 * q + vec2<f32>(1.7, 9.2) + 0.15 * t),
        fbm(p + 3.2 * q + vec2<f32>(8.3, 2.8) - 0.12 * t)
    );
    let h = fbm(p + 2.8 * r);
    return vec3<f32>(h, length(q), length(r));
}

@fragment
fn fs_main(@builtin(position) frag_pos: vec4<f32>) -> @location(0) vec4<f32> {
    let res = max(u.iResolution.xy, vec2<f32>(1.0, 1.0));
    let uv = vec2<f32>(frag_pos.x / res.x, 1.0 - frag_pos.y / res.y);
    let aspect = res.x / res.y;
    var p = vec2<f32>((uv.x - 0.5) * aspect, uv.y - 0.5) * 2.3;

    let sens = u.iTimeParams.w;
    let bass = u.iAudioLevels.x * sens;
    let mid = u.iAudioLevels.y * sens;
    let high = u.iAudioLevels.z * sens;
    let t = u.iTimeParams.x * 0.72 + bass * 0.18;

    // Soft cursor vortex attraction
    let mouse_p = vec2<f32>((u.iMouse.z - 0.5) * aspect, u.iMouse.w - 0.5) * 2.3;
    let d_mouse = p - mouse_p;
    let m_dist = length(d_mouse);
    let swirl = exp(-m_dist * 1.9) * 0.45;
    let ca = cos(swirl);
    let sa = sin(swirl);
    p = mouse_p + mat2x2<f32>(ca, -sa, sa, ca) * d_mouse;

    let eps = 0.025;
    let w0 = warp_field(p, t);
    let wx = warp_field(p + vec2<f32>(eps, 0.0), t).x;
    let wy = warp_field(p + vec2<f32>(0.0, eps), t).x;

    let normal = normalize(vec3<f32>((w0.x - wx) * 5.2, (w0.x - wy) * 5.2, 1.0));
    let light_dir = normalize(vec3<f32>(0.55 * cos(t * 0.4), 0.45 * sin(t * 0.35), 0.85));
    let view_dir = vec3<f32>(0.0, 0.0, 1.0);
    let half_vec = normalize(light_dir + view_dir);

    let diff = max(dot(normal, light_dir), 0.0);
    let spec = pow(max(dot(normal, half_vec), 0.0), 28.0);
    let fresnel = pow(1.0 - max(dot(normal, view_dir), 0.0), 3.0);

    // Rich obsidian -> indigo -> electric violet -> luminous cyan palette
    let c_dark = vec3<f32>(0.025, 0.020, 0.055);
    let c_indigo = vec3<f32>(0.14, 0.07, 0.36);
    let c_violet = vec3<f32>(0.54, 0.14, 0.86);
    let c_cyan = vec3<f32>(0.08, 0.86, 0.96);
    let c_magenta = vec3<f32>(0.96, 0.24, 0.68);

    var col = mix(c_dark, c_indigo, smoothstep(0.18, 0.55, w0.x));
    col = mix(col, c_violet, smoothstep(0.45, 0.82, w0.y * 0.72 + w0.x * 0.3));
    col = mix(col, c_cyan, smoothstep(0.55, 1.05, w0.z * 0.65) * (0.65 + 0.35 * mid));
    col = col + c_magenta * smoothstep(0.66, 0.94, w0.x) * (0.35 + 0.35 * bass);

    // Glossy liquid sheen & iridescent rim
    col = col * (0.62 + 0.52 * diff);
    col = col + mix(c_cyan, c_magenta, 0.5 + 0.5 * sin(w0.y * 5.0 + t)) * spec * (0.75 + 0.5 * high);
    col = col + vec3<f32>(0.24, 0.68, 1.0) * fresnel * (0.45 + 0.3 * bass);

    // Subtle cursor bloom
    col = col + vec3<f32>(0.18, 0.45, 0.85) * exp(-m_dist * 3.5) * 0.22;

    // Filmic tone-mapping & gentle vignette
    col = col / (vec3<f32>(1.0) + col * 0.35);
    let v = uv - 0.5;
    col = col * clamp(1.05 - dot(v, v) * 0.75, 0.58, 1.0);
    let bright = select(u.iResolution.w, 1.0, u.iResolution.w <= 0.001);
    col = col * clamp(bright, 0.3, 1.0);

    return vec4<f32>(col, 1.0);
}
