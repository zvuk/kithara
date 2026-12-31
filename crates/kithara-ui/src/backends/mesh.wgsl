struct Vertex {
    @builtin(position) position: vec4f,
    @location(0) color: vec4f,
}
@vertex fn vertex(@location(0) position: vec2f, @location(1) color: vec4f) -> Vertex {
    return Vertex(vec4f(position * vec2f(2., -2.) + vec2f(-1., 1.), 0., 1.), color);
}
@fragment fn fragment(in: Vertex) -> @location(0) vec4f {
    return in.color;
}
