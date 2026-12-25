use std::{
    f64::consts::PI,
    ops::{Add, Div, Mul, Sub},
};

use fearless_simd::{f64x2, prelude::*};
use num_traits::ToPrimitive;

use crate::{
    backend::route::{route, table},
    consts::SILENT_PEAK,
    filter::Response,
};

/// What a step writes from its input and the two integrator outputs.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Tap {
    Response(Response),
    /// Gains of the input, the band-pass and the low-pass integrator output.
    Mix([f64; 3]),
}

pub(crate) fn svf_gains(cutoffs: &[f64], rate: f64, gains: &mut [f64]) {
    route!(table::svf_gains => (cutoffs, rate, gains));
}

#[inline(always)]
pub(super) fn step<S: Simd>(
    simd: S,
    x: f64x2<S>,
    [s1, s2]: [f64x2<S>; 2],
    coefficients: [f64; 3],
    damping: f64,
    tap: Tap,
) -> ([f64x2<S>; 2], f64x2<S>) {
    let [a1, a2, a3] = coefficients.map(|value| f64x2::splat(simd, value));
    let damping = f64x2::splat(simd, damping);
    let two = f64x2::splat(simd, 2.0);
    let v3 = x.sub(s2);
    let v1 = a1.mul(s1).add(a2.mul(v3));
    let v2 = s2.add(a2.mul(s1)).add(a3.mul(v3));
    let state = [two.mul(v1).sub(s1), two.mul(v2).sub(s2)];
    let output = match tap {
        Tap::Response(Response::LowPass) => v2,
        Tap::Response(Response::HighPass) => x.sub(damping.mul(v1)).sub(v2),
        Tap::Response(Response::AllPass) => x.sub(two.mul(damping).mul(v1)),
        Tap::Mix(gains) => {
            let [direct, band, low] = gains.map(|gain| f64x2::splat(simd, gain));
            direct.mul(x).add(band.mul(v1)).add(low.mul(v2))
        }
    };
    (state, output)
}

/// One channel-pair step in `f64x2`. Gathers state and input, runs the TPT
/// recurrence, scatters outputs, and reports whether the pair stayed silent.
#[inline(always)]
pub(crate) fn step_pair<S: Simd>(
    simd: S,
    samples: &mut [Option<&mut f32>],
    state1: &mut [f64],
    state2: &mut [f64],
    coefficients: [f64; 3],
    damping: f64,
    tap: Tap,
) -> bool {
    let s1 = f64x2::from_fn(simd, |lane| state1.get(lane).copied().unwrap_or(0.0));
    let s2 = f64x2::from_fn(simd, |lane| state2.get(lane).copied().unwrap_or(0.0));
    let x = f64x2::from_fn(simd, |lane| {
        samples
            .get(lane)
            .and_then(Option::as_deref)
            .copied()
            .map_or(0.0, f64::from)
    });
    let ([next1, next2], output) = step(simd, x, [s1, s2], coefficients, damping, tap);
    for (state, value) in state1.iter_mut().zip(next1.as_slice()) {
        *state = *value;
    }
    for (state, value) in state2.iter_mut().zip(next2.as_slice()) {
        *state = *value;
    }
    let mut quiet = true;
    for (sample, output) in samples.iter_mut().zip(output.as_slice()) {
        if let Some(sample) = sample.as_deref_mut() {
            let output = output.to_f32().unwrap_or(f32::NAN);
            quiet &= sample.abs() <= SILENT_PEAK && output.abs() <= SILENT_PEAK;
            *sample = output;
        }
    }
    quiet
}

/// One scalar-`f64` TPT step: the next state and the `tap` output, in the same
/// operation order as [`step`].
#[inline(always)]
pub(super) fn step_scalar(
    x: f64,
    [s1, s2]: [f64; 2],
    [a1, a2, a3]: [f64; 3],
    damping: f64,
    tap: Tap,
) -> ([f64; 2], f64) {
    let v3 = x - s2;
    let v1 = a1 * s1 + a2 * v3;
    let v2 = s2 + a2 * s1 + a3 * v3;
    let output = match tap {
        Tap::Response(Response::LowPass) => v2,
        Tap::Response(Response::HighPass) => x - damping * v1 - v2,
        Tap::Response(Response::AllPass) => x - 2.0 * damping * v1,
        Tap::Mix([direct, band, low]) => direct * x + band * v1 + low * v2,
    };
    ([2.0 * v1 - s1, 2.0 * v2 - s2], output)
}

/// Scalar-`f64` channel-pair step, bit-exact with [`step_pair`]. This is the
/// form the route selects on Apple Silicon.
#[inline(always)]
pub(crate) fn step_pair_scalar(
    samples: &mut [Option<&mut f32>],
    state1: &mut [f64],
    state2: &mut [f64],
    coefficients: [f64; 3],
    damping: f64,
    tap: Tap,
) -> bool {
    let mut quiet = true;
    for (sample, (s1, s2)) in samples
        .iter_mut()
        .zip(state1.iter_mut().zip(state2.iter_mut()))
    {
        let input = sample.as_deref().copied().unwrap_or(0.0);
        let ([next1, next2], output) =
            step_scalar(f64::from(input), [*s1, *s2], coefficients, damping, tap);
        *s1 = next1;
        *s2 = next2;
        if let Some(sample) = sample.as_deref_mut() {
            let output = output.to_f32().unwrap_or(f32::NAN);
            quiet &= input.abs() <= SILENT_PEAK && output.abs() <= SILENT_PEAK;
            *sample = output;
        }
    }
    quiet
}

#[inline(always)]
pub(super) fn cutoff_angles<'a, S: Simd>(
    simd: S,
    cutoffs: &[f64],
    rate: f64,
    angles: &'a mut [f64],
) -> &'a mut [f64] {
    let len = cutoffs.len().min(angles.len());
    let Some((angles, _)) = angles.split_at_mut_checked(len) else {
        return &mut [];
    };
    let pi = f64x2::splat(simd, PI);
    let rate = f64x2::splat(simd, rate);
    for (cutoffs, angles) in cutoffs.chunks(2).zip(angles.chunks_mut(2)) {
        let cutoff = f64x2::from_fn(simd, |lane| cutoffs.get(lane).copied().unwrap_or(0.0));
        let values = pi.mul(cutoff).div(rate);
        for (angle, value) in angles.iter_mut().zip(values.as_slice()).take(cutoffs.len()) {
            *angle = *value;
        }
    }
    angles
}

#[cfg(test)]
mod tests {
    use fearless_simd::{Level, dispatch};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::backend::{portable, route::table};

    fn cutoff_angles<S: Simd>(simd: S, cutoffs: &[f64], rate: f64, angles: &mut [f64]) -> usize {
        super::cutoff_angles(simd, cutoffs, rate, angles).len()
    }

    #[kithara::test]
    fn cutoff_angles_and_portable_tangents_keep_scalar_order_and_prefix() {
        for level in [Level::fallback(), Level::new()] {
            for len in [0, 1, 2, 3, 13, 255, 256, 257] {
                let cutoffs: Vec<_> = [f64::from_bits(1), 1e-305, 20.0, 1_000.0, 23_999.0]
                    .into_iter()
                    .cycle()
                    .take(len)
                    .collect();
                let mut output = vec![-7.0; len.saturating_add(1)];
                dispatch!(level, simd => {
                    assert_eq!(cutoff_angles(simd, &cutoffs, 48_000.0, &mut output), len);
                });
                for (actual, cutoff) in output.iter().zip(&cutoffs) {
                    assert_eq!(actual.to_bits(), (PI * cutoff / 48_000.0).to_bits());
                }
                dispatch!(level, simd => portable::svf_gains_kernel(simd, &cutoffs, 48_000.0, &mut output));
                for (actual, cutoff) in output.iter().zip(&cutoffs) {
                    assert_eq!(actual.to_bits(), (PI * cutoff / 48_000.0).tan().to_bits());
                }
                assert_eq!(
                    output.get(len).expect("unwritten tail").to_bits(),
                    (-7.0_f64).to_bits()
                );
            }
        }
    }

    #[kithara::test]
    fn platform_gains_preserve_double_precision_and_the_unwritten_tail() {
        let cutoffs = [
            f64::from_bits(1),
            1e-305,
            20.0,
            400.0,
            20_000.0,
            23_999.0,
            f64::from_bits(
                24_000.0_f64
                    .to_bits()
                    .checked_sub(1)
                    .expect("positive float bits"),
            ),
        ];
        for (name, svf_gains) in table::svf_gains::routes() {
            let mut gains = [-7.0; 8];
            svf_gains(&cutoffs, 48_000.0, &mut gains);
            for (actual, cutoff) in gains.iter().zip(cutoffs) {
                let expected = (PI * cutoff / 48_000.0).tan();
                if expected.abs() < f64::MIN_POSITIVE {
                    assert_eq!(actual.to_bits(), expected.to_bits(), "{name}");
                } else {
                    assert!(
                        (actual - expected).abs() <= 8.0 * f64::EPSILON * expected.abs(),
                        "{name}"
                    );
                }
            }
            assert_eq!(gains[7], -7.0, "{name}");
        }
    }

    #[kithara::test]
    fn simd_and_scalar_pair_steps_keep_the_same_state_output_and_quiet() {
        for tap in [
            Tap::Response(Response::LowPass),
            Tap::Response(Response::HighPass),
            Tap::Response(Response::AllPass),
            Tap::Mix([1.1, -0.3, 0.7]),
        ] {
            for damping in [0.1, 1.0, 10.0] {
                let gain = 0.4_f64;
                let a1 = (1.0 + gain * (gain + damping)).recip();
                let a2 = gain * a1;
                let coefficients = [a1, a2, gain * a2];
                let mut simd_a = 0.25_f32;
                let mut simd_b = -0.5_f32;
                let mut scalar_a = 0.25_f32;
                let mut scalar_b = -0.5_f32;
                let mut simd_samples = [Some(&mut simd_a), Some(&mut simd_b)];
                let mut scalar_samples = [Some(&mut scalar_a), Some(&mut scalar_b)];
                let mut simd_state1 = [1.0_f64, -1.0];
                let mut scalar_state1 = [1.0_f64, -1.0];
                let mut simd_state2 = [0.5_f64, 0.25];
                let mut scalar_state2 = [0.5_f64, 0.25];
                let mut simd_quiet = true;
                let mut scalar_quiet = true;
                dispatch!(Level::new(), simd => {
                    simd_quiet = step_pair(
                        simd,
                        &mut simd_samples,
                        &mut simd_state1,
                        &mut simd_state2,
                        coefficients,
                        damping,
                        tap,
                    );
                    scalar_quiet = step_pair_scalar(
                        &mut scalar_samples,
                        &mut scalar_state1,
                        &mut scalar_state2,
                        coefficients,
                        damping,
                        tap,
                    );
                });
                assert_eq!(simd_quiet, scalar_quiet);
                for (simd, scalar) in simd_state1.iter().zip(&scalar_state1) {
                    assert_eq!(simd.to_bits(), scalar.to_bits());
                }
                for (simd, scalar) in simd_state2.iter().zip(&scalar_state2) {
                    assert_eq!(simd.to_bits(), scalar.to_bits());
                }
                assert_eq!(simd_a.to_bits(), scalar_a.to_bits());
                assert_eq!(simd_b.to_bits(), scalar_b.to_bits());
            }
        }
    }
}
