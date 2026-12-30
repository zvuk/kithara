use std::ops::{Div, Mul};

use fearless_simd::prelude::*;
use kithara_sample::{pcm16_to_f32, quantize_pcm16, round_pcm16_scaled};

pub(in crate::backend) fn decode_scalar(bytes: &[u8], output: &mut [f32]) -> usize {
    let pairs = bytes.as_chunks::<2>().0;
    for (slot, pair) in output.iter_mut().zip(pairs) {
        *slot = pcm16_to_f32(i16::from_le_bytes(*pair));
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
    let scale = S::f32s::splat(simd, f32::from(i16::MIN).abs());
    let mut blocks = pairs.chunks_exact(S::f32s::LEN);
    let mut targets = output.chunks_exact_mut(S::f32s::LEN);
    for (block, target) in blocks.by_ref().zip(targets.by_ref()) {
        let values = S::i32s::from_fn(simd, |lane| {
            let pair = block.get(lane).expect("invariant: one pair per SIMD lane");
            i32::from(i16::from_le_bytes(*pair))
        });
        values.to_float::<S::f32s>().div(scale).store_slice(target);
    }
    decode_scalar(blocks.remainder().as_flattened(), targets.into_remainder());
    count
}

pub(in crate::backend) fn encode_scalar(input: &[f32], output: &mut [i16]) -> usize {
    for (slot, sample) in output.iter_mut().zip(input) {
        *slot = quantize_pcm16(*sample);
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
    let scale = S::f32s::splat(simd, f32::from(i16::MIN).abs());
    let mut blocks = input.chunks_exact(S::f32s::LEN);
    let mut targets = output.chunks_exact_mut(S::f32s::LEN);
    for (block, target) in blocks.by_ref().zip(targets.by_ref()) {
        let scaled = S::f32s::from_slice(simd, block).mul(scale);
        for (slot, sample) in target.iter_mut().zip(scaled.as_slice()) {
            *slot = round_pcm16_scaled(f64::from(*sample));
        }
    }
    encode_scalar(blocks.remainder(), targets.into_remainder());
    count
}
