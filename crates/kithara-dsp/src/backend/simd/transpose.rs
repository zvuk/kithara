use fearless_simd::{f32x4, prelude::*, u64x2};

#[inline(always)]
pub(in crate::backend) fn transpose<S: Simd>([a, b, c, d]: [f32x4<S>; 4]) -> [f32x4<S>; 4] {
    let (ab0, ab1) = a.interleave(b);
    let (cd0, cd1) = c.interleave(d);
    let (x0, x1) = ab0
        .bitcast::<u64x2<S>>()
        .interleave(cd0.bitcast::<u64x2<S>>());
    let (x2, x3) = ab1
        .bitcast::<u64x2<S>>()
        .interleave(cd1.bitcast::<u64x2<S>>());
    [x0.bitcast(), x1.bitcast(), x2.bitcast(), x3.bitcast()]
}
