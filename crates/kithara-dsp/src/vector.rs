use std::num::NonZeroUsize;

use crate::backend::{
    self,
    route::{route, table},
};

/// Index of the last sample with `abs(x) > limit`; `None` if no sample matches.
/// `NaN` values do not match. No sanitization or allocation.
#[must_use]
pub fn last_loud(samples: &[f32], limit: f32) -> Option<usize> {
    backend::last_loud(samples, limit)
}

/// `Σx²` over `samples`; `0.0` for an empty slice.
///
/// Within `N·ε·Σx²` of the exact sum. A `NaN` or an infinite sample carries
/// through: the kernel never sanitizes.
#[must_use]
pub fn sum_squares(samples: &[f32]) -> f32 {
    route!(table::sum_squares => (samples))
}

/// `output[i] = start + i*step`, rounded once while `i` stays below 2^24;
/// returns `output.len()`.
pub fn ramp(output: &mut [f32], start: f32, step: f32) -> usize {
    backend::ramp(output, start, step)
}

/// `samples[i] /= divisor`, correctly rounded as IEEE division; returns
/// `samples.len()`.
pub fn div(samples: &mut [f32], divisor: f32) -> usize {
    backend::div(samples, divisor)
}

/// `samples[i] *= gain`, correctly rounded as IEEE multiplication; returns
/// `samples.len()`. Preserves signed zero and non-finite propagation without
/// sanitization; `NaN` payloads are unspecified.
#[inline(always)]
pub fn scale_in_place(samples: &mut [f32], gain: f32) -> usize {
    if let [sample] = samples {
        *sample *= gain;
        return 1;
    }
    backend::scale_in_place(samples, gain)
}

/// `samples[i] = samples[i]*scale + offset`, within 1 ulp of the exact
/// value; returns `samples.len()`.
pub fn affine(samples: &mut [f32], scale: f32, offset: f32) -> usize {
    route!(table::affine => (samples, scale, offset))
}

/// `x[i] -= y[i]` over the common prefix, correctly rounded; returns its
/// length.
pub fn sub(x: &mut [f32], y: &[f32]) -> usize {
    route!(table::sub => (x, y))
}

/// `acc[i] += x[i]*gain` over the common prefix, within 1 ulp of the exact
/// value; returns its length.
pub fn scale_add(x: &[f32], gain: f32, acc: &mut [f32]) -> usize {
    route!(table::scale_add => (x, gain, acc))
}

/// `acc[i] += x[i]*y[i]`, rounded once, over the common prefix of the three
/// slices; returns its length.
pub fn mul_add(x: &[f32], y: &[f32], acc: &mut [f32]) -> usize {
    backend::mul_add(x, y, acc)
}

/// `acc[i] += x[i]` over the common prefix, correctly rounded; returns its
/// length.
pub fn add(x: &[f32], acc: &mut [f32]) -> usize {
    route!(table::add => (x, acc))
}

/// Blends the common whole-frame prefix of two interleaved signals; returns its frame count.
///
/// Frame `k` uses `g = (first + k) / frames`, forming the integer numerator
/// before conversion to `f32`. Unequal samples use the fused operation
/// `outgoing.mul_add(1.0 - g, incoming * g)`; identical bits are copied exactly,
/// including `NaN` payloads and signed zero. Partial frames and the remaining
/// tail stay untouched. Gains are not clamped; a zero denominator follows IEEE division.
/// No allocation or sanitization occurs.
pub fn crossfade_linear(
    outgoing: &[f32],
    samples: &mut [f32],
    channels: NonZeroUsize,
    first: usize,
    frames: usize,
) -> usize {
    backend::crossfade_linear(outgoing, samples, channels, first, frames)
}

/// `samples[i] *= gains[i]`, correctly rounded without FMA or sanitization,
/// over the common prefix; returns its length and leaves the tail untouched.
#[inline(always)]
pub fn multiply_in_place(samples: &mut [f32], gains: &[f32]) -> usize {
    route!(table::multiply_in_place => (samples, gains))
}

/// Write `(first + i) / divisor`, forming the saturating integer numerator before f64 conversion.
/// Division is correctly rounded; the output length is returned.
pub fn ratio_ramp(output: &mut [f64], first: u64, divisor: std::num::NonZeroU64) -> usize {
    backend::ratio_ramp(output, first, divisor)
}

/// Round f64 values to f32 over the common prefix, leaving the output tail untouched.
pub fn narrow_f64(input: &[f64], output: &mut [f32]) -> usize {
    route!(table::narrow_f64 => (input, output))
}

/// `samples[i] = (samples[i] * (square[i] * square[i])) * gains[i]`, with ordered,
/// separately rounded multiplications over the common prefix; the tail is untouched.
pub fn multiply_squared_in_place(samples: &mut [f32], square: &[f32], gains: &[f32]) -> usize {
    backend::multiply_squared_in_place(samples, square, gains)
}

/// Computes `sin(input[i])` over the common prefix; returns its length,
/// leaving any output tail untouched.
pub fn sine_f64(input: &[f64], output: &mut [f64]) -> usize {
    route!(table::sine_f64 => (input, output))
}
