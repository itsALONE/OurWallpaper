// OurWallpaper Built-In Showcase Shader #1: Aurora Veil
// Flowing volumetric northern lights over a deep obsidian arctic night sky.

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
    var p = fract(p_in * vec2<f32>(234.34, 435.345));
    p = p + dot(p, p + 34.23);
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
    var val = 0.0;
    var amp = 0.5;
    let rot = mat2x2<f32>(0.80, -0.60, 0.60, 0.80);
    for (var i = 0; i < 4; i = i + 1) {
        val = val + amp * noise(p);
        p = rot * p * 2.04 + vec2<f32>(13.1, 7.7);
        amp = amp * 0.5;
    }
    return val;
}

fn sample_audio(band: u32) -> f32 {
    let b = min(band, 63u);
    let v = u.iAudio[b / 4u];
    let idx = b % 4u;
    if (idx == 0u) { return v.x; }
    if (idx == 1u) { return v.y; }
    if (idx == 2u) { return v.z; }
    return v.w;
}

@fragment
fn fs_main(@builtin(position) frag_pos: vec4<f32>) -> @location(0) vec4<f32> {
    let res = max(u.iResolution.xy, vec2<f32>(1.0, 1.0));
    let uv = vec2<f32>(frag_pos.x / res.x, 1.0 - frag_pos.y / res.y);
    let aspect = res.x / res.y;
    let p = vec2<f32>((uv.x - 0.5) * aspect, uv.y - 0.5);

    let t = u.iTimeParams.x;
    let sens = u.iTimeParams.w;
    let bass = u.iAudioLevels.x * sens;
    let mid = u.iAudioLevels.y * sens;
    let high = u.iAudioLevels.z * sens;
    let mouse_offset = (u.iMouse.zw - vec2<f32>(0.5, 0.5)) * 0.18;

    // Deep obsidian arctic night sky gradient
    let sky_top = vec3<f32>(0.015, 0.022, 0.048);
    let sky_mid = vec3<f32>(0.022, 0.042, 0.082);
    let sky_hor = vec3<f32>(0.032, 0.075, 0.115);
    var col = mix(sky_hor, sky_mid, smoothstep(0.0, 0.45, uv.y));
    col = mix(col, sky_top, smoothstep(0.4, 1.0, uv.y));

    // Crisp twinkling stars above the horizon
    let star_grid = floor((p + mouse_offset * 0.25) * 140.0);
    let star_cell = fract((p + mouse_offset * 0.25) * 140.0) - 0.5;
    let star_rnd = hash21(star_grid);
    if (star_rnd > 0.985 && uv.y > 0.16) {
        let dist = length(star_cell);
        let twinkle = 0.65 + 0.35 * sin(t * (2.0 + star_rnd * 5.0) + star_rnd * 60.0);
        let star_glow = smoothstep(0.35, 0.02, dist) * twinkle * smoothstep(0.16, 0.42, uv.y);
        let tint = mix(vec3<f32>(0.75, 0.88, 1.0), vec3<f32>(1.0, 0.92, 0.82), fract(star_rnd * 19.3));
        col = col + tint * star_glow * 0.85;
    }

    // Layered volumetric aurora curtains
    var aurora = vec3<f32>(0.0);
    let view_x = p.x + mouse_offset.x * 0.85;
    let view_y = max(uv.y - 0.12 + mouse_offset.y * 0.22, 0.001);

    for (var layer = 0; layer < 5; layer = layer + 1) {
        let fi = f32(layer);
        let depth = 0.65 + fi * 0.42;
        let speed = t * (0.11 + fi * 0.025);

        let proj_x = view_x * depth * 1.45;
        let ribbon_wave =
            sin(proj_x * 1.35 + speed + fi * 1.7) * 0.16
            + sin(proj_x * 2.8 - speed * 1.3 + fi) * 0.07
            + (fbm(vec2<f32>(proj_x * 0.85 + speed * 0.5, fi * 2.3 + t * 0.04)) - 0.5) * 0.28;

        let band_height = 0.28 + fi * 0.065 + ribbon_wave;
        let dy = view_y - band_height;

        // Sharp ionized base edge, soft tall upward curtain rays
        let lower_mask = smoothstep(-0.07, 0.025, dy);
        let upper_fade = exp(-max(dy, 0.0) * (4.6 - fi * 0.35));

        // Vertical ray striations inside the curtain
        let ray_coord = vec2<f32>(proj_x * 5.2 + sin(t * 0.25 + fi) * 1.4, view_y * 2.2 - t * 0.12);
        let rays = 0.45 + 0.55 * fbm(ray_coord);
        let fine_rays = 0.65 + 0.35 * sin(proj_x * 22.0 + fbm(ray_coord * 1.5) * 6.0 - t * 0.8);

        let band_audio = sample_audio(u32(layer * 10 + 4)) * sens;
        let intensity = lower_mask * upper_fade * rays * fine_rays * (0.34 + bass * 0.22 + band_audio * 0.25);

        // Altitude-dependent physical emission spectrum: teal-green -> cyan -> violet-magenta
        let alt = clamp(dy * 3.1, 0.0, 1.0);
        let c_low = vec3<f32>(0.08, 0.96, 0.58);
        let c_mid = vec3<f32>(0.10, 0.72, 0.98);
        let c_top = vec3<f32>(0.58, 0.22, 0.96);
        var band_col = mix(c_low, c_mid, smoothstep(0.0, 0.48, alt));
        band_col = mix(band_col, c_top, smoothstep(0.38, 0.95, alt));
        band_col = band_col + vec3<f32>(0.15, 0.05, 0.22) * (mid + high) * alt;

        aurora = aurora + band_col * intensity / (0.85 + fi * 0.28);
    }

    col = col + aurora * 0.95;

    // Distant dark mountain silhouette & glacial water reflection at bottom
    let ridge_x = p.x * 2.2 + 1.5 + mouse_offset.x * 0.3;
    let ridge = 0.10 + 0.055 * fbm(vec2<f32>(ridge_x * 1.6, 2.1))
        + 0.025 * sin(ridge_x * 3.1);

    let water_line = 0.085;
    if (uv.y < ridge && uv.y >= water_line) {
        // Silhouette ridge with subtle aurora rim bounce
        let slope = smoothstep(water_line, ridge, uv.y);
        col = vec3<f32>(0.012, 0.018, 0.030) + aurora * 0.08 * slope;
    } else if (uv.y < water_line) {
        // Calm dark lake reflecting the aurora above
        let ripple = sin(uv.x * 85.0 + t * 1.4 + uv.y * 120.0) * 0.004;
        let refl_fade = smoothstep(0.0, water_line, uv.y);
        col = vec3<f32>(0.010, 0.018, 0.032) + aurora * (0.28 + ripple * 8.0) * (0.4 + 0.6 * refl_fade);
    }

    // Subtle filmic tone mapping & vignette
    col = col / (vec3<f32>(1.0) + col * 0.42);
    let vig = 1.0 - dot(p * vec2<f32>(0.42, 0.55), p * vec2<f32>(0.42, 0.55));
    col = col * clamp(vig, 0.62, 1.0);
    col = pow(max(col, vec3<f32>(0.0)), vec3<f32>(0.92));

    return vec4<f32>(col, 1.0);
}
