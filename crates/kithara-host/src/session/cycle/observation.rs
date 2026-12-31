use kithara_signal::{SessionEpoch, SessionFrame};

use super::event::{CycleId, CycleRevision, CycleState, CycleSummary};
use crate::consts::CYCLE_MAX_CYCLES;

/// The cycles the transport saw at the end of one block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct CycleObservation {
    pub(super) epoch: SessionEpoch,
    pub(super) frame: SessionFrame,
    summaries: [CycleSummary; CYCLE_MAX_CYCLES],
    len: usize,
}

impl CycleObservation {
    const NO_CYCLE: CycleSummary = CycleSummary {
        cycle: CycleId::new(0),
        state: CycleState::Faulted,
        revision: CycleRevision::first(),
        pending: None,
        epoch: SessionEpoch::new(0),
        phase: 0.0,
        frame: SessionFrame::new(0),
        faults: 0,
        last_fault: None,
    };

    pub(crate) const fn empty() -> Self {
        Self {
            epoch: SessionEpoch::new(0),
            frame: SessionFrame::new(0),
            summaries: [Self::NO_CYCLE; CYCLE_MAX_CYCLES],
            len: 0,
        }
    }

    pub(super) fn push(&mut self, summary: CycleSummary) {
        if let Some(slot) = self.summaries.get_mut(self.len) {
            *slot = summary;
            self.len += 1;
        }
    }

    pub(crate) fn summaries(&self) -> &[CycleSummary] {
        &self.summaries[..self.len]
    }
}
