use core::num::NonZeroUsize;

use kithara_dsp::param::{DEFAULT_SMOOTH_SECONDS, MIN_SETTLE_RATIO, SmootherConfig};

pub(crate) const EQ_BLOCK_FRAMES: usize = 256;
/// Highest cutoff of the deck filter knob map as a share of sample rate.
/// Stays below Nyquist yet above every default cutoff from 44.1 kHz up.
pub(crate) const NYQUIST_SHARE: f64 = 0.45;

pub(crate) const COMB_CHUNK: usize = 256;
/// The -120 dBFS write floor used by the feedback-comb tail policy.
pub(crate) const COMB_FLOOR: f32 = 1e-6;

pub(crate) const DELAY_RAMP_SECONDS: f64 = 0.02;

/// Analysis length of one spectral delay window.
pub(crate) const SPECTRAL_DEFAULT_FFT_LEN: usize = 2_048;
/// Lowest frequency of the spectral delay tilt line, in hertz.
pub(crate) const SPECTRAL_LOG_HZ_MIN: f64 = 40.0;
/// Highest frequency of the spectral delay tilt line, in hertz.
pub(crate) const SPECTRAL_LOG_HZ_MAX: f64 = 16_000.0;
/// The -120 dBFS level that ends the spectral delay repeat count.
pub(crate) const SPECTRAL_TAIL_FLOOR: f64 = 1e-6;

pub(crate) const BAND_MAX_FREQ: f32 = 18000.0;
pub(crate) const BAND_MIN_FREQ: f32 = 60.0;

pub(crate) const DEFAULT_FREQ: f32 = 1000.0;

pub(crate) const HIGH_SHELF_DISCRIMINANT: u8 = 2;
pub(crate) const LOG_FREQ_BASE: f32 = 10.0;
pub(crate) const Q_REFERENCE_BANDS: f32 = 10.0;
pub(crate) const Q_SCALE_FACTOR: f32 = 1.4;

pub(crate) const LIMITER_TRANSITION: SmootherConfig = SmootherConfig {
    smooth_seconds: 0.005,
    settle_ratio: MIN_SETTLE_RATIO,
};

pub(crate) const DEFAULT_EQ_SMOOTHING: SmootherConfig = SmootherConfig {
    smooth_seconds: 0.01,
    settle_ratio: MIN_SETTLE_RATIO,
};

pub(crate) const DB_DIVISOR: f32 = 20.0;
pub(crate) const DB_LOG_BASE: f32 = 10.0;

pub(crate) const MS_PER_SEC: f32 = 1000.0;

pub(crate) const STEREO: NonZeroUsize = NonZeroUsize::new(2).expect("invariant: 2 is non-zero");

#[cfg(test)]
pub(crate) const CEILING: f32 = 0.98;

/// How far a reconstructed level can sit from the ceiling. The detector's kernel is
/// shorter than a full reconstruction, and on the fixtures here the two disagree by
/// about two parts in ten thousand.
#[cfg(test)]
pub(crate) const DETECTOR_RESOLUTION: f32 = 1e-3;

/// How far above its samples a step out of silence reconstructs. Full-level
/// starts carry that overshoot, so the limiter must duck. These fixtures
/// start that way and land one overshoot below the ceiling.
#[cfg(test)]
pub(crate) const STEP_OVERSHOOT: f32 = 1.1351;

#[cfg(test)]
pub(crate) const MILLISECOND_RATE: core::num::NonZeroU32 =
    core::num::NonZeroU32::new(1_000).expect("invariant: non-zero test rate");

#[cfg(test)]
pub(crate) const TEST_RATE: core::num::NonZeroU32 =
    core::num::NonZeroU32::new(48_000).expect("invariant: non-zero test rate");

pub(crate) const REVERB_COMB_LENGTHS: [u32; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
pub(crate) const REVERB_DIFFUSER_LENGTHS: [u32; 4] = [31, 47, 73, 101];
pub(crate) const REVERB_COMBS: usize = REVERB_COMB_LENGTHS.len();
pub(crate) const REVERB_SCRATCH: usize = 128;
pub(crate) const REVERB_REFERENCE_RATE: f64 = 44_100.0;
pub(crate) const REVERB_STEREO_SPREAD: u32 = 13;
pub(crate) const REVERB_DIFFUSION: f32 = 0.5;
pub(crate) const REVERB_DAMPING_SCALE: f64 = 0.4;
pub(crate) const REVERB_RT60_DECADES: f64 = 3.0;
pub(crate) const REVERB_TAIL_RT60_MULTIPLIER: f64 = 2.0;
pub(crate) const REVERB_TAIL_THRESHOLD: f64 = 1e-6;

pub(crate) const SWITCH_FADE_MS: u64 = 5;
pub(crate) const SWITCH_CHUNK_FRAMES: usize = 256;

/// Number of graphic EQ bands.
pub(crate) const GRAPHIC_EQ_BANDS: usize = 10;
/// Centres of the graphic EQ bands in ascending order, in hertz: a low shelf,
/// eight peaks one octave apart and a high shelf.
pub(crate) const GRAPHIC_EQ_CENTRES: [f32; GRAPHIC_EQ_BANDS] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];
/// Largest cut or boost of the graphic EQ preamp and band gains, in dB.
pub(crate) const GRAPHIC_EQ_RANGE_DB: f64 = 12.0;
/// Q of the octave-spaced graphic EQ peaks: about one octave wide.
pub(crate) const GRAPHIC_EQ_PEAK_Q: f32 = core::f32::consts::SQRT_2;

pub(crate) const TONE_BANDS: usize = 3;
pub(crate) const TONE_LOW_HZ: f32 = 100.0;
pub(crate) const TONE_MID_HZ: f32 = 1_000.0;
pub(crate) const TONE_HIGH_HZ: f32 = 8_000.0;
pub(crate) const TONE_RANGE_DB: f64 = 6.0;

/// Each of the two poles of a master EQ glide. It snaps onto its target within
/// the smallest share of its span, like the other master processors.
pub(crate) const EQ_GAIN_SMOOTHING: SmootherConfig = SmootherConfig {
    smooth_seconds: DEFAULT_SMOOTH_SECONDS,
    settle_ratio: MIN_SETTLE_RATIO,
};

/// Span of a master EQ band gain, in dB. Sets how close to its value a glide
/// ends, so that the last step stays below 0.001 dB.
pub(crate) const EQ_BAND_SPAN_DB: f64 = 1.0;

pub(crate) const CHORUS_CHUNK_FRAMES: usize = 128;

pub(crate) const PHASER_STAGES: usize = 6;
pub(crate) const PHASER_OCTAVES: f64 = 2.0;
pub(crate) const PHASER_STEREO_TURNS: f64 = 0.25;

pub(crate) const SUB_MONO_LOW_CUT_HZ: f64 = 25.0;
pub(crate) const SUB_MONO_MID_SIDE: f32 = 0.5;
pub(crate) const SUB_MONO_SMOOTHING: SmootherConfig = SmootherConfig {
    smooth_seconds: DEFAULT_SMOOTH_SECONDS,
    settle_ratio: MIN_SETTLE_RATIO,
};

pub(crate) const GLUE_MAX_REDUCTION_DB: f64 = 6.0;
pub(crate) const GLUE_ATTACK_SECONDS: f64 = 0.030;
pub(crate) const GLUE_ATTACK_POLE_FACTOR: f64 = 2.146_193_220_620_583;
pub(crate) const GLUE_RELEASE_SECONDS: f64 = 0.250;
pub(crate) const GLUE_MAKEUP_SECONDS: f64 = 1.0;
pub(crate) const GLUE_KNEE_DB: f64 = 6.0;
pub(crate) const GLUE_SETTLED_DB: f64 = 0.01;
pub(crate) const GLUE_FLUSH_DB: f64 = 1e-12;

pub(crate) const SATURATOR_OVERSAMPLING: usize = 8;
pub(crate) const SATURATOR_OVERSAMPLING_GAIN: f32 = 8.0;
pub(crate) const SATURATOR_CHUNK_FRAMES: usize = 64;
pub(crate) const SATURATOR_OVERSAMPLED_FRAMES: usize =
    SATURATOR_CHUNK_FRAMES * SATURATOR_OVERSAMPLING;
/// Level raise into the saturator curve at full Drive: 12 dB, `10^(12/20)`.
/// Drive `d` raises the level by this to the power `d`.
pub(crate) const SATURATOR_DRIVE_GAIN: f64 = 3.981_071_705_534_972_2;
pub(crate) const SATURATOR_MATCH_SECONDS: f64 = 0.3;
/// Power added to every frame before both averages. Keeps matching gain finite
/// through silence at roughly -100 dBFS (eight oversampled stereo samples).
pub(crate) const SATURATOR_POWER_FLOOR: f32 = 1e-9;
pub(crate) const SATURATOR_SETTLED_POWER: f32 = 2.0 * SATURATOR_POWER_FLOOR;
/// Largest input magnitude the saturator takes, +60 dBFS; louder samples are
/// clamped so oversampled planes and power averages stay finite.
pub(crate) const SATURATOR_INPUT_LIMIT: f32 = 1024.0;
pub(crate) const SATURATOR_SMOOTHING: SmootherConfig = SmootherConfig {
    smooth_seconds: DEFAULT_SMOOTH_SECONDS,
    settle_ratio: MIN_SETTLE_RATIO,
};
pub(crate) const SATURATOR_FADE_SECONDS: f64 = 0.02;
/// Twelfth-order elliptic low-pass at 8x base rate as `[b0, b1, b2, a1, a2]`.
/// Spread gain gives 0.05 dB ripple to 0.43 and -110 dB from 0.55 of rate.
/// The corner scales with the rate, so one set serves every rate.
pub(crate) const SATURATOR_LOW_PASS: [[f64; 5]; 6] = [
    [
        0.14206936164525222,
        0.06517486380329553,
        0.1420693616452522,
        -1.7938320956424354,
        0.8075300912460315,
    ],
    [
        0.14206936164525222,
        -0.18960056383103727,
        0.1420693616452522,
        -1.8055871916737527,
        0.8395440509897725,
    ],
    [
        0.14206936164525222,
        -0.23777626296595097,
        0.14206936164525225,
        -1.8230380883271078,
        0.8858147709259413,
    ],
    [
        0.14206936164525222,
        -0.25224595693150725,
        0.14206936164525222,
        -1.8405262736714731,
        0.9290093698239679,
    ],
    [
        0.14206936164525222,
        -0.2577753877807001,
        0.1420693616452522,
        -1.8565976778618956,
        0.9626083916751602,
    ],
    [
        0.14206936164525222,
        -0.259804748112205,
        0.14206936164525222,
        -1.8733947106791387,
        0.9884222251017979,
    ],
];

pub(crate) const HISTORY_FRACTION_BITS: i32 = 16;
pub(crate) const DELAY_RESIDUAL_UNITS: f64 = 64.0;
pub(crate) const PHASER_RESIDUAL_UNITS: f64 = 32_768.0;
pub(crate) const PHASER_TAIL_FLOOR: f64 = 1e-6;
pub(crate) const SECTION_TAIL_FLOOR: f64 = 1e-9;
pub(crate) const SECTION_RESIDUAL_UNITS: f64 = 16_384.0;
pub(crate) const SECTION_GAIN_LIMIT: f64 = 8.0;
pub(crate) const SECTION_QUIET_FRAMES: u8 = 2;
pub(crate) const SWITCH_INPUTS: usize = 5;
pub(crate) const NYQUIST_RATIO: f64 = 0.5;
pub(crate) const EQ_QUARTER_DB_SCALE: f64 = std::f64::consts::LN_10 / 80.0;
pub(crate) const SECTION_INTEGRATORS: usize = 2;
pub(crate) const SECTION_COEFFICIENTS: usize = 3;
pub(crate) const SECTION_MIX_TERMS: usize = 4;
pub(crate) const SECTION_STATE_GAIN: f64 = 2.0;
pub(crate) const CHORUS_TAP_MARGIN: usize = 2;
pub(crate) const WORKING_STATE_LIMIT: u128 = 1_u128 << 88;
pub(crate) const SATURATOR_SILENT_PEAK: f64 = 1e-9;
pub(crate) const SATURATOR_SECTIONS: usize = SATURATOR_LOW_PASS.len();
pub(crate) const SPECTRAL_SYNTHESIS_SCALE: f64 = 1.5;
pub(crate) const SPECTRAL_MAX_ODD_RADIX: usize = 15;
pub(crate) const LIMITER_DETECTOR_CHANNELS: usize = 8;
pub(crate) const LIMITER_DETECTOR_HALF_WIDTH: usize = 8;
pub(crate) const LIMITER_DETECTOR_PHASES: usize = 8;
pub(crate) const LIMITER_DETECTOR_TAPS: usize = 2 * LIMITER_DETECTOR_HALF_WIDTH + 1;
pub(crate) const LIMITER_UNITY_EPSILON: f64 = 1e-9;
pub(crate) const LIMITER_DEQUE_ENTRY_BYTES: usize = size_of::<u64>() + size_of::<f64>();
pub(crate) const ISOLATOR_CROSSOVER_STAGES: usize = 2;
pub(crate) const ISOLATOR_ALLPASS_GAIN: f64 = -2.0;
