use kithara_signal::{SessionEpoch, SessionFrame};

use super::{consts::MAX_CYCLES, event::CycleSummary};

/// The cycles the transport saw at the end of one block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CycleObservation {
    pub(super) epoch: SessionEpoch,
    pub(super) frame: SessionFrame,
    summaries: [CycleSummary; MAX_CYCLES],
    len: usize,
}

impl CycleObservation {
    pub(super) const fn empty() -> Self {
        Self {
            epoch: SessionEpoch::new(0),
            frame: SessionFrame::new(0),
            summaries: [CycleSummary::EMPTY; MAX_CYCLES],
            len: 0,
        }
    }

    pub(super) fn push(&mut self, summary: CycleSummary) {
        if let Some(slot) = self.summaries.get_mut(self.len) {
            *slot = summary;
            self.len += 1;
        }
    }

    pub(super) fn summaries(&self) -> &[CycleSummary] {
        &self.summaries[..self.len]
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.len == 0
    }
}
