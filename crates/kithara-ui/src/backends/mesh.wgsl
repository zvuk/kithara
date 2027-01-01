struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) color: vec4f,
}
@group(0) @binding(0) var<uniform> placement: vec4f;
@vertex fn vertex(@location(0) xy: vec2f, @location(1) color: vec4f) -> Vertex {
    let position = (xy + placement.xy) / placement.zw;
    return Vertex(vec4f(position * vec2f(2., -2.) + vec2f(-1., 1.), 0., 1.), vec4f(color.rgb * color.a, color.a));
}
@fragment fn fragment(in: Vertex) -> @location(0) vec4f {
    return in.color;
}
