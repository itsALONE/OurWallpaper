// The incoming wallpaper has already filled the target. The blend unit
// keeps (1 - alpha) of that color and adds alpha of the frozen frame.
// When `blur_dissolve > 0.5`, applies a smooth bell-curve 9-tap radial blur dissolve.
struct FadeUniform {
    progress: f32,
    blur_dissolve: f32,
    _pad0: f32,
    _pad1: f32,
};

@group(0) @binding(0) var previous: texture_2d<f32>;
@group(0) @binding(1) var<uniform> params: FadeUniform;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let uv = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4f(uv * 2.0 - 1.0, 0.0, 1.0);
}

fn load_clamped(coord: vec2i, max_coord: vec2i) -> vec3f {
    return textureLoad(previous, clamp(coord, vec2i(0, 0), max_coord), 0).rgb;
}

@fragment
fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let p = clamp(params.progress, 0.0, 1.0);
    let alpha = 1.0 - smoothstep(0.0, 1.0, p);
    let dims = vec2i(textureDimensions(previous, 0));
    let max_c = max(dims - vec2i(1, 1), vec2i(0, 0));
    let base = vec2i(pos.xy);

    if (params.blur_dissolve < 0.5) {
        let color = load_clamped(base, max_c);
        return vec4f(color, alpha);
    }

    let r = i32(round(sin(p * 3.14159265) * 14.0));
    if (r <= 0) {
        return vec4f(load_clamped(base, max_c), alpha);
    }
    let d = max(i32(round(f32(r) * 0.70710678)), 1);
    let color = load_clamped(base, max_c) * 0.24
        + load_clamped(base + vec2i( r,  0), max_c) * 0.11
        + load_clamped(base + vec2i(-r,  0), max_c) * 0.11
        + load_clamped(base + vec2i( 0,  r), max_c) * 0.11
        + load_clamped(base + vec2i( 0, -r), max_c) * 0.11
        + load_clamped(base + vec2i( d,  d), max_c) * 0.08
        + load_clamped(base + vec2i(-d,  d), max_c) * 0.08
        + load_clamped(base + vec2i( d, -d), max_c) * 0.08
        + load_clamped(base + vec2i(-d, -d), max_c) * 0.08;
    return vec4f(color, alpha);
}
