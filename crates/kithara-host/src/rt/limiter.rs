use firewheel::node::ProcStore;
use kithara_effects::{LimiterControls, LowestGain, node::LimiterSession};
use kithara_platform::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use super::spans::applied_spans;
use crate::consts;

/// The lowest gain the session limiter applied since the last read.
///
/// The limiter lowers the cell to each rendered block's lowest gain, resetting after resting off.
/// A read takes the gain and leaves unity.
/// Gain bits in zero to one order like floats, so `fetch_min` keeps the lowest.
/// Every access is `Relaxed`; missed reports stay in the cell for the next read.
#[derive(Clone, Debug)]
pub(crate) struct LimiterReduction(Arc<AtomicU32>);

impl Default for LimiterReduction {
    /// A cell holding no reduction.
    fn default() -> Self {
        Self(Arc::new(AtomicU32::new(consts::UNITY_GAIN_BITS)))
    }
}

impl LimiterReduction {
    fn report(&self, gain: LowestGain) {
        match gain {
            LowestGain::Continued(gain) => {
                self.0.fetch_min(gain.to_bits(), Ordering::Relaxed);
            }
            LowestGain::Restarted(gain) => self.0.store(gain.to_bits(), Ordering::Relaxed),
        }
    }

    /// The deepest reduction since the last read in positive decibels, zero
    /// for none; the next read starts from none.
    pub(crate) fn take(&self) -> f32 {
        let gain = f32::from_bits(self.0.swap(consts::UNITY_GAIN_BITS, Ordering::Relaxed));
        if gain < 1.0 {
            -20.0 * gain.log10()
        } else {
            0.0
        }
    }
}

/// The session's limiter state.
/// Holds the ceiling and on state applied per span, plus the cell receiving each block's gain.
#[derive(Clone, Debug)]
pub(crate) struct SessionLimiter(LimiterReduction);

impl SessionLimiter {
    pub(crate) const fn new(reduction: LimiterReduction) -> Self {
        Self(reduction)
    }
}

impl LimiterSession for SessionLimiter {
    fn controls(
        &self,
        store: &ProcStore,
        frames: usize,
    ) -> impl Iterator<Item = LimiterControls> + Clone {
        applied_spans(store, frames)
            .into_iter()
            .flatten()
            .map(|(range, span)| {
                let settings = span.settings();
                LimiterControls {
                    from: range.start,
                    ceiling: settings.limiter_ceiling(),
                    enabled: settings.limiter_enabled(),
                }
            })
    }

    fn report(&mut self, gain: LowestGain) {
        self.0.report(gain);
    }
}
