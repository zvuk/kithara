#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const RESUME_TESTS_CHUNK_FRAMES: u64 = 128;

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const RESUME_TESTS_EXTENT: u64 = 4 * RESUME_TESTS_CHUNK_FRAMES;

pub(crate) const VERSION: u32 = 1;

/// Reconstruction geometry for local power and true peak.
pub(crate) const LOCAL_OVERSAMPLE: u32 = 4;
pub(crate) const LOCAL_TAPS: usize = 64;
pub(crate) const LOCAL_CENTER: usize = 31;
pub(crate) const LOCAL_LOOKAHEAD: usize = LOCAL_TAPS - LOCAL_CENTER - 1;
/// The local method identifies the artifact in the pass fingerprint.
pub(crate) const LOCAL_METHOD: &str = "local:unweighted:kaiser64:tp4:500ms:reflect:v1";
pub(crate) const LOCAL_PROFILE: &str = "sinc-kaiser-64:factor1:beta9:reflect:tp4:v1";
/// Largest consecutive integer that `f64` can represent exactly.
pub(crate) const LOCAL_MAX_EXACT: u64 = 1 << 53;
/// Largest native source frame count whose 4x clock stays exact in `f64`.
#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
pub(crate) const LOCAL_MAX_SOURCE_FRAMES: u64 = 1 << 51;
/// Relative error permitted at the peak and power bounds.
pub(crate) const LOCAL_POWER_SLACK: f64 = 1e-12;
/// Two one-byte bounds and two `f64` values.
pub(crate) const LOCAL_BLOCK_WIRE_MIN: usize = 18;

/// Broadband level a frame must exceed to count as active sound.
#[cfg(any(feature = "analysis-energy", feature = "analysis-loudness"))]
pub(crate) const ACTIVE_THRESHOLD_DBFS: f32 = -48.0;

/// Broadband plus the most bands an energy layout measures.
pub(crate) const ENERGY_CHANNELS: usize = 6;

pub(crate) const JSON_VERSION: u32 = 1;
pub(crate) const MAX_ENERGY_FRAMES: usize = 1 << 19;
pub(crate) const JSON_ENERGY_PLANES: usize = 5;
pub(crate) const JSON_WAVE_PLANES: usize = 8;
pub(crate) const BASE64_BLOCK: usize = 3;

/// Hard ceiling checked before allocating any inflated analysis body.
pub(crate) const MAX_DECODED_ANALYSIS_BYTES: usize = 16 * 1024 * 1024;

#[cfg(test)]
pub(crate) const V2_FIXTURE: &[u8] = &[
    0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5e, 0x40, // 120 BPM
    0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, // frame 0
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x3f, // observed, confidence 1
    0x22, 0x56, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // frame 22_050
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // frame 0
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x3f, // observed, confidence 1
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, // start 0
    0x44, 0xac, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // end 44_100
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xf0, 0x3f, // ratio 1
];

pub(crate) const SECONDS_PER_MINUTE: f64 = 60.0;
pub(crate) const NANOS_PER_SECOND: f64 = 1e9;
pub(crate) const NANOS_PER_SECOND_U128: u128 = 1_000_000_000;

/// One frame of the 50 fps beat detector.
pub(crate) const DETECTOR_FRAME_SECONDS: f64 = 0.02;

/// How far a marker can sit from the detector-frame phase of its run and
/// still count as on the grid.
pub(crate) const DETECTOR_FRAME_TOLERANCE_SECONDS: f64 = 0.0002;

/// How far a beat can sit from a steady tempo and still be read as that tempo:
/// two frames of the 50 fps detector.
pub(crate) const STEADY_TOLERANCE_SECONDS: f64 = 0.04;

/// Maximum accumulated drift over a measured 32-beat window, in seconds.
pub(crate) const STEADY_WINDOW_DRIFT_SECONDS: f64 = 0.010;

/// Spacing between measured phase-drift windows in beat intervals.
pub(crate) const DRIFT_STEP_BEATS: usize = 16;

/// Width of a measured phase-drift window in beat intervals.
pub(crate) const DRIFT_WINDOW_BEATS: usize = 32;

/// Smallest number of consecutive observed inliers forming a clean span.
pub(crate) const MIN_CLEAN_SPAN_BEATS: usize = 2;

/// The shortest run of beats that states a tempo of its own.
pub(crate) const MIN_STEADY_BEATS: usize = 16;

/// Measured edge window length (in ordinals) checked before bounded intro/outro extrapolation.
pub(crate) const EXTRAPOLATION_EDGE_WINDOW_BEATS: i64 = 32;
/// Minimum strict measured inliers required inside [`EXTRAPOLATION_EDGE_WINDOW_BEATS`].
pub(crate) const EXTRAPOLATION_MIN_INLIERS: usize = 24;
/// Maximum extrapolated ordinal spans per track (intro prefix and/or outro suffix).
pub(crate) const EXTRAPOLATION_MAX_RANGES: usize = 2;
/// Maximum interior inferred seam ordinals recorded per track.
pub(crate) const EXTRAPOLATION_MAX_INFERRED_SEAMS: usize = 4_096;
/// Maximum intro/outro extrapolation horizon in quarter-note beats (8 bars of 4/4).
pub(crate) const EXTRAPOLATION_MAX_HORIZON_BEATS: i64 = 32;
/// Maximum accumulated period uncertainty allowed across the extrapolated horizon.
pub(crate) const EXTRAPOLATION_MAX_ACCUMULATED_ERROR_SECONDS: f64 = STEADY_TOLERANCE_SECONDS;
/// Maximum unplaced measured marks beyond the stretch anchor before suppressing extrapolation.
pub(crate) const EXTRAPOLATION_MAX_CONFLICTING_MARKS: usize = 8;
/// Maximum snapped but non-strictly-steady edge beats tolerated before halting extrapolation.
pub(crate) const EXTRAPOLATION_MAX_EDGE_DRIFT_BEATS: i64 = 4;

/// Section TLV identifier for serialized beat extrapolation evidence.
pub(crate) const BEAT_EVIDENCE_TLV: u8 = 9;
/// Version byte for the v3 TLV 0x09 payload carrying flags for optional sections.
pub(crate) const BEAT_EVIDENCE_VERSION_V3: u8 = 0xe3;
/// TLV 0x09 flag bit for extrapolated ordinal ranges.
pub(crate) const BEAT_EVIDENCE_FLAG_EXTRAPOLATED: u8 = 1 << 0;
/// TLV 0x09 flag bit for immutable percussion observations.
pub(crate) const BEAT_EVIDENCE_FLAG_OBSERVATIONS: u8 = 1 << 1;
/// TLV 0x09 flag bit for derived period witness summary.
pub(crate) const BEAT_EVIDENCE_FLAG_PERIOD_WITNESS: u8 = 1 << 2;
/// TLV 0x09 flag bit for the ordinal of the first beat of the stretch that
/// states the grid tempo.
pub(crate) const BEAT_EVIDENCE_FLAG_ANCHOR: u8 = 1 << 3;
/// TLV 0x09 flag bit for interior inferred seam ordinals.
pub(crate) const BEAT_EVIDENCE_FLAG_INFERRED_SEAMS: u8 = 1 << 4;
/// Allowed TLV 0x09 flag mask.
pub(crate) const BEAT_EVIDENCE_ALLOWED_FLAGS: u8 = BEAT_EVIDENCE_FLAG_EXTRAPOLATED
    | BEAT_EVIDENCE_FLAG_OBSERVATIONS
    | BEAT_EVIDENCE_FLAG_PERIOD_WITNESS
    | BEAT_EVIDENCE_FLAG_ANCHOR
    | BEAT_EVIDENCE_FLAG_INFERRED_SEAMS;
/// Bitmask of beat-related TLV sections sharing the beat fingerprint tag.
pub(crate) const BEAT_TAG_MASK: u16 = (1 << 1) | (1 << 7) | (1 << BEAT_EVIDENCE_TLV);

/// Voice bitmask for kick inside serialized percussion events.
pub(crate) const PERCUSSION_VOICE_KICK: u8 = 1 << 0;
/// Voice bitmask for snare/clap inside serialized percussion events.
pub(crate) const PERCUSSION_VOICE_SNARE: u8 = 1 << 1;
/// Voice bitmask for bar-level harmonic/energy accent inside serialized percussion events.
pub(crate) const PERCUSSION_VOICE_ACCENT: u8 = 1 << 2;
/// Allowed voice bitmask for serialized percussion events.
pub(crate) const PERCUSSION_VOICE_MASK: u8 =
    PERCUSSION_VOICE_KICK | PERCUSSION_VOICE_SNARE | PERCUSSION_VOICE_ACCENT;

#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
mod percussion {
    pub(crate) const PERCUSSION_MIN_SAMPLE_RATE: u32 = 16_000;
    pub(crate) const PERCUSSION_AMP_SLOTS: usize = 14;
    pub(crate) const PERCUSSION_FLUX_SLOTS: usize = 7;
    pub(crate) const PERCUSSION_FLUX_HALO: usize = 24;
    pub(crate) const PERCUSSION_MAX_FLUX_LEN: usize = 2 * PERCUSSION_FLUX_HALO + 1;
    pub(crate) const PERCUSSION_FFT_HOP_DIVISOR: usize = 8;

    pub(crate) const fn percussion_fft_len(rate: u32) -> Option<usize> {
        if rate < PERCUSSION_MIN_SAMPLE_RATE {
            None
        } else if rate <= 26_000 {
            Some(1_024)
        } else if rate <= 52_000 {
            Some(2_048)
        } else if rate <= 104_000 {
            Some(4_096)
        } else {
            Some(8_192)
        }
    }
}

#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
pub(crate) use percussion::*;

pub(crate) const PERCUSSION_MAX_EVENTS: usize = 65_536;
/// Amplitude dB quantization mapping (`1..=u16::MAX` across `[-96 dB ..= +12 dB]`).
pub(crate) const PERCUSSION_MIN_DB: f64 = -96.0;
pub(crate) const PERCUSSION_DB_SPAN: f64 = 108.0;
pub(crate) const PERCUSSION_RAW_MAX: f64 = 65_534.0;
pub(crate) const DB_AMPLITUDE_DIVISOR: f64 = 20.0;

/// Minimum beats required per musical bar.
pub(crate) const MIN_BEATS_PER_BAR: i64 = 2;
/// Search radius around nominal beat period during NN tempo-line fitting.
pub(crate) const FIT_PERIOD_SEARCH_RATIO: f64 = 0.04;
/// Search radius around nominal beat period for the percussion clock witness.
pub(crate) const PERIOD_WITNESS_SEARCH_RATIO: f64 = 0.01;
/// Harmonics evaluated by the percussion clock witness (quarter through sextuplet).
pub(crate) const PERIOD_WITNESS_HARMONICS: [u8; 5] = [1, 2, 3, 4, 6];
/// Minimum mean resultant coherence required on full span and each separated window.
pub(crate) const PERIOD_WITNESS_MIN_COHERENCE: f64 = 0.80;
/// Maximum within-window dispersion and between-window phase spread in seconds.
pub(crate) const PERIOD_WITNESS_MAX_SPREAD_SECONDS: f64 = 0.010;
/// Minimum quarter-note window length for separated clock-witness windows.
pub(crate) const PERIOD_WITNESS_MIN_WINDOW_BEATS: usize = 16;
/// Maximum quarter-note window length for separated clock-witness windows.
pub(crate) const PERIOD_WITNESS_MAX_WINDOW_BEATS: usize = 32;
/// Number of disjoint separated windows required by the clock witness.
pub(crate) const PERIOD_WITNESS_WINDOWS: usize = 3;
/// Minimum valid beat period (seconds) accepted by `PeriodWitness`.
pub(crate) const PERIOD_WITNESS_MIN_PERIOD_SECONDS: f64 = 0.1;
/// Maximum valid beat period (seconds) accepted by `PeriodWitness`.
pub(crate) const PERIOD_WITNESS_MAX_PERIOD_SECONDS: f64 = 5.0;
/// Minimum coarse grid steps across the `+/-1%` period search interval.
pub(crate) const PERIOD_WITNESS_COARSE_STEPS: usize = 160;
/// Golden-section refinement iterations around coarse peaks.
pub(crate) const PERIOD_WITNESS_REFINE_ITERS: usize = 18;
/// Relative linear amplitude threshold against window p75 to suppress ghost notes.
pub(crate) const PERIOD_WITNESS_GHOST_RATIO: f64 = 0.25;
/// Minimum fraction of a window's quarters that must carry supported percussion hits.
pub(crate) const PERIOD_WITNESS_MIN_QUARTER_DIVISOR: usize = 4;
/// Minimum distinct supported quarters per clock-witness window.
pub(crate) const PERIOD_WITNESS_MIN_WINDOW_QUARTERS: usize = 4;
/// Maximum measured marker span (seconds) reprojected during archive witness validation.
pub(crate) const ARCHIVE_WITNESS_MAX_SPAN_SECONDS: f64 = 7_200.0;
/// Maximum measured markers reprojected during archive witness validation.
pub(crate) const ARCHIVE_WITNESS_MAX_MARKERS: usize = 16_384;
/// Maximum cumulative fitter marker evaluations allowed during archive witness validation.
pub(crate) const ARCHIVE_WITNESS_MAX_FIT_EVALS: usize = 64_000_000;
/// Maximum cumulative percussion onset evaluations allowed during archive witness validation.
pub(crate) const ARCHIVE_WITNESS_MAX_WITNESS_EVALS: usize = 64_000_000;
/// Four quarter beats in one 4/4 bar.
pub(crate) const FOUR_BEAT_BAR: usize = 4;
/// Minimum 16-beat measured window length used by central bar anchor selection.
pub(crate) const CENTRAL_WINDOW_BEATS: usize = 16;
/// Minimum agreeing bar starts required inside the central window.
pub(crate) const MIN_BARS_IN_CENTRAL_WINDOW: usize = 4;

#[cfg(test)]
pub(crate) const BPM: f64 = 120.0;

/// Half a second at each rate, so the same music lands on the same
/// seconds from two different frame counts.
#[cfg(test)]
pub(crate) const PERIOD_44_1: u64 = 22_050;

#[cfg(test)]
pub(crate) const PERIOD_48: u64 = 24_000;

#[cfg(test)]
pub(crate) const RATE_44_1: u32 = 44_100;

#[cfg(test)]
pub(crate) const RATE_48: u32 = 48_000;

#[cfg(all(test, feature = "analysis-beat", not(target_arch = "wasm32")))]
pub(crate) const SRC: u32 = 44_100;

#[cfg(all(test, feature = "analysis-beat", not(target_arch = "wasm32")))]
pub(crate) const TARGET: usize = 22_050;

#[cfg(feature = "analysis-beat")]
#[cfg(test)]
pub(crate) const CORE_SR: u32 = 44_100;

#[cfg(feature = "analysis-beat")]
#[cfg(test)]
pub(crate) const TOL_100MS: u64 = 4_410;

#[cfg(feature = "analysis-beat")]
#[cfg(test)]
pub(crate) const TOL_20MS: u64 = 882;

#[cfg(test)]
pub(crate) const TRACK_ANALYSIS_BYTES_VERSION: u32 = 1;

#[cfg(test)]
pub(crate) const BEAT_TAG: &str = "beat:test:v1";

#[cfg(test)]
pub(crate) const TRACK_TOKEN: &str = "assets/track.analysis";

#[cfg(test)]
pub(crate) const V5_FIXTURE: &[u8] = &[
    0x05, 0x00, 0x41, 0x4b, 0x09, 0x00, 0x00, 0x00, 0x67, 0x6f, 0x6c, 0x64, 0x65, 0x6e, 0x2d, 0x76,
    0x35, 0x80, 0xbb, 0x00, 0x00, 0x01, 0xd2, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc8, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x77, 0x61,
    0x76, 0x65, 0x3a, 0x76, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00,
    0x00, 0x62, 0x65, 0x61, 0x74, 0x3a, 0x76, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00,
];

#[cfg(test)]
pub(crate) const V7_FIXTURE: &[u8] = &[
    0x07, 0x00, 0x41, 0x4b, 0x09, 0x00, 0x00, 0x00, 0x67, 0x6f, 0x6c, 0x64, 0x65, 0x6e, 0x2d, 0x76,
    0x37, 0x44, 0xac, 0x00, 0x00, 0x01, 0xd2, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc8,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07,
    0x00, 0x00, 0x00, 0x77, 0x61, 0x76, 0x65, 0x3a, 0x76, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x07, 0x00, 0x00, 0x00, 0x62, 0x65, 0x61, 0x74, 0x3a, 0x76, 0x31, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

#[cfg(test)]
pub(crate) const V8_FIXTURE: &[u8] = &[
    0x08, 0x00, 0x41, 0x4b, 0x09, 0x00, 0x00, 0x00, 0x67, 0x6f, 0x6c, 0x64, 0x65, 0x6e, 0x2d, 0x76,
    0x38, 0x44, 0xac, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xb1, 0x55,
    0x7e, 0x01, 0x01, 0xd2, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc8, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00,
    0x77, 0x61, 0x76, 0x65, 0x3a, 0x76, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07,
    0x00, 0x00, 0x00, 0x62, 0x65, 0x61, 0x74, 0x3a, 0x76, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

#[cfg(test)]
pub(crate) const V9_FIXTURE: &[u8] = &[
    0x09, 0x00, 0x41, 0x4b, 0x09, 0x00, 0x00, 0x00, 0x67, 0x6f, 0x6c, 0x64, 0x65, 0x6e, 0x2d, 0x76,
    0x39, 0x44, 0xac, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xb1, 0x55,
    0x7e, 0x01, 0x01, 0xd2, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc8, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x32, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07, 0x00, 0x00, 0x00,
    0x77, 0x61, 0x76, 0x65, 0x3a, 0x76, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x07,
    0x00, 0x00, 0x00, 0x62, 0x65, 0x61, 0x74, 0x3a, 0x76, 0x31, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x6b,
    0x65, 0x79, 0x3a, 0x76, 0x31, 0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x01, 0x00,
    0x00, 0x60, 0x3f,
];

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const MARKER_TOLERANCE: u64 = 64;

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const HOLD_FOLD: std::num::NonZeroU32 = std::num::NonZeroU32::MIN;

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const HOLD_CHUNK_FRAMES: u64 = 200;

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const HOLD_CHUNK_SECONDS: u32 = 16;

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const HOG_FRAMES: usize = 8192;

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const PATIENCE: u32 = 16;

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const HOLD_RATE: u32 = 1000;

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const TICK_LIMIT: u64 = 1 << 20;

#[cfg(all(test, feature = "analysis-waveform", not(target_arch = "wasm32")))]
pub(crate) const NODE_FOLD: std::num::NonZeroU32 = std::num::NonZeroU32::MIN;

#[cfg(all(test, feature = "beat-backend", not(target_arch = "wasm32")))]
pub(crate) const PROBE_CHUNK_FRAMES: u64 = 8820;

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const ARTIFACTS_WINDOW_SECONDS: u32 = 2;

#[cfg(all(
    test,
    feature = "analysis-beat",
    feature = "analysis-waveform",
    not(target_arch = "wasm32")
))]
pub(crate) const ARTIFACTS_EXTENT: u64 = 12 * 44_100;

/// Complete native K short-term window length in seconds.
pub(crate) const K_WINDOW_SECONDS: u64 = 3;
/// Native K window ends per source second.
pub(crate) const K_CADENCE_STEPS_PER_SECOND: u64 = 10;
/// BS.1770 power-to-LUFS offset.
pub(crate) const LOUDNESS_OFFSET: f64 = -0.691;
