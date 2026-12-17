// One viewport per physical display. No filtering or resampling of the glyph mask.
@group(0) @binding(0) var clock_tile: texture_2d<f32>;

struct Vertex {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> Vertex {
    let uv = vec2<f32>(f32((i << 1u) & 2u), f32(i & 2u));
    return Vertex(vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0), uv);
}

@fragment
fn fs_main(in: Vertex) -> @location(0) vec4<f32> {
    let pixel = vec2<i32>(in.uv * vec2<f32>(textureDimensions(clock_tile)));
    return textureLoad(clock_tile, pixel, 0);
}
