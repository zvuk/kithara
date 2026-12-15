use std::ops::{Div, Mul};

use fearless_simd::prelude::*;
use num_traits::cast;

pub(in crate::backend) fn decode_scalar(bytes: &[u8], output: &mut [f32]) -> usize {
    let pairs = bytes.as_chunks::<2>().0;
    for (slot, pair) in output.iter_mut().zip(pairs) {
        *slot = f32::from(i16::from_le_bytes(*pair)) / 32768.0;
    }
    pairs.len().min(output.len())
}

pub(in crate::backend) fn decode_kernel<S: Simd>(
    simd: S,
    bytes: &[u8],
    output: &mut [f32],
) -> usize {
    let pairs = bytes.as_chunks::<2>().0;
    let count = pairs.len().min(output.len());
    let (Some(pairs), Some(output)) = (pairs.get(..count), output.get_mut(..count)) else {
        return 0;
    };
    let scale = S::f32s::splat(simd, 32768.0);
    for (pairs, output) in pairs
        .chunks(S::f32s::LEN)
        .zip(output.chunks_mut(S::f32s::LEN))
    {
        let values = S::i32s::from_fn(simd, |lane| {
            pairs
                .get(lane)
                .map_or(0, |pair| i32::from(i16::from_le_bytes(*pair)))
        });
        super::simd::store::<S>(values.to_float::<S::f32s>().div(scale), output);
    }
    count
}

pub(in crate::backend) fn encode_scalar(input: &[f32], output: &mut [i16]) -> usize {
    for (slot, sample) in output.iter_mut().zip(input) {
        *slot = quantize(sample * 32768.0);
    }
    input.len().min(output.len())
}

pub(in crate::backend) fn encode_kernel<S: Simd>(
    simd: S,
    input: &[f32],
    output: &mut [i16],
) -> usize {
    let count = input.len().min(output.len());
    let (Some(input), Some(output)) = (input.get(..count), output.get_mut(..count)) else {
        return 0;
    };
    let scale = S::f32s::splat(simd, 32768.0);
    for (input, output) in input
        .chunks(S::f32s::LEN)
        .zip(output.chunks_mut(S::f32s::LEN))
    {
        let scaled = super::simd::vector::<S>(simd, input).mul(scale);
        for (slot, sample) in output.iter_mut().zip(scaled.as_slice()) {
            *slot = quantize(*sample);
        }
    }
    count
}

/// Scalar rounding keeps half-away ties independent of the SIMD rounding mode.
fn quantize(scaled: f32) -> i16 {
    cast(
        scaled
            .round()
            .clamp(f32::from(i16::MIN), f32::from(i16::MAX)),
    )
    .unwrap_or(0)
}

#[cfg(test)]
mod tests;
