use kithara_command::{PublicationGuard, PublicationState, Seq};
use kithara_play::{
    DeckPass, Outbox, PlayError, TempoBounds, TempoProposal, Track, TrackCommand, TrackStatus,
};
use kithara_render::bridge::SlotMark;
use kithara_signal::{FrameCount, SessionFrame};
use kithara_sync::{Coverage, Slew};

use super::{
    Linked, LinkedPlayer,
    state::{Cause, CorrectionState, RunningCorrection, SpeedOperation},
};

pub(super) struct PendingTempo {
    seq: Seq,
    at: SessionFrame,
    frames: FrameCount,
    coverage: Coverage,
    mark: SlotMark,
    decision: PublicationGuard,
}

impl Drop for PendingTempo {
    fn drop(&mut self) {
        let state = self.decision.state();
        if state != PublicationState::Published {
            tracing::debug!(seq = ?self.seq, ?state, "tempo vote released");
        }
        self.decision.abort();
    }
}

impl<P: Track> Linked<P> {
    pub(super) fn adopt_tempo(&mut self) {
        let Some(pending) = self.tempo.take() else {
            return;
        };
        match pending.decision.state() {
            PublicationState::Published => {
                self.speeds.push((
                    pending.seq,
                    SpeedOperation::Correction {
                        cause: Cause::Commanded,
                        state: CorrectionState::Pending(
                            RunningCorrection {
                                at: pending.at,
                                frames: pending.frames,
                                segment: pending.mark.lane.segment,
                            },
                            pending.mark,
                        ),
                    },
                ));
                self.plan_sent(pending.at, pending.coverage);
            }
            PublicationState::Aborted => {}
            _ => self.tempo = Some(pending),
        }
    }

    pub(super) fn submit_tempo(
        &mut self,
        proposal: &mut TempoProposal<'_>,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        if !self.synced()
            || self.grid.is_none()
            || !matches!(
                self.inner.snapshot().as_ref().status,
                TrackStatus::Playing { .. }
            )
        {
            return Ok(());
        }
        let (plan, mark) = self.plan_slew(proposal.trajectory, proposal.at, Cause::Commanded)?;
        let Some(Slew::Corrects {
            curve,
            frames,
            coverage,
        }) = plan
        else {
            return Err(PlayError::NotReady);
        };
        let participant = proposal.participants.pop().ok_or(PlayError::NotReady)?;
        let decision = participant.guard();
        let seq = self
            .inner
            .apply(
                TrackCommand::ProposeSpeed {
                    speed: curve,
                    at: proposal.at,
                    participant,
                },
                out,
            )?
            .ok_or_else(|| PlayError::Internal("tempo proposal has no native identity".into()))?;
        self.tempo = Some(PendingTempo {
            seq,
            at: proposal.at,
            frames: FrameCount::new(
                usize::try_from(frames).map_err(|e| PlayError::Internal(e.to_string()))?,
            ),
            coverage,
            mark,
            decision,
        });
        Ok(())
    }

    pub(super) fn tempo_inputs(&self, pass: DeckPass<'_>) -> TempoBounds {
        let track = self.inner.snapshot();
        let sounding = self.synced()
            && self.grid.is_some()
            && matches!(track.as_ref().status, TrackStatus::Playing { .. });
        // A published tempo child stays in the lane until its frame. That child
        // is the command a replacement retires, so it must not block the next
        // admission. An in-flight vote, start, or other lane command still does.
        let published_child = self.tempo.is_none()
            && self.speeds.iter().any(|(_, operation)| {
                matches!(
                    operation,
                    SpeedOperation::Correction {
                        state: CorrectionState::Pending(_, _),
                        ..
                    }
                )
            });
        let busy = self.tempo.is_some() || (track.as_ref().pending_lane && !published_child);
        TempoBounds {
            participants: usize::from(sounding),
            earliest: pass.admission_frame() + self.lead(pass.delivery).unwrap_or(pass.delivery),
            ready: !sounding || (self.start.is_none() && !busy),
        }
    }
}
