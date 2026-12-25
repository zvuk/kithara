/// Frames per diffuser span in its scratch planes.
pub(crate) const DIFFUSER_SCRATCH_FRAMES: usize = 128;

/// Fewest factors of two in an FFT length vDSP's real DFT builds.
pub(crate) const FFT_MIN_TWOS: u32 = 4;
/// Hann window: `w[n] = A0 − A0·cos(2πn / (N − 1))`.
#[cfg(feature = "spectrum")]
pub(crate) const HANN_A0: f32 = 0.5;

/// Frames one iteration of the strided copies moves. A one-sample loop runs
/// at half speed across 4096-byte pages under `opt-level = "z"`. Four samples
/// per iteration amortize that fetch and halve the cost.
pub(crate) const LANES: usize = 4;

/// Interpolation positions are `f32`: every frame index below `2²⁴` is exact.
pub(crate) const MAX_WINDOW: u32 = 1 << 24;

/// Frames per biquad settle pass; the scratch planes hold this many.
pub(crate) const SETTLE_CHUNK: usize = 64;
/// `log2` of the residue a biquad transient decays to before it counts as
/// settled.
pub(crate) const SETTLE_FLOOR_LOG2: f64 = -24.0;
/// Biquad input and output peaks at or below this reset the state.
pub(crate) const SILENT_PEAK: f32 = 1.0e-9;
/// Exponent per dB of the fourth root of an amplitude.
pub(crate) const QUARTER_NEPERS_PER_DB: f64 = std::f64::consts::LN_10 / 80.0;
/// Summed squared all-pass states and previous output, per channel, at or
/// below which a silent cascade clears its history: -120 dBFS.
pub(crate) const ALLPASS_RESIDUAL_ENERGY: f64 = 1.0e-12;
/// Consecutive stream frames required to retire a quiet biquad state.
pub(crate) const SECTION_MEMORY: usize = 2;

pub(crate) const BIQUAD_IDENTITY: [f32; 5] = [1.0, 0.0, 0.0, 0.0, 0.0];
/// Reciprocal Butterworth Q, preserving the crossover design's rounding.
pub(crate) const CROSSOVER_DAMPING: f64 = 1.0 / std::f64::consts::FRAC_1_SQRT_2;

/// Sections filtered in one pass over the frames. Recurrence waits on the
/// last frame, so one section per pass hits FMA latency. Four overlap chains.
pub(crate) const WINDOW_FUSED_SECTIONS: usize = 4;

/// Magnitude below which an attack pole snaps to zero, so a long decay never
/// reaches subnormals.
pub(crate) const ATTACK_POLES_FLUSH: f64 = 1.0e-12;

/// Maximum FIR taps stored in each prepacked phase batch.
pub(crate) const MAX_PREPACKED_TAPS: usize = 32;
/// Maximum prepacked phase batches per FIR block.
pub(crate) const PREPACKED_BATCHES: usize = 3;
/// Maximum phases in the FIR fast plan.
pub(crate) const MAX_FAST_PHASES: usize = 16;
/// Frames per FIR fast SIMD chunk.
pub(crate) const FAST_LANE_LEN: usize = 8;
/// Maximum SIMD chunks in the FIR fast scratch buffers.
pub(crate) const MAX_FAST_CHUNKS: usize = 64;
/// Maximum frames in a FIR fast block.
pub(crate) const FAST_MAX_LEN: usize = MAX_FAST_CHUNKS * FAST_LANE_LEN;
/// Maximum past frames in a FIR fast block.
pub(crate) const FAST_MAX_PAST: usize = 32;
/// Capacity of the FIR fast input stream, including past frames.
pub(crate) const PAST_STREAM_CAP: usize = FAST_MAX_LEN + FAST_MAX_PAST;

/// Largest binary shift that a typed PCM gain can request.
pub(crate) const MAX_FRACTIONAL_BITS: u32 = 126;

/// Fractional bits in an integer stateful coefficient.
pub(crate) const COEFFICIENT_BITS: u32 = 56;

/// Fractional guard bits in an integer stateful history.
pub(crate) const GUARD_BITS: u32 = 16;

/// Largest admitted integer stateful history magnitude.
pub(crate) const STATE_LIMIT: i128 = 1_i128 << 88;
