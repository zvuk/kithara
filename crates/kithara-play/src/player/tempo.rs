use kithara_command::Participant;
use kithara_signal::SessionFrame;
use kithara_sync::TempoTrajectory;

/// Where and whether one shared tempo change can join the affected decks.
#[derive(Clone, Copy, Debug)]
pub struct TempoBounds {
    /// Native votes the change needs besides the Host root.
    pub participants: usize,
    /// The first frame every affected deck can vote for and then apply the
    /// change on.
    pub earliest: SessionFrame,
    /// Whether every affected deck can take a proposal now.
    pub ready: bool,
}

impl TempoBounds {
    /// Bounds with no affected deck, applying from `earliest`.
    #[must_use]
    pub const fn empty_at(earliest: SessionFrame) -> Self {
        Self {
            participants: 0,
            earliest,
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
    pub trajectory: &'a TempoTrajectory,
    pub at: SessionFrame,
    pub participants: &'a mut Vec<Participant>,
}
