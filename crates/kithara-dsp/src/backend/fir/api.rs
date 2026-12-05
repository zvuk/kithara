use crate::backend::route::{route, table};

/// Ordered polyphase reconstruction from separate preprocessed current/history and raw future.
/// `HISTORY - 1` taps precede each interval's base; no samples are sanitized.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Fir<const TAPS: usize, const PHASES: usize, const CHANNELS: usize, const HISTORY: usize>
{
    pub(super) taps: [[f32; PHASES]; TAPS],
    pub(super) history: [[f32; HISTORY]; CHANNELS],
    pub(super) shared_peak: [f32; CHANNELS],
    pub(super) shared_valid: [bool; CHANNELS],
    pub(super) reconstruct: bool,
}

impl<const TAPS: usize, const PHASES: usize, const CHANNELS: usize, const HISTORY: usize>
    Fir<TAPS, PHASES, CHANNELS, HISTORY>
{
    /// Accept phase-major coefficients and start every channel at zero history.
    #[must_use]
    pub fn new(taps: [[f32; TAPS]; PHASES]) -> Self {
        Self {
            taps: std::array::from_fn(|tap| {
                std::array::from_fn(|phase| {
                    taps.get(phase)
                        .and_then(|branch| branch.get(tap))
                        .copied()
                        .unwrap_or_default()
                })
            }),
            history: [[0.0; HISTORY]; CHANNELS],
            shared_peak: [0.0; CHANNELS],
            shared_valid: [false; CHANNELS],
            reconstruct: false,
        }
    }

    /// Return whether reconstruction can exceed `threshold`, invalidating held-tail intervals.
    /// Complete channel tails/history and non-finite samples participate in the bound.
    /// Call once per external block, never at internal processing boundaries.
    pub fn begin_block(&mut self, channels: &[&mut [f32]], threshold: f32) -> bool {
        route!(table::fir_begin_block => (self, channels, threshold))
    }

    /// Write common-prefix sample/adjacent-interval peaks; invalid channels return zero.
    /// `raw` starts at this chunk, includes the external tail, then holds its last sample.
    /// Preprocessed `current` enters history once; internal chunks keep the shared interval.
    #[inline]
    pub fn process(
        &mut self,
        channel: usize,
        raw: &[f32],
        current: &[f32],
        peaks: &mut [f32],
    ) -> usize {
        if self.reconstruct {
            Self::process_overloaded(self, channel, raw, current, peaks)
        } else {
            Self::process_quiet(self, channel, raw, current, peaks)
        }
    }

    #[inline(always)]
    pub(in crate::backend) fn process_overloaded(
        &mut self,
        channel: usize,
        raw: &[f32],
        current: &[f32],
        peaks: &mut [f32],
    ) -> usize {
        route!(table::fir_process => (self, channel, raw, current, peaks))
    }

    #[inline(always)]
    pub(in crate::backend) fn process_quiet(
        &mut self,
        channel: usize,
        raw: &[f32],
        current: &[f32],
        peaks: &mut [f32],
    ) -> usize {
        route!(table::fir_magnitude => (self, channel, raw, current, peaks))
    }

    /// Forget all input and interval state, preserving the coefficients.
    pub fn reset(&mut self) {
        self.history.fill([0.0; HISTORY]);
        self.shared_peak.fill(0.0);
        self.shared_valid.fill(false);
        self.reconstruct = false;
    }
}
