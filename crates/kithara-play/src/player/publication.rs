use kithara_command::{Batch, Publication, Seq};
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
    pub(super) decision: Publication,
}
