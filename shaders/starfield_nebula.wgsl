// OurWallpaper Built-In Shader: Starfield Nebula
// Multi-layer deep parallax cosmic starfield with drifting volumetric nebula clouds.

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

fn hash21(p_in: vec2<f32>) -> f32 {
    var p = fract(p_in * vec2<f32>(123.34, 456.21));
    p = p + dot(p, p + 45.32);
    return fract(p.x * p.y);
}

fn noise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let s = f * f * (3.0 - 2.0 * f);
    let a = hash21(i);
    let b = hash21(i + vec2<f32>(1.0, 0.0));
    let c = hash21(i + vec2<f32>(0.0, 1.0));
    let d = hash21(i + vec2<f32>(1.0, 1.0));
    return mix(mix(a, b, s.x), mix(c, d, s.x), s.y);
}

fn fbm(p_in: vec2<f32>) -> f32 {
    var p = p_in;
    var acc = 0.0;
    var amp = 0.52;
    let rot = mat2x2<f32>(0.80, -0.60, 0.60, 0.80);
    for (var i = 0; i < 5; i = i + 1) {
        acc = acc + amp * noise(p);
        p = rot * p * 2.05 + vec2<f32>(17.3, 9.2);
        amp = amp * 0.5;
    }
    return acc;
}

fn star_layer(uv: vec2<f32>, scale: f32, t: f32, seed: f32, blur_norm: f32) -> vec3<f32> {
    let gv = fract(uv * scale) - 0.5;
    let id = floor(uv * scale);
    var acc = vec3<f32>(0.0);

    for (var y = -1; y <= 1; y = y + 1) {
        for (var x = -1; x <= 1; x = x + 1) {
            let offs = vec2<f32>(f32(x), f32(y));
            let cell = id + offs;
            let n = hash21(cell + vec2<f32>(seed * 31.7, seed * 17.3));
            if (n > 0.78) {
                let jitter = vec2<f32>(fract(n * 34.12) - 0.5, fract(n * 192.7) - 0.5) * 0.72;
                let d = length(gv - offs - jitter);
                let size = mix(0.015, 0.055, fract(n * 88.3)) * (1.0 + blur_norm * 2.4);
                let core = (1.0 - smoothstep(0.0, size, d)) * (1.0 - blur_norm * 0.55);
                let halo = exp(-d * mix(18.0, 5.5, blur_norm)) * mix(0.35, 0.42, blur_norm);
                let twinkle = 0.72 + 0.28 * sin(t * (1.8 + fract(n * 13.0) * 4.5) + n * 62.8);
                let temp = fract(n * 51.7);
                let star_col = mix(
                    vec3<f32>(0.65, 0.82, 1.0),
                    mix(vec3<f32>(1.0, 0.96, 0.90), vec3<f32>(1.0, 0.74, 0.58), temp),
                    temp
                );
                acc = acc + star_col * (core + halo) * twinkle;
            }
        }
    }
    return acc;
}

@fragment
fn fs_main(@builtin(position) frag_pos: vec4<f32>) -> @location(0) vec4<f32> {
    let res = max(u.iResolution.xy, vec2<f32>(1.0, 1.0));
    if (u.iTimeParams.w >= 0.999) {
        return vec4<f32>(0.0, 0.0, 0.0, 1.0);
    }
    let uv = vec2<f32>(frag_pos.x / res.x, 1.0 - frag_pos.y / res.y);
    let aspect = res.x / res.y;
    let p = vec2<f32>((uv.x - 0.5) * aspect, uv.y - 0.5);

    let t = u.iTimeParams.x;
    let parallax = (u.iMouse.zw - vec2<f32>(0.5, 0.5)) * 0.24;
    let has_vis = u.iAudioLevels.w > 0.5;
    let contrast = clamp(select(1.0, u.iAudioLevels.x, has_vis), 0.5, 1.5);
    let saturation = clamp(select(1.0, u.iAudioLevels.y, has_vis), 0.0, 2.0);
    let blur_norm = clamp(select(0.0, u.iAudioLevels.z, has_vis) / 10.0, 0.0, 1.0);

    // Deep obsidian cosmic void base
    var col = vec3<f32>(0.008, 0.010, 0.024);

    // Volumetric drifting nebula clouds with dual-layer warping
    let neb_p = p * 2.15 + parallax * 0.35 + vec2<f32>(t * 0.018, -t * 0.012);
    let q = vec2<f32>(
        fbm(neb_p + vec2<f32>(1.2, 3.4)),
        fbm(neb_p + vec2<f32>(6.8, 2.1) - t * 0.015)
    );
    let n1 = fbm(neb_p + q * 1.85);
    let n2 = fbm(neb_p * 1.45 - q * 1.35 + vec2<f32>(0.0, t * 0.02));

    let teal = vec3<f32>(0.04, 0.52, 0.72);
    let violet = vec3<f32>(0.42, 0.14, 0.68);
    let rose = vec3<f32>(0.85, 0.18, 0.45);
    let gold = vec3<f32>(0.95, 0.65, 0.35);

    let cloud_mask = smoothstep(0.32, 0.82, n1);
    let core_mask = smoothstep(0.48, 0.88, n2) * cloud_mask;
    let dust_lanes = 1.0 - smoothstep(0.30, 0.55, fbm(neb_p * 2.8 + q * 2.2)) * (1.0 - blur_norm * 0.65);

    var nebula = mix(violet, teal, smoothstep(0.28, 0.76, n2)) * cloud_mask * 0.68;
    nebula = nebula + mix(rose, gold, smoothstep(0.45, 0.85, n1)) * core_mask * 0.48;
    nebula = nebula * (0.55 + 0.45 * dust_lanes);

    col = col + nebula;

    // 4 depth planes of parallax drifting stars
    for (var i = 0; i < 4; i = i + 1) {
        let fi = f32(i);
        let depth = fract(fi * 0.25 + t * 0.022);
        let scale = mix(18.0, 4.5, depth);
        let fade = smoothstep(0.0, 0.22, depth) * (1.0 - smoothstep(0.78, 1.0, depth));
        let layer_uv = p * (1.2 - depth * 0.35) + parallax * (0.18 + depth * 0.55)
            + vec2<f32>(t * (0.01 + depth * 0.025), fi * 3.7);
        col = col + star_layer(layer_uv, scale, t, fi + 1.0, blur_norm) * fade * 0.65;
    }

    // Filmic tone-map, subtle vignette, and GPU visual adjustments (Contrast, Saturation, Brightness)
    col = col / (vec3<f32>(1.0) + col * 0.35);
    let vig = 1.0 - dot(p * vec2<f32>(0.45, 0.55), p * vec2<f32>(0.45, 0.55));
    col = col * clamp(vig, 0.58, 1.0);
    col = clamp((col - vec3<f32>(0.5)) * contrast + vec3<f32>(0.5), vec3<f32>(0.0), vec3<f32>(1.0));
    let luma = dot(col, vec3<f32>(0.2126, 0.7152, 0.0722));
    col = clamp(mix(vec3<f32>(luma), col, saturation), vec3<f32>(0.0), vec3<f32>(1.0));
    let bright = select(u.iResolution.w, 1.0, u.iResolution.w <= 0.001);
    let oled_mul = 1.0 - clamp(u.iTimeParams.w, 0.0, 1.0);
    col = col * clamp(bright, 0.0, 1.0) * oled_mul;

    return vec4<f32>(col, 1.0);
}
