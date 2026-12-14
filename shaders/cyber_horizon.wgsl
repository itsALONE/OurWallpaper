// OurWallpaper Built-In Showcase Shader #3: Cyber Horizon
// Synthwave perspective grid with glowing retro sun and audio-reactive horizon peaks.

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

fn hash11(x: f32) -> f32 {
    return fract(sin(x * 127.1 + 311.7) * 43758.5453123);
}

fn noise1d(x: f32) -> f32 {
    let i = floor(x);
    let f = fract(x);
    let u1 = f * f * (3.0 - 2.0 * f);
    return mix(hash11(i), hash11(i + 1.0), u1);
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
    let mouse_shift = (u.iMouse.zw - vec2<f32>(0.5, 0.5)) * 0.14;

    let horizon_y = -0.04 + mouse_shift.y * 0.35;
    let rel_y = p.y - horizon_y;
    let cx = p.x - mouse_shift.x * 0.6;

    var col = vec3<f32>(0.0);

    if (rel_y >= 0.0) {
        // Deep synthwave twilight sky
        let sky_low = vec3<f32>(0.22, 0.04, 0.28);
        let sky_mid = vec3<f32>(0.07, 0.02, 0.16);
        let sky_top = vec3<f32>(0.015, 0.012, 0.045);
        col = mix(sky_low, sky_mid, smoothstep(0.0, 0.28, rel_y));
        col = mix(col, sky_top, smoothstep(0.24, 0.60, rel_y));

        // Horizon atmospheric neon glow
        let glow_band = exp(-rel_y * 12.0) * (0.75 + bass * 0.45);
        col = col + vec3<f32>(0.85, 0.12, 0.52) * glow_band * 0.55;

        // Crisp subtle stars in upper sky
        let sg = floor(vec2<f32>(cx, rel_y) * 120.0);
        let sc = fract(vec2<f32>(cx, rel_y) * 120.0) - 0.5;
        let sr = hash11(sg.x * 19.3 + sg.y * 131.7);
        if (sr > 0.986 && rel_y > 0.14) {
            let tw = 0.6 + 0.4 * sin(t * 3.0 + sr * 40.0);
            col = col + vec3<f32>(0.85, 0.90, 1.0) * smoothstep(0.32, 0.02, length(sc)) * tw * 0.65;
        }

        // Glowing segmented retro sunset sun
        let sun_center = vec2<f32>(0.0, 0.18);
        let sun_pos = vec2<f32>(cx, rel_y) - sun_center;
        let sun_r = 0.21 + bass * 0.018;
        let sun_d = length(sun_pos);

        // Soft corona halo
        let corona = exp(-max(sun_d - sun_r * 0.85, 0.0) * 6.5) * (0.55 + bass * 0.5);
        col = col + vec3<f32>(1.0, 0.26, 0.58) * corona * 0.65;

        if (sun_d < sun_r) {
            let sun_grad = clamp((sun_pos.y + sun_r) / (2.0 * sun_r), 0.0, 1.0);
            var sun_col = mix(vec3<f32>(1.0, 0.12, 0.48), vec3<f32>(1.0, 0.86, 0.22), sun_grad);
            // Iconic horizontal scanline slices in the lower half of the sun
            let slice_mask = smoothstep(0.08, -0.18, sun_pos.y);
            let stripe = sin((sun_pos.y - t * 0.025) * 95.0);
            let cutout = step(-0.35 + slice_mask * 0.92, stripe);
            let edge = smoothstep(sun_r, sun_r - 0.008, sun_d);
            col = mix(col, sun_col, edge * mix(1.0, cutout, slice_mask));
        }

        // Distant procedural mountain range modulated by 64-band FFT spectrum
        let sym_x = abs(cx);
        let band_idx = u32(clamp(sym_x * 46.0, 0.0, 63.0));
        let eq = sample_audio(band_idx) * sens * 0.065;
        let ridge_base = (0.025 + 0.075 * noise1d(cx * 3.8 + 4.0) + 0.03 * noise1d(cx * 9.5))
            * smoothstep(0.08, 0.42, sym_x);
        let mountain_h = ridge_base + eq * smoothstep(0.02, 0.28, sym_x);

        if (rel_y < mountain_h) {
            let rim = smoothstep(mountain_h - 0.012, mountain_h, rel_y);
            let m_dark = vec3<f32>(0.025, 0.012, 0.065);
            let m_rim = mix(vec3<f32>(0.96, 0.15, 0.68), vec3<f32>(0.10, 0.92, 1.0), clamp(sym_x, 0.0, 1.0));
            col = mix(m_dark, m_rim * (1.1 + high * 0.5), rim * 0.85);
        }
    } else {
        // Infinite glowing perspective synthwave grid
        let depth = max(-rel_y, 0.004);
        let z = 0.38 / depth;
        let gx = cx * z * 1.45;
        let gz = z + t * 2.4;

        let fx = abs(fract(gx - 0.5) - 0.5);
        let fz = abs(fract(gz - 0.5) - 0.5);
        let line_w = clamp(0.018 + depth * 0.04, 0.015, 0.06);

        let lx = smoothstep(line_w, 0.0, fx);
        let lz = smoothstep(line_w * 1.15, 0.0, fz);
        let grid = max(lx, lz);
        let grid_glow = exp(-fx * 14.0) * 0.35 + exp(-fz * 14.0) * 0.35;

        let fog = exp(-z * 0.095);
        let floor_base = mix(vec3<f32>(0.02, 0.01, 0.055), vec3<f32>(0.14, 0.02, 0.20), 1.0 - fog);

        // Neon cyan longitudinal rails + vibrant magenta transverse waves
        let grid_col = mix(vec3<f32>(0.98, 0.16, 0.66), vec3<f32>(0.08, 0.92, 1.0), clamp(abs(cx) * 0.9, 0.0, 1.0));
        let pulse = 0.85 + 0.35 * sin(gz * 0.45 - t * 2.5) + bass * 0.45 + mid * 0.25;

        col = floor_base + grid_col * (grid * 1.25 + grid_glow * 0.55) * fog * pulse;

        // Bright neon horizon laser seam
        let seam = exp(-depth * 48.0);
        col = col + vec3<f32>(1.0, 0.38, 0.82) * seam * (0.9 + bass * 0.6);
    }

    // Filmic tone-mapping & subtle CRT polish
    col = col / (vec3<f32>(1.0) + col * 0.32);
    let vig = 1.0 - dot((uv - 0.5) * 1.1, (uv - 0.5) * 1.1) * 0.55;
    col = col * clamp(vig, 0.62, 1.0);
    let bright = select(u.iResolution.w, 1.0, u.iResolution.w <= 0.001);
    col = col * clamp(bright, 0.3, 1.0);

    return vec4<f32>(col, 1.0);
}
