struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
}
struct Params {
    x: vec4f,
    y: vec4f,
}
@group(0) @binding(1) var picture: texture_2d<f32>;
@group(0) @binding(2) var filtering: sampler;
@group(0) @binding(0) var<uniform> params: Params;

@vertex fn vertex(@builtin(vertex_index) n: u32) -> Vertex {
    let uv = vec2f(f32(n & 1u), f32(n >> 1u));
    let p = vec3f(uv, 1.);
    let pos = vec2f(dot(params.x.xyz, p), dot(params.y.xyz, p));
    return Vertex(vec4f(pos * vec2f(2., -2.) + vec2f(-1., 1.), 0., 1.), uv);
}

@fragment fn fragment(in: Vertex) -> @location(0) vec4f {
    let texel = textureSample(picture, filtering, in.uv);
    let alpha = texel.a * params.x.w;
    return vec4f(texel.rgb * select(params.x.w, alpha, params.y.w > 0.), alpha);
}
