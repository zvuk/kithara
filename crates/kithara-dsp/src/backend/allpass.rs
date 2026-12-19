use std::ops::{Add, Div, Mul, Sub};

use fearless_simd::{f64x2, prelude::*};
use num_traits::ToPrimitive;

/// Runs one channel-pair frame through `STAGES` normalized all-pass stages
/// in `f64x2`. Feeds `feedback` times the last output into input, runs each
/// stage at lane gain, and stores the output.
#[inline(always)]
pub(crate) fn cascade_pair<S: Simd, const STAGES: usize>(
    simd: S,
    samples: &mut [Option<&mut f32>],
    stages: [&mut [f64]; STAGES],
    memory: &mut [f64],
    gains: &[f64],
    feedback: f64,
) {
    let lanes =
        |values: &[f64]| f64x2::from_fn(simd, |lane| values.get(lane).copied().unwrap_or(0.0));
    let one = f64x2::splat(simd, 1.0);
    let gain = lanes(gains);
    let norm = one.add(gain);
    let a = one.sub(gain).div(norm);
    let b = f64x2::splat(simd, 2.0).mul(gain.sqrt()).div(norm);
    let input = f64x2::from_fn(simd, |lane| {
        samples
            .get(lane)
            .and_then(Option::as_deref)
            .copied()
            .map_or(0.0, f64::from)
    });
    let mut x = input.add(f64x2::splat(simd, feedback).mul(lanes(memory)));
    for stage in stages {
        let state = lanes(stage);
        let output = b.mul(state).sub(a.mul(x));
        let next = b.mul(x).add(a.mul(state));
        for (slot, value) in stage.iter_mut().zip(next.as_slice()) {
            *slot = *value;
        }
        x = output;
    }
    for (slot, value) in memory.iter_mut().zip(x.as_slice()) {
        *slot = *value;
    }
    for (sample, value) in samples.iter_mut().zip(x.as_slice()) {
        if let Some(sample) = sample.as_deref_mut() {
            *sample = value.to_f32().unwrap_or(f32::NAN);
        }
    }
}

/// Scalar-`f64` form of [`cascade_pair`], bit-exact with it lane by lane.
#[inline(always)]
pub(crate) fn cascade_pair_scalar<const STAGES: usize>(
    samples: &mut [Option<&mut f32>],
    mut stages: [&mut [f64]; STAGES],
    memory: &mut [f64],
    gains: &[f64],
    feedback: f64,
) {
    for (lane, ((sample, previous), gain)) in samples
        .iter_mut()
        .zip(memory.iter_mut())
        .zip(gains)
        .enumerate()
    {
        let norm = 1.0 + gain;
        let a = (1.0 - gain) / norm;
        let b = 2.0 * gain.sqrt() / norm;
        let input = sample.as_deref().copied().map_or(0.0, f64::from);
        let mut x = input + feedback * *previous;
        for stage in &mut stages {
            if let Some(state) = stage.get_mut(lane) {
                let output = b * *state - a * x;
                *state = b * x + a * *state;
                x = output;
            }
        }
        *previous = x;
        if let Some(sample) = sample.as_deref_mut() {
            *sample = x.to_f32().unwrap_or(f32::NAN);
        }
    }
}
