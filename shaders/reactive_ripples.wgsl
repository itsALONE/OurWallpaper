// OurWallpaper Built-In Showcase Shader #5: Reactive Ripples
// Minimalist obsidian dark metallic fluid reacting to desktop cursor movement and audio bass beats.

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

fn sample_audio(band: u32) -> f32 {
    let b = min(band, 63u);
    let v = u.iAudio[b / 4u];
    let idx = b % 4u;
    if (idx == 0u) { return v.x; }
    if (idx == 1u) { return v.y; }
    if (idx == 2u) { return v.z; }
    return v.w;
}

fn ripple_height(p: vec2<f32>, mouse_p: vec2<f32>, t: f32, bass: f32, mid: f32) -> f32 {
    var h = 0.0;

    // Gentle ambient obsidian liquid swells
    h = h + sin(p.x * 4.5 + t * 0.7) * cos(p.y * 4.1 - t * 0.55) * 0.022;
    h = h + sin(length(p - vec2<f32>(-0.45, 0.22)) * 13.0 - t * 2.1) * 0.014 * exp(-length(p - vec2<f32>(-0.45, 0.22)) * 1.4);
    h = h + sin(length(p - vec2<f32>(0.52, -0.25)) * 11.5 - t * 1.85) * 0.014 * exp(-length(p - vec2<f32>(0.52, -0.25)) * 1.4);

    // Real-time cursor ripple rings
    let dm = length(p - mouse_p);
    let mouse_wave = sin(dm * 26.0 - t * 5.2) * exp(-dm * 3.1) * 0.048;
    let mouse_core = exp(-dm * dm * 38.0) * 0.032;
    h = h + mouse_wave + mouse_core;

    // Central bass-beat concentric pulse rings
    let dc = length(p);
    let bass_wave = sin(dc * 19.0 - t * 4.4) * exp(-dc * 1.65) * (0.015 + bass * 0.068);
    h = h + bass_wave;

    // Harmonic audio ring ripples along azimuth
    let angle = atan2(p.y, p.x);
    let band = u32(clamp(((angle / 6.2831853) + 0.5) * 48.0, 0.0, 63.0));
    let a_val = sample_audio(band);
    h = h + sin(dc * 28.0 - t * 3.2) * exp(-abs(dc - 0.38) * 6.5) * (0.008 + (a_val + mid) * 0.035);

    return h;
}

@fragment
fn fs_main(@builtin(position) frag_pos: vec4<f32>) -> @location(0) vec4<f32> {
    let res = max(u.iResolution.xy, vec2<f32>(1.0, 1.0));
    let uv = vec2<f32>(frag_pos.x / res.x, 1.0 - frag_pos.y / res.y);
    let aspect = res.x / res.y;
    let p = vec2<f32>((uv.x - 0.5) * aspect, uv.y - 0.5);
    let mouse_p = vec2<f32>((u.iMouse.z - 0.5) * aspect, u.iMouse.w - 0.5);

    let t = u.iTimeParams.x;
    let sens = u.iTimeParams.w;
    let bass = u.iAudioLevels.x * sens;
    let mid = u.iAudioLevels.y * sens;
    let high = u.iAudioLevels.z * sens;

    let eps = 0.004;
    let h0 = ripple_height(p, mouse_p, t, bass, mid);
    let hx = ripple_height(p + vec2<f32>(eps, 0.0), mouse_p, t, bass, mid);
    let hy = ripple_height(p + vec2<f32>(0.0, eps), mouse_p, t, bass, mid);

    let normal = normalize(vec3<f32>((h0 - hx) / eps, (h0 - hy) / eps, 1.0));
    let view = vec3<f32>(0.0, 0.0, 1.0);
    let refl = reflect(-view, normal);

    // Dual studio rim lights over brushed obsidian metal
    let l1 = normalize(vec3<f32>(0.65 * cos(t * 0.25), 0.55, 0.65));
    let l2 = normalize(vec3<f32>(-0.70, -0.35 * sin(t * 0.3), 0.62));
    let l3 = normalize(vec3<f32>(mouse_p.x - p.x, mouse_p.y - p.y, 0.45));

    let spec1 = pow(max(dot(refl, l1), 0.0), 36.0);
    let spec2 = pow(max(dot(refl, l2), 0.0), 28.0);
    let spec3 = pow(max(dot(refl, l3), 0.0), 22.0) * exp(-length(p - mouse_p) * 2.4);
    let fresnel = pow(1.0 - max(dot(normal, view), 0.0), 3.2);

    // Dark obsidian metallic base with subtle brushed grain
    let brushed = 0.96 + 0.04 * sin(p.y * 420.0 + h0 * 35.0);
    let base_metal = vec3<f32>(0.022, 0.026, 0.036) * brushed;

    // Iridescent thin-film tint driven by reflection normal
    let thin_film = 0.5 + 0.5 * cos(vec3<f32>(0.0, 2.0, 4.0) + (refl.x + refl.y) * 3.4 + t * 0.35);

    var col = base_metal;
    col = col + vec3<f32>(0.12, 0.78, 0.96) * spec1 * (0.95 + high * 0.45);
    col = col + vec3<f32>(0.68, 0.26, 0.94) * spec2 * (0.78 + mid * 0.45);
    col = col + vec3<f32>(0.24, 0.92, 0.84) * spec3 * 0.85;
    col = col + mix(vec3<f32>(0.08, 0.32, 0.52), thin_film * 0.55, 0.45) * fresnel * (0.72 + bass * 0.55);

    // Subtle glowing ring highlight on cursor proximity
    let dm = length(p - mouse_p);
    col = col + vec3<f32>(0.12, 0.65, 0.88) * exp(-dm * 6.0) * 0.16;

    // Tone-map & vignette
    col = col / (vec3<f32>(1.0) + col * 0.35);
    let vig = 1.0 - dot(p * vec2<f32>(0.48, 0.58), p * vec2<f32>(0.48, 0.58));
    col = col * clamp(vig, 0.55, 1.0);
    let bright = select(u.iResolution.w, 1.0, u.iResolution.w <= 0.001);
    col = col * clamp(bright, 0.3, 1.0);

    return vec4<f32>(col, 1.0);
}
