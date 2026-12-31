// How much of each point is in a mask set: the textures' alpha.

struct Point {
    @builtin(position) at: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@group(0) @binding(0) var art: texture_2d<f32>;
@group(0) @binding(1) var smooth_sampler: sampler;

@vertex
fn vertex(@location(0) at: vec2<f32>, @location(1) uv: vec2<f32>) -> Point {
    return Point(vec4(at, 0.0, 1.0), uv);
}

@fragment
fn fragment(point: Point) -> @location(0) vec4<f32> {
    return vec4(textureSample(art, smooth_sampler, point.uv).a);
}
