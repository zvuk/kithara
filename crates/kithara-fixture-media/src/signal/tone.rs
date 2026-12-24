use std::f64::consts::TAU;

use num_traits::ToPrimitive;

use crate::consts;

/// Energy of `samples` at `freq_hz`, by the Goertzel algorithm.
///
/// A test that needs to know which generated tone it is hearing compares the
/// magnitudes of the candidate frequencies instead of running a full transform.
#[must_use]
pub fn goertzel_magnitude(samples: &[f32], freq_hz: f64, sample_rate: u32) -> f64 {
    let omega = TAU * freq_hz / f64::from(sample_rate);
    let coeff = 2.0 * omega.cos();
    let mut previous = 0.0f64;
    let mut before_previous = 0.0f64;
    for sample in samples {
        let current = coeff * previous - before_previous + f64::from(*sample);
        before_previous = previous;
        previous = current;
    }
    let real = previous - before_previous * omega.cos();
    let imag = before_previous * omega.sin();
    real.hypot(imag)
}

/// Planar stereo PCM that sums four sine tones.
///
/// Frame `n` is evaluated at `t = n / sample_rate`. The left sample is
/// `0.12` times the sum of sines at 80 Hz, 440 Hz, 3000 Hz and 10000 Hz.
/// The right sample is the left sample scaled by `-0.75`.
///
/// # Panics
///
/// Panics when a frame index is at least `2^32`, or when a computed sample
/// does not fit in `f32`.
#[must_use]
pub fn multitone(length: usize, sample_rate: u32) -> [Vec<f32>; 2] {
    let [low, mid, high, top] = consts::MULTITONE_TONES_HZ;
    let left: Vec<f32> = (0..length)
        .map(|frame| {
            let index = u32::try_from(frame).expect("invariant: a fixture is under 2^32 frames");
            let t = f64::from(index) / f64::from(sample_rate);
            (consts::MULTITONE_TONE_GAIN
                * ((TAU * low * t).sin()
                    + (TAU * mid * t).sin()
                    + (TAU * high * t).sin()
                    + (TAU * top * t).sin()))
            .to_f32()
            .expect("invariant: a bounded multitone sample fits f32")
        })
        .collect();
    let right: Vec<f32> = left
        .iter()
        .map(|sample| -consts::MULTITONE_RIGHT_SHARE * *sample)
        .collect();
    [left, right]
}
