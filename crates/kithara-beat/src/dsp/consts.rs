use std::num::NonZeroUsize;

use kithara_dsp::spectrum::FftLen;

/// Analysis window, 46.4 ms.
pub(super) const FRAMES_FRAME: usize = 1024;

/// Hop, 11.61 ms: the detection-function resolution the papers fix.
pub(super) const FRAMES_HOP: usize = 256;

pub(super) const FRAMES_RATE: f32 = 22_050.0;

pub(super) const NOVELTY_FFT: FftLen = match FftLen::new(FRAMES_FRAME) {
    Ok(len) => len,
    Err(_) => unreachable!(),
};

/// Analysis stride, 23.2 ms: the rate where the difference is measured.
pub(super) const NOVELTY_STRIDE: usize = 2 * FRAMES_HOP;

pub(super) const TEMPO_BAND_HIGH_BPM: f32 = 185.0;
pub(super) const TEMPO_BAND_LOW_BPM: f32 = 48.0;
pub(super) const TEMPO_PRIOR_BPM: f32 = 120.0;
pub(super) const TEMPO_TOLERANCE_SECONDS: f32 = 0.025;

/// Periodicity window, 512 detection-function frames (5.94 s).
pub(super) const PERIOD_ACF_FRAME: usize = 512;

pub(super) const PERIOD_ACF_LEN: NonZeroUsize = match NonZeroUsize::new(PERIOD_ACF_FRAME) {
    Some(len) => len,
    None => unreachable!(),
};

/// One beat-period estimate every 128 frames (1.49 s), a 75% overlap.
pub(super) const PERIOD_ACF_STEP: usize = 128;

pub(super) const PERIOD_COMB_HARMONICS: usize = 4;
pub(super) const PERIOD_HYPOTHESES: usize = PERIOD_ACF_STEP;

pub(super) const COMB_PERIOD_INDEX: std::ops::RangeInclusive<usize> = (PERIOD_COMB_HARMONICS - 1)
    ..=((PERIOD_ACF_FRAME - (PERIOD_COMB_HARMONICS - 1)) / PERIOD_COMB_HARMONICS - 1);

/// Adaptive-threshold half window, 0.1 s of detection frames.
pub(super) const PERIOD_SMOOTH_HALF: usize = 8;

pub(super) const PERIOD_TRANSITION_SIGMA: f32 = 8.0;
pub(super) const PERIOD_TRANSITION_SUPPORT_SIGMAS: f32 = 4.0;
pub(super) const DECODE_DENSITY_SCALE: f32 = 0.005;
pub(super) const DECODE_EPSILON: f32 = 1e-6;
pub(super) const DECODE_OBSERVED_CEILING: f32 = 0.99;
pub(super) const DECODE_STATE_MARGIN: f32 = 3.0;
pub(super) const DECODE_SUPPORT: f32 = 4.0;
pub(super) const TRACKER_CONFIDENCE_BOUNDS: (f32, f32) = (0.001, 0.999);
