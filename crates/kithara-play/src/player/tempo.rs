use kithara_command::Participant;
use kithara_signal::SessionFrame;
use kithara_sync::TempoTrajectory;

/// A pass-local summary of the lanes affected by a tempo edit.
#[derive(Clone, Copy, Debug)]
pub struct TempoBounds {
    pub participants: usize,
    pub earliest: SessionFrame,
    pub ready: bool,
}

impl TempoBounds {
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
