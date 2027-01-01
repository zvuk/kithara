use kithara_command::{Participant, Seq};
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_sync::TempoTrajectory;

/// Where and whether one shared tempo change can join the affected decks.
#[derive(Clone, Copy, Debug)]
pub struct TempoBounds {
    /// Native votes the change needs besides the Host root.
    pub participants: usize,
    /// The first frame every affected deck can still apply the change on.
    pub earliest: SessionFrame,
    /// Whether every affected deck can take a proposal now.
    pub ready: bool,
}

impl TempoBounds {
    /// Bounds with no affected deck, applying from `earliest`.
    #[must_use]
    pub const fn empty_at(earliest: SessionFrame) -> Self {
        Self {
            earliest,
            participants: 0,
            ready: true,
        }
    }

    /// Joins another deck's bounds: votes add up, the latest frame wins.
    pub fn include(&mut self, other: Self) {
        self.participants += other.participants;
        self.earliest = self.earliest.max(other.earliest);
        self.ready &= other.ready;
    }
}

/// Candidate metadata and unique votes lent to the affected track owners.
pub struct TempoProposal<'a> {
    /// The candidate root becomes authoritative only on publication.
    pub revision: (SessionEpoch, Seq),
    pub trajectory: &'a TempoTrajectory,
    pub at: SessionFrame,
    pub participants: &'a mut Vec<Participant>,
}
