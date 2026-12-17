// The incoming wallpaper has already filled the target. The blend unit
// keeps (1 - alpha) of that color and adds alpha of the frozen frame.
@group(0) @binding(0) var previous: texture_2d<f32>;
@group(0) @binding(1) var<uniform> progress: f32;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let uv = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4f(uv * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let color = textureLoad(previous, vec2i(pos.xy), 0);
    return vec4f(color.rgb, 1.0 - smoothstep(0.0, 1.0, progress));
}
