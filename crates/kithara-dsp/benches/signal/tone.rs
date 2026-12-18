/// Shared DSP bench buffer sizes used by kernel and vector/fade suites.
pub(crate) const SIZES: [usize; 6] = [64, 128, 256, 512, 1024, 4096];
pub(crate) const TONE_STEP: f32 = 0.05;

/// `len` samples of a sine advancing [`TONE_STEP`] rad per sample.
pub(crate) fn tone(len: usize) -> Vec<f32> {
    std::iter::successors(Some(0.0_f32), |phase| Some(phase + TONE_STEP))
        .map(f32::sin)
        .take(len)
        .collect()
}
