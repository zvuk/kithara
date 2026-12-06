use std::{
    num::NonZeroUsize,
    task::{Context, Poll},
};

use kithara_command::{Batch, Publication, PublicationState, Seq, When};
use kithara_render::{LaneCommand, LaneFrame, LaneProtocol, LaneTarget};
use kithara_signal::SessionEpoch;
use kithara_sync::SpeedCurve;

use super::super::core::PlayerImpl;
use crate::{Outbox, PlayError, TrackSettingsChange};

pub(in crate::player::track) enum SpeedAdmission {
    Preparing(SpeedCandidate),
    Awaiting(Seq),
}

pub(in crate::player::track) struct SpeedCandidate {
    seq: Seq,
    at: LaneFrame,
    epoch: Option<SessionEpoch>,
    batch: Batch<LaneProtocol>,
    target: f32,
    decision: Publication,
}

impl PlayerImpl {
    pub(in crate::player::track) fn propose_speed(
        &mut self,
        speed: SpeedCurve,
        target: f32,
        at: LaneFrame,
        out: &Outbox<'_>,
    ) -> Result<Seq, PlayError> {
        if self.lane_commands.admission.is_some() {
            return Err(PlayError::NotReady);
        }
        let lane = self.lane.sender_mut().ok_or(PlayError::NotReady)?;
        let batch = Batch {
            basis: vec![(
                LaneTarget::Speed,
                lane.basis(LaneTarget::Speed, When::At(at)),
            )],
            commands: vec![LaneCommand::SetSpeed(speed)],
        };
        let (decision, mut participants) = Publication::new(NonZeroUsize::MIN);
        let participant = participants
            .pop()
            .ok_or_else(|| PlayError::Internal("missing speed admission participant".into()))?;
        lane.hold(out.waker().clone());
        let (seq, batch) = Outbox::lane(lane, When::At(at), batch, Some(participant))?;
        let _ = decision.poll_ready(&mut Context::from_waker(out.waker()));
        self.lane_commands.admission = Some(SpeedAdmission::Preparing(SpeedCandidate {
            seq,
            at,
            epoch: out.pass().and_then(|pass| pass.deck.epoch),
            batch,
            target,
            decision,
        }));
        Ok(seq)
    }

    pub(in crate::player::track) fn publish_speed(&mut self, out: &Outbox<'_>) {
        let Some(admission) = self.lane_commands.admission.take() else {
            return;
        };
        let mut candidate = match admission {
            SpeedAdmission::Preparing(candidate) => candidate,
            accepted @ SpeedAdmission::Awaiting(_) => {
                self.lane_commands.admission = Some(accepted);
                return;
            }
        };
        if candidate.at.segment != self.segment.id
            || candidate.epoch != out.pass().and_then(|pass| pass.deck.epoch)
            || self.preparation_closed()
        {
            drop(candidate);
            self.notify_lane();
            return;
        }
        match candidate
            .decision
            .poll_ready(&mut Context::from_waker(out.waker()))
        {
            Poll::Pending => {
                self.lane_commands.admission = Some(SpeedAdmission::Preparing(candidate));
            }
            Poll::Ready(PublicationState::Ready) if candidate.decision.publish().is_ok() => {
                let when = When::At(candidate.at);
                self.record_lane_batch(candidate.seq, candidate.batch, when);
                self.settings.track(
                    candidate.seq,
                    when,
                    TrackSettingsChange::Speed(candidate.target),
                );
                self.lane_commands.admission = Some(SpeedAdmission::Awaiting(candidate.seq));
                self.notify_lane();
            }
            Poll::Ready(_) => {
                drop(candidate);
                self.notify_lane();
            }
        }
    }

    pub(in crate::player::track) fn cancel_speed(&mut self) {
        match self.lane_commands.admission.take() {
            Some(SpeedAdmission::Preparing(candidate)) => {
                drop(candidate);
                self.notify_lane();
            }
            accepted => self.lane_commands.admission = accepted,
        }
    }

    fn notify_lane(&self) {
        if let Some(sender) = self.lane.sender() {
            sender.notify();
        }
    }

    pub(in crate::player::track) fn finish_speed(&mut self, seq: Seq) {
        if self
            .lane_commands
            .admission
            .as_ref()
            .is_some_and(|candidate| match candidate {
                SpeedAdmission::Preparing(candidate) => candidate.seq == seq,
                SpeedAdmission::Awaiting(accepted) => *accepted == seq,
            })
        {
            self.lane_commands.admission = None;
        }
    }

    pub(in crate::player::track) fn speed_unanswered(&self) -> bool {
        matches!(
            self.lane_commands.admission,
            Some(SpeedAdmission::Awaiting(_))
        )
    }
}
