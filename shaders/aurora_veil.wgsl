// OurWallpaper Built-In Showcase Shader #1: Aurora Veil
// Flowing volumetric northern lights over a deep obsidian arctic night sky.
// Uses C-infinity smooth exponential curves and strictly positive noise domains
// so the aurora curtains blend seamlessly from horizon to zenith with zero horizontal seams.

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
    // Quintic Hermite interpolation (C2 smooth) eliminates derivative kinks on noise grid boundaries.
    let s = f * f * f * (f * (f * 6.0 - 15.0) + 10.0);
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
        p = rot * p * 2.03 + vec2<f32>(13.1, 7.7);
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

/// Smooth softplus approximation to max(x, 0) with continuous derivatives everywhere (zero crease at x = 0).
fn softplus(x: f32, k: f32) -> f32 {
    return 0.5 * (x + sqrt(x * x + k * k));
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
    let mouse_offset = (u.iMouse.zw - vec2<f32>(0.5, 0.5)) * 0.16;

    // Continuous exponential arctic night sky gradient from horizon to zenith (no Mach-band seams).
    let y_sky = clamp(uv.y, 0.0, 1.0);
    let sky_top = vec3<f32>(0.012, 0.018, 0.044);
    let sky_mid = vec3<f32>(0.022, 0.044, 0.088);
    let sky_hor = vec3<f32>(0.036, 0.084, 0.126);
    var col = mix(sky_mid, sky_top, pow(y_sky, 1.25));
    col = mix(col, sky_hor, exp(-y_sky * 3.4));

    // Crisp twinkling stars above the horizon (strictly positive coordinate domain avoids y=0.5 axis flips).
    let star_uv = vec2<f32>(uv.x * aspect, uv.y) + vec2<f32>(11.3, 17.7) + mouse_offset * 0.22;
    let star_grid = floor(star_uv * 135.0);
    let star_cell = fract(star_uv * 135.0) - 0.5;
    let star_rnd = hash21(star_grid);
    if (star_rnd > 0.985) {
        let dist = length(star_cell);
        let twinkle = 0.65 + 0.35 * sin(t * (2.0 + star_rnd * 5.0) + star_rnd * 60.0);
        let horizon_fade = smoothstep(0.14, 0.44, y_sky);
        let star_glow = smoothstep(0.35, 0.02, dist) * twinkle * horizon_fade;
        let tint = mix(vec3<f32>(0.75, 0.88, 1.0), vec3<f32>(1.0, 0.92, 0.82), fract(star_rnd * 19.3));
        col = col + tint * star_glow * 0.85;
    }

    // Layered volumetric aurora curtains with continuous softplus profiles from horizon to zenith.
    var aurora = vec3<f32>(0.0);
    let view_x = p.x + mouse_offset.x * 0.85;
    let view_y = y_sky + mouse_offset.y * 0.14;

    for (var layer = 0; layer < 5; layer = layer + 1) {
        let fi = f32(layer);
        let depth = 0.68 + fi * 0.38;
        let speed = t * (0.11 + fi * 0.024);

        let proj_x = view_x * depth * 1.40;
        let ribbon_wave =
            sin(proj_x * 1.25 + speed + fi * 1.65) * 0.14
            + sin(proj_x * 2.55 - speed * 1.25 + fi * 0.9) * 0.065
            + (fbm(vec2<f32>(proj_x * 0.80 + speed * 0.45 + 31.7, fi * 2.7 + t * 0.035 + 19.3)) - 0.5) * 0.24;

        let band_height = 0.30 + fi * 0.075 + ribbon_wave;
        let dy = view_y - band_height;

        // Smooth C-infinity ionized base and tall upward fading curtain (zero crease at dy = 0).
        let dy_up = softplus(dy, 0.065);
        let lower_mask = smoothstep(-0.14, 0.06, dy);
        let upper_fade = exp(-dy_up * (3.8 - fi * 0.28));

        // Vertical luminous ray striations kept in strictly positive noise space.
        let ray_coord = vec2<f32>(
            proj_x * 4.8 + sin(t * 0.22 + fi) * 1.3 + 47.2,
            view_y * 1.8 - t * 0.09 + 29.5
        );
        let rays = 0.48 + 0.52 * fbm(ray_coord);
        let fine_rays = 0.68 + 0.32 * sin(proj_x * 20.0 + fbm(ray_coord * 1.4) * 5.5 - t * 0.75);

        let band_audio = sample_audio(u32(layer * 10 + 4)) * sens;
        let intensity = lower_mask * upper_fade * rays * fine_rays * (0.36 + bass * 0.22 + band_audio * 0.24);

        // Smooth altitude emission spectrum: emerald-green -> cyan -> electric violet
        let alt = 1.0 - exp(-dy_up * 2.9);
        let c_low = vec3<f32>(0.08, 0.96, 0.58);
        let c_mid = vec3<f32>(0.10, 0.72, 0.98);
        let c_top = vec3<f32>(0.58, 0.22, 0.96);
        var band_col = mix(c_low, c_mid, smoothstep(0.0, 0.52, alt));
        band_col = mix(band_col, c_top, smoothstep(0.35, 0.96, alt));
        band_col = band_col + vec3<f32>(0.14, 0.05, 0.22) * (mid + high) * alt;

        aurora = aurora + band_col * intensity / (0.88 + fi * 0.26);
    }

    // Gentle vertical atmospheric envelope so aurora melts smoothly into the horizon & zenith
    let sky_envelope = smoothstep(0.06, 0.28, y_sky);
    col = col + aurora * 0.95 * sky_envelope;

    // Distant anti-aliased mountain ridge & softly blended glacial reflection at bottom
    let ridge_x = p.x * 2.1 + 18.5 + mouse_offset.x * 0.25;
    let ridge = 0.095 + 0.052 * fbm(vec2<f32>(ridge_x * 1.5, 14.1))
        + 0.022 * sin(ridge_x * 2.9);
    let water_line = 0.078;

    let mountain_mask = smoothstep(ridge + 0.004, ridge - 0.004, y_sky) * smoothstep(water_line - 0.004, water_line + 0.004, y_sky);
    let ridge_slope = clamp((y_sky - water_line) / max(ridge - water_line, 0.01), 0.0, 1.0);
    let mountain_col = vec3<f32>(0.011, 0.016, 0.028) + aurora * 0.08 * ridge_slope;
    col = mix(col, mountain_col, mountain_mask);

    let water_mask = smoothstep(water_line + 0.005, water_line - 0.005, y_sky);
    let ripple = sin(uv.x * 80.0 + t * 1.3 + y_sky * 110.0) * 0.003;
    let refl_fade = smoothstep(0.0, water_line, y_sky);
    let water_col = vec3<f32>(0.010, 0.017, 0.032) + aurora * (0.24 + ripple * 6.0) * (0.35 + 0.65 * refl_fade);
    col = mix(col, water_col, water_mask);

    // Filmic tone-mapping & gentle vignette
    col = col / (vec3<f32>(1.0) + col * 0.40);
    let vig = 1.0 - dot(p * vec2<f32>(0.40, 0.50), p * vec2<f32>(0.40, 0.50));
    col = col * clamp(vig, 0.64, 1.0);
    col = pow(max(col, vec3<f32>(0.0)), vec3<f32>(0.92));
    let bright = select(u.iResolution.w, 1.0, u.iResolution.w <= 0.001);
    col = col * clamp(bright, 0.3, 1.0);

    return vec4<f32>(col, 1.0);
}
