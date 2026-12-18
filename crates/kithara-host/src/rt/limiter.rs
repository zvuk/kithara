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
/// The limiter lowers the cell to the lowest gain of every block it renders,
/// and replaces it with the gain since the switch rested off once it did; a
/// read takes the gain and leaves unity. The cell holds the bits of a gain from
/// zero to one, and the bits of such floats order as the floats do, so
/// `fetch_min` keeps the lowest. Every access is `Relaxed`: the cell carries no
/// other data, and a report a read misses waits in the cell for the next read.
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

/// The session's side of its limiter: the ceiling and the on state the render
/// graph applied from the first frame of each span of a block, and the cell
/// each block's gain goes to.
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
