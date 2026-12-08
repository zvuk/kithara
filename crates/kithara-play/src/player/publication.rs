use kithara_command::{Batch, Publication, PublicationGuard, Seq};
use kithara_render::{LaneFrame, LaneProtocol};
use kithara_signal::SessionEpoch;

pub(super) enum SpeedAdmission {
    Preparing(SpeedCandidate),
    Awaiting(Seq),
}

pub(super) struct SpeedCandidate {
    pub(super) seq: Seq,
    pub(super) at: LaneFrame,
    pub(super) epoch: Option<SessionEpoch>,
    pub(super) batch: Batch<LaneProtocol>,
    pub(super) target: f32,
    pub(super) decision: PublicationGuard,
    pub(super) owner: Option<Publication>,
}

impl Drop for SpeedCandidate {
    fn drop(&mut self) {
        self.decision.abort();
    }
}
