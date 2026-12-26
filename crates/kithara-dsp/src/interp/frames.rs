use num_traits::AsPrimitive;

use super::{InterpError, Interpolation};
use crate::stateful::{StatefulError, StatefulSample, channel_window_len, validate_fraction};

/// Interpolates the common channel prefix of two frames into `output` and
/// returns its length, leaving the output tail untouched.
///
/// A zero `fraction` copies the current frame bit for bit. Otherwise each
/// channel evaluates `(next - current).mul_add(fraction, current)` in `f64`
/// before rounding once to `f32`. The fraction is independent of any integer
/// source coordinate; samples and fractions are not sanitized.
#[inline]
pub fn interpolate_frame(
    current: &[f32],
    next: &[f32],
    fraction: f64,
    output: &mut [f32],
) -> usize {
    let channels = current.len().min(next.len()).min(output.len());
    if fraction == 0.0 {
        for (sample, &current) in output.iter_mut().take(channels).zip(current) {
            *sample = current;
        }
    } else {
        for ((&current, &next), sample) in current.iter().zip(next).zip(output.iter_mut()) {
            let current = f64::from(current);
            let next = f64::from(next);
            *sample = (next - current).mul_add(fraction, current).as_();
        }
    }
    channels
}

/// Writes ordered weighted sums of resolved frames into `output[..channels]`.
/// Offsets address the first channel of each frame in `samples`.
///
/// Each channel starts at `+0.0` and adds `f64(sample) * weight` in tap order,
/// without fusion or reassociation. Normalization and conversion belong to
/// the caller. No values are sanitized; the output tail stays untouched.
/// Zero channels is a no-op, regardless of the other slice shapes.
///
/// # Errors
/// [`InterpError::InvalidShape`] if nonzero channels lack output scratch,
/// offsets and weights are empty or unequal, or any frame extends outside
/// `samples` (including offset overflow). Refusal leaves all output untouched.
#[inline(never)]
pub fn weighted_frames(
    samples: &[f32],
    offsets: &[usize],
    weights: &[f64],
    channels: usize,
    output: &mut [f64],
) -> Result<(), InterpError> {
    if channels == 0 {
        return Ok(());
    }
    let output = output
        .get_mut(..channels)
        .ok_or(InterpError::InvalidShape)?;
    let width = channel_window_len(samples.len(), channels).ok_or(InterpError::InvalidShape)?;
    if offsets.is_empty() || offsets.len() != weights.len() {
        return Err(InterpError::InvalidShape);
    }
    for (samples, total) in samples.windows(width).zip(output) {
        let mut sum = 0.0;
        for (&offset, &weight) in offsets.iter().zip(weights) {
            let sample = samples.get(offset).ok_or(InterpError::InvalidShape)?;
            sum += f64::from(*sample) * weight;
        }
        *total = sum;
    }
    Ok(())
}

/// Writes weighted sums of `weights.len()` frames, `stride` apart from
/// `samples[0]`, into `output[..channels]`. Matches [`weighted_frames`]
/// order and errors for offsets `0, stride, 2 * stride, ...`.
///
/// # Errors
/// [`InterpError::InvalidShape`] if nonzero channels lack output scratch,
/// `weights` is empty, `channels` exceeds `stride`, or the frames extend
/// outside `samples`.
#[inline(never)]
pub fn weighted_run(
    samples: &[f32],
    weights: &[f64],
    stride: usize,
    channels: usize,
    output: &mut [f64],
) -> Result<(), InterpError> {
    if channels == 0 {
        return Ok(());
    }
    let output = output
        .get_mut(..channels)
        .ok_or(InterpError::InvalidShape)?;
    if channels > stride || weights.is_empty() {
        return Err(InterpError::InvalidShape);
    }
    let len = weights
        .len()
        .checked_sub(1)
        .and_then(|taps| taps.checked_mul(stride))
        .and_then(|start| start.checked_add(channels))
        .ok_or(InterpError::InvalidShape)?;
    let frames = samples.get(..len).ok_or(InterpError::InvalidShape)?;
    match (stride, channels) {
        (1, 1) => weighted_run_sums::<1>(frames, weights, output),
        (2, 2) => weighted_run_sums::<2>(frames, weights, output),
        (4, 4) => weighted_run_sums::<4>(frames, weights, output),
        _ => {
            for (channel, total) in output.iter_mut().enumerate() {
                let mut sum = 0.0;
                for (sample, &weight) in frames.iter().skip(channel).step_by(stride).zip(weights) {
                    sum += f64::from(*sample) * weight;
                }
                *total = sum;
            }
        }
    }
    Ok(())
}

fn weighted_run_sums<const CHANNELS: usize>(frames: &[f32], weights: &[f64], output: &mut [f64]) {
    let mut sums = [0.0_f64; CHANNELS];
    for (frame, &weight) in frames.as_chunks::<CHANNELS>().0.iter().zip(weights) {
        for (sum, &sample) in sums.iter_mut().zip(frame) {
            *sum += f64::from(sample) * weight;
        }
    }
    output.copy_from_slice(&sums);
}

/// Interpolate unpacked typed taps without an intermediate PCM store.
/// Integer coefficients use 56 fractional bits and retain 16 sample guard bits.
/// Exact coordinates return the current tap without arithmetic.
/// # Errors
/// Rejects invalid fractions or arithmetic outside the working domain.
pub fn interpolate_working<T: StatefulSample>(
    method: Interpolation,
    taps: [T::History; 4],
    fraction: f64,
) -> Result<T::History, StatefulError> {
    validate_fraction(fraction)?;
    let [_, current, next, _] = taps;
    if fraction == 0.0 {
        return Ok(current);
    }
    let x = fraction;
    let x2 = x * x;
    let weights = match method {
        Interpolation::Linear => return T::lerp(current, next, x).map_err(StatefulError::from),
        Interpolation::Quadratic => [0.5 * (x2 - x), 1.0 - x2, 0.5 * (x2 + x), 0.0],
        Interpolation::Hermite => {
            let x3 = x2 * x;
            [
                -0.5 * x + x2 - 0.5 * x3,
                1.0 - 2.5 * x2 + 1.5 * x3,
                0.5 * x + 2.0 * x2 - 1.5 * x3,
                -0.5 * x2 + 0.5 * x3,
            ]
        }
        Interpolation::Watte => [
            -0.5 * x + 0.5 * x2,
            1.0 - 0.5 * x - 0.5 * x2,
            1.5 * x - 0.5 * x2,
            -0.5 * x + 0.5 * x2,
        ],
    };
    let [g0, g1, g2, g3] = weights.map(T::coefficient);
    T::weighted_from(current, &taps, &[g0?, g1?, g2?, g3?]).map_err(StatefulError::from)
}
