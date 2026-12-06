use std::ops::{Add, Mul, Sub};

use fearless_simd::prelude::*;

use super::simd::{padded, update};

pub(in crate::backend) fn svf_gains_kernel<S: Simd>(
    simd: S,
    cutoffs: &[f64],
    rate: f64,
    gains: &mut [f64],
) {
    for gain in super::svf::cutoff_angles(simd, cutoffs, rate, gains) {
        *gain = gain.tan();
    }
}

pub(in crate::backend) fn sine_f64_scalar(input: &[f64], output: &mut [f64]) -> usize {
    let len = input.len().min(output.len());
    for (dst, src) in output.iter_mut().zip(input).take(len) {
        *dst = src.sin();
    }
    len
}

#[inline(always)]
pub(in crate::backend) fn multiply_in_place_kernel<S: Simd>(
    simd: S,
    samples: &mut [f32],
    gains: &[f32],
) -> usize {
    update(simd, samples, [gains], |x, [gain]| Mul::mul(x, gain))
}

#[cfg(feature = "spectrum")]
#[inline(always)]
pub(in crate::backend) fn multiply_kernel<S: Simd>(
    simd: S,
    a: &[f32],
    b: &[f32],
    output: &mut [f32],
) -> usize {
    zip_map(simd, [a, b], output, Mul::mul)
}

/// `output[i] = f(a[i], b[i])` over the common prefix of the three
/// slices, a vector at a time; returns the prefix length.
#[cfg(feature = "spectrum")]
#[inline(always)]
fn zip_map<S: Simd, F: Fn(S::f32s, S::f32s) -> S::f32s>(
    simd: S,
    [a, b]: [&[f32]; 2],
    output: &mut [f32],
    f: F,
) -> usize {
    let len = a.len().min(b.len()).min(output.len());
    let (Some(a), Some(b), Some(output)) = (a.get(..len), b.get(..len), output.get_mut(..len))
    else {
        return 0;
    };
    let lanes = S::f32s::LEN;
    let mut lefts = a.chunks_exact(lanes);
    let mut rights = b.chunks_exact(lanes);
    let mut outputs = output.chunks_exact_mut(lanes);
    for ((x, y), out) in (&mut lefts).zip(&mut rights).zip(&mut outputs) {
        f(S::f32s::from_slice(simd, x), S::f32s::from_slice(simd, y)).store_slice(out);
    }
    let tail = f(
        padded(simd, lefts.remainder()),
        padded(simd, rights.remainder()),
    );
    for (slot, value) in outputs.into_remainder().iter_mut().zip(tail.as_slice()) {
        *slot = *value;
    }
    len
}

/// `Σ a[i]·b[i]` over the common prefix: one multiply-add per lane, then
/// the lanes summed.
#[inline(always)]
pub(in crate::backend) fn dot<S: Simd>(simd: S, a: &[f32], b: &[f32]) -> f32 {
    let len = a.len().min(b.len());
    let (Some(a), Some(b)) = (a.get(..len), b.get(..len)) else {
        return 0.0;
    };
    let mut lefts = a.chunks_exact(S::f32s::LEN);
    let mut rights = b.chunks_exact(S::f32s::LEN);
    let mut sum = S::f32s::splat(simd, 0.0);
    for (x, y) in (&mut lefts).zip(&mut rights) {
        sum = S::f32s::from_slice(simd, x).mul_add(S::f32s::from_slice(simd, y), sum);
    }
    padded(simd, lefts.remainder())
        .mul_add(padded(simd, rights.remainder()), sum)
        .reduce_sum()
}

#[inline(always)]
pub(in crate::backend) fn sum_squares_kernel<S: Simd>(simd: S, samples: &[f32]) -> f32 {
    dot(simd, samples, samples)
}

#[inline(always)]
pub(in crate::backend) fn affine_kernel<S: Simd>(
    simd: S,
    samples: &mut [f32],
    scale: f32,
    offset: f32,
) -> usize {
    let (scale, offset) = (S::f32s::splat(simd, scale), S::f32s::splat(simd, offset));
    update(simd, samples, [], |x, []| x.mul_add_precise(scale, offset))
}

#[inline(always)]
pub(in crate::backend) fn sub_kernel<S: Simd>(simd: S, x: &mut [f32], y: &[f32]) -> usize {
    update(simd, x, [y], |x, [y]| x.sub(y))
}

#[inline(always)]
pub(in crate::backend) fn scale_add_kernel<S: Simd>(
    simd: S,
    x: &[f32],
    gain: f32,
    acc: &mut [f32],
) -> usize {
    let gain = S::f32s::splat(simd, gain);
    update(simd, acc, [x], |acc, [x]| x.mul_add_precise(gain, acc))
}

#[inline(always)]
pub(in crate::backend) fn add_kernel<S: Simd>(simd: S, x: &[f32], acc: &mut [f32]) -> usize {
    update(simd, acc, [x], |acc, [x]| acc.add(x))
}
