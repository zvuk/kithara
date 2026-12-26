use kithara_test_macros as kithara;

use crate::{assets, fixtures::samples};

/// Prepared build-time PCM input for limiter peak.
#[kithara::fixture]
#[must_use]
pub fn limiter_peak() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_peak())
}

/// Prepared build-time PCM input for limiter negative.
#[kithara::fixture]
#[must_use]
pub fn limiter_negative() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_negative())
}

/// Prepared build-time PCM input for limiter right.
#[kithara::fixture]
#[must_use]
pub fn limiter_right() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_right())
}

/// Prepared build-time PCM input for limiter left.
#[kithara::fixture]
#[must_use]
pub fn limiter_left() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_left())
}

/// Prepared build-time PCM input for limiter quiet.
#[kithara::fixture]
#[must_use]
pub fn limiter_quiet() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_quiet())
}

/// Prepared build-time PCM input for limiter two.
#[kithara::fixture]
#[must_use]
pub fn limiter_two() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_two())
}

/// Prepared build-time PCM input for limiter attack.
#[kithara::fixture]
#[must_use]
pub fn limiter_attack() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_attack())
}

/// Prepared build-time PCM input for limiter half.
#[kithara::fixture]
#[must_use]
pub fn limiter_half() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_half())
}

/// Prepared build-time PCM input for limiter spike.
#[kithara::fixture]
#[must_use]
pub fn limiter_spike() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_spike())
}

/// A half-scale sine wave that stays below the limiter ceiling at and between samples.
#[kithara::fixture]
#[must_use]
pub fn limiter_smooth() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_smooth())
}

/// A sine wave at twice full scale overloads the limiter with a stable true peak.
/// A step would make the peak depend on the reconstruction kernel.
#[kithara::fixture]
#[must_use]
pub fn limiter_sine() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_sine())
}

/// A sine wave at one quarter of the sample rate starts at 45 degrees.
/// Each sample has magnitude `1/sqrt(2)`. The waveform reaches full scale between samples.
#[kithara::fixture]
#[must_use]
pub fn limiter_intersample() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_intersample())
}

/// Prepared build-time PCM input for limiter silence.
#[kithara::fixture]
#[must_use]
pub fn limiter_silence() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_silence())
}

/// Prepared build-time PCM input for limiter recovery.
#[kithara::fixture]
#[must_use]
pub fn limiter_recovery() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_recovery())
}

/// Prepared build-time PCM input for limiter negative infinity.
#[kithara::fixture]
#[must_use]
pub fn limiter_negative_infinity() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_negative_infinity())
}

/// Prepared build-time PCM input for limiter infinity.
#[kithara::fixture]
#[must_use]
pub fn limiter_infinity() -> Vec<f32> {
    samples(&assets::unit_pcm_limiter_infinity())
}
