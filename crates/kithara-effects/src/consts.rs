use core::num::NonZeroUsize;

use kithara_dsp::{
    filter::Coefficients,
    param::{DEFAULT_SMOOTH_SECONDS, MIN_SETTLE_RATIO, SmootherConfig},
};

pub(crate) const EQ_BLOCK_FRAMES: usize = 256;
/// Highest cutoff of the deck filter knob map as a share of sample rate.
/// Stays below Nyquist yet above every default cutoff from 44.1 kHz up.
pub(crate) const NYQUIST_SHARE: f64 = 0.45;

/// Frames of stack scratch per feedback-comb channel.
pub(crate) const COMB_CHUNK: usize = 256;
/// The -120 dBFS write floor used by the feedback-comb tail policy.
pub(crate) const COMB_FLOOR: f32 = 1e-6;

/// Seconds a delay time change crosses from the old read to the new one.
pub(crate) const DELAY_RAMP_SECONDS: f64 = 0.02;

pub(crate) const BAND_MAX_FREQ: f32 = 18000.0;
pub(crate) const BAND_MIN_FREQ: f32 = 60.0;

/// Centre frequency a band starts at before the caller places it.
pub(crate) const DEFAULT_FREQ: f32 = 1000.0;

pub(crate) const HIGH_SHELF_DISCRIMINANT: u8 = 2;
pub(crate) const LOG_FREQ_BASE: f32 = 10.0;
pub(crate) const Q_REFERENCE_BANDS: f32 = 10.0;
pub(crate) const Q_SCALE_FACTOR: f32 = 1.4;

/// Curve for a live limiter control. A 5 ms one-pole snaps onto its target
/// within the smallest share of its span.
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

/// Milliseconds per second: the release time arrives in ms, the coefficient
/// is computed in samples.
pub(crate) const MS_PER_SEC: f32 = 1000.0;

/// Channels the limiter node and the deck filter carry.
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

/// The rate the stereo EQ tests build their layouts at.
#[cfg(test)]
pub(crate) const TEST_RATE: core::num::NonZeroU32 =
    core::num::NonZeroU32::new(48_000).expect("a non-zero rate");

pub(crate) const REVERB_COMB_LENGTHS: [u32; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
pub(crate) const REVERB_DIFFUSER_LENGTHS: [u32; 4] = [31, 47, 73, 101];
pub(crate) const REVERB_COMBS: usize = REVERB_COMB_LENGTHS.len();
pub(crate) const REVERB_SCRATCH: usize = 128;
pub(crate) const REVERB_REFERENCE_RATE: f64 = 44_100.0;
pub(crate) const REVERB_STEREO_SPREAD: u32 = 13;
pub(crate) const REVERB_DIFFUSION: f32 = 0.5;
pub(crate) const REVERB_DAMPING_SCALE: f64 = 0.4;
pub(crate) const REVERB_TAIL_RT60_MULTIPLIER: f64 = 2.0;
pub(crate) const REVERB_TAIL_THRESHOLD: f64 = 1e-6;

/// Length of the crossfade a switch makes between its input and processed output.
pub(crate) const SWITCH_FADE_MS: u64 = 5;
/// Frames of silence a switched-off processor hears per drain call.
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
/// Glide of the graphic EQ preamp and band gains, like the other master
/// processors: a one-pole that snaps onto its target within the smallest
/// share of its span.
pub(crate) const GRAPHIC_EQ_SMOOTHING: SmootherConfig = SmootherConfig {
    smooth_seconds: DEFAULT_SMOOTH_SECONDS,
    settle_ratio: MIN_SETTLE_RATIO,
};
/// Frames between two retunes of a gliding graphic EQ band.
pub(crate) const GRAPHIC_EQ_RETUNE_FRAMES: usize = 16;
/// Q of the octave-spaced graphic EQ peaks: about one octave wide.
pub(crate) const GRAPHIC_EQ_PEAK_Q: f32 = core::f32::consts::SQRT_2;
/// A biquad section that passes its input unchanged.
pub(crate) const BIQUAD_IDENTITY: Coefficients<f64> = Coefficients {
    a1: 0.0,
    a2: 0.0,
    b0: 1.0,
    b1: 0.0,
    b2: 0.0,
};
/// Distance of an `f64` biquad design from the stability edge that rounding
/// its coefficients to `f32` cannot cross: 2^-21, more than the five times
/// 2^-24 that the rounded stability check can lose.
pub(crate) const BIQUAD_ROUNDING_MARGIN: f64 = 1.0 / 2_097_152.0;

/// Largest share of a design's DC or Nyquist gain that rounding its
/// coefficients to `f32` may move. The sums of the coefficients set these
/// gains, and a design whose sums cancel in `f32` loses the gain it states.
pub(crate) const BIQUAD_RESPONSE_MARGIN: f64 = 1.0 / 32.0;

/// Maximum frames per chorus processing span and stack LFO scratch size.
pub(crate) const CHORUS_CHUNK_FRAMES: usize = 128;

/// All-pass stages per phaser channel.
pub(crate) const PHASER_STAGES: usize = 6;
/// Octaves the phaser sweeps either side of its center at full depth.
pub(crate) const PHASER_OCTAVES: f64 = 2.0;
/// LFO phase lead of the right phaser channel, in turns.
pub(crate) const PHASER_STEREO_TURNS: f64 = 0.25;

/// Fixed 12 dB per octave rumble cutoff of the sub-mono processor, in hertz.
pub(crate) const SUB_MONO_LOW_CUT_HZ: f64 = 25.0;
/// Gain from a stereo sum or difference to its mid or side plane.
pub(crate) const SUB_MONO_MID_SIDE: f32 = 0.5;
/// Glide for a sub-mono crossover change. Uses the shared one-pole at its
/// default time and finest settle step to prevent end steps.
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

/// Factor by which the saturator curve runs above the base rate.
pub(crate) const SATURATOR_OVERSAMPLING: usize = 8;
/// Gain that restores the level of a zero-stuffed oversampled plane.
pub(crate) const SATURATOR_OVERSAMPLING_GAIN: f32 = 8.0;
/// Base frames per saturator span.
pub(crate) const SATURATOR_CHUNK_FRAMES: usize = 64;
/// Oversampled frames per saturator span, the length of its stack scratch.
pub(crate) const SATURATOR_OVERSAMPLED_FRAMES: usize =
    SATURATOR_CHUNK_FRAMES * SATURATOR_OVERSAMPLING;
/// Level raise into the saturator curve at full Drive: 12 dB, `10^(12/20)`.
/// Drive `d` raises the level by this to the power `d`.
pub(crate) const SATURATOR_DRIVE_GAIN: f64 = 3.981_071_705_534_972_2;
/// Time constant of the input and shaped power averages that match loudness.
pub(crate) const SATURATOR_MATCH_SECONDS: f64 = 0.3;
/// Power added to every frame before both averages. Keeps matching gain finite
/// through silence at roughly -100 dBFS (eight oversampled stereo samples).
pub(crate) const SATURATOR_POWER_FLOOR: f32 = 1e-9;
/// Averaged power where level matching settles back onto the floor.
/// Post-silence sound then matches like a fresh saturator.
pub(crate) const SATURATOR_SETTLED_POWER: f32 = 2.0 * SATURATOR_POWER_FLOOR;
/// Largest input magnitude the saturator takes, +60 dBFS; louder samples are
/// clamped so oversampled planes and power averages stay finite.
pub(crate) const SATURATOR_INPUT_LIMIT: f32 = 1024.0;
/// Glide of a saturator Drive change: the shared one-pole at its default
/// time, settling at the finest step.
pub(crate) const SATURATOR_SMOOTHING: SmootherConfig = SmootherConfig {
    smooth_seconds: DEFAULT_SMOOTH_SECONDS,
    settle_ratio: MIN_SETTLE_RATIO,
};
/// Saturator fade length between input and shaped output. Opens when Drive
/// leaves zero and closes when a glide to zero settles.
/// Its last step before the input stays under -100 dB at 44.1 kHz and above.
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
