struct Ramp {
    @builtin(position) position: vec4f,
    @location(0) t: f32,
    @location(1) @interpolate(flat) a: vec4u,
    @location(2) @interpolate(flat) b: vec4u,
    @location(3) @interpolate(flat) c: vec4u,
    @location(4) @interpolate(flat) d: vec4u,
    @location(5) @interpolate(flat) stops: vec4u,
}

@group(0) @binding(0) var<uniform> placement: vec4f;

@vertex fn vertex(@location(0) xy: vec2f, @location(1) a: vec4u,
    @location(2) b: vec4u, @location(3) c: vec4u, @location(4) d: vec4u,
    @location(5) stops: vec4u, @location(6) axis: vec4f) -> Ramp {
    let v = axis.zw - axis.xy;
    let length2 = dot(v, v);
    let t = select(1., dot(xy - axis.xy, v) / length2, length2 > 0.);
    let p = (xy + placement.xy) / placement.zw;
    return Ramp(vec4f(p * vec2f(2., -2.) + vec2f(-1., 1.), 0., 1.), t, a, b, c, d, stops);
}

fn color(bits: vec2u) -> vec4f {
    let rgba = vec4f(unpack2x16float(bits.x).yx, unpack2x16float(bits.y).yx);
    return vec4f(rgba.rgb * rgba.a, rgba.a);
}

@fragment fn fragment(ramp: Ramp) -> @location(0) vec4f {
    let colors = array(ramp.a.xy, ramp.a.zw, ramp.b.xy, ramp.b.zw,
                       ramp.c.xy, ramp.c.zw, ramp.d.xy, ramp.d.zw);
    var previous = color(colors[0]);
    var left = unpack2x16float(ramp.stops.x).y;
    if ramp.t < left { return previous; }
    for (var i = 1u; i < 8u; i++) {
        let right = unpack2x16float(ramp.stops[i / 2u])[1u - i % 2u];
        if right > 1. { break; }
        let next = color(colors[i]);
        if ramp.t < right && right > left {
            return mix(previous, next, clamp((ramp.t - left) / (right - left), 0., 1.));
        }
        previous = next;
        left = right;
    }
    return previous;
}
