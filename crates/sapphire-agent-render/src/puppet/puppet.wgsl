// A mesh of the puppet. All colours are sRGB values as they are in the file,
// multiplied by their alpha: that is how the editors of such puppets mix them.

struct Part {
    multiply: vec3<f32>,
    opacity: f32,
    screen: vec3<f32>,
    // Its entries in `clips`.
    first_clip: u32,
    clip_count: u32,
}

struct Point {
    @builtin(position) at: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) part: u32,
}

@group(0) @binding(0) var art: texture_2d<f32>;
@group(0) @binding(1) var smooth_sampler: sampler;
@group(1) @binding(0) var<storage, read> parts: array<Part>;
// A layer of `masks` times two, plus one to show outside of it.
@group(1) @binding(1) var<storage, read> clips: array<u32>;
@group(1) @binding(2) var masks: texture_2d_array<f32>;

@vertex
fn vertex(
    @location(0) at: vec2<f32>,
    @location(1) uv: vec2<f32>,
    @location(2) part: u32,
) -> Point {
    return Point(vec4(at, 0.0, 1.0), uv, part);
}

@fragment
fn fragment(point: Point) -> @location(0) vec4<f32> {
    let colour = textureSample(art, smooth_sampler, point.uv);
    let part = parts[point.part];
    var coverage = part.opacity;
    for (var i = part.first_clip; i < part.first_clip + part.clip_count; i++) {
        let clip = clips[i];
        let inside = textureLoad(masks, vec2<i32>(point.at.xy), clip / 2u, 0).r;
        coverage *= select(inside, 1.0 - inside, (clip & 1u) == 1u);
    }
    let multiplied = colour.rgb * part.multiply;
    let tinted = multiplied + part.screen * colour.a - multiplied * part.screen;
    return vec4(tinted, colour.a) * coverage;
}
