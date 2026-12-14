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

    /// Tempo admission bounds for this pass.
    ///
    /// A published child stays until its frame so a replacement can retire it,
    /// and does not block the next vote. An in-flight vote, a start, or any
    /// other pending lane command still does.
    pub(super) fn tempo_inputs(&self, pass: DeckPass<'_>) -> TempoBounds {
        let track = self.inner.snapshot();
        let sounding = self.synced()
            && self.grid.is_some()
            && matches!(track.as_ref().status, TrackStatus::Playing { .. });
        let busy = self.tempo.is_some() || self.inner.pending_outside_tempo();
        TempoBounds {
            participants: usize::from(sounding),
            earliest: pass.admission_frame() + self.lead(pass.delivery).unwrap_or(pass.delivery),
            ready: !sounding || (self.start.is_none() && !busy),
        }
    }
}

#[cfg(test)]
impl<P: Track> Linked<P> {
    pub(crate) fn hold_published_correction(&mut self, seq: Seq) {
        let snapshot = self.inner.snapshot();
        let mark = snapshot
            .as_ref()
            .mark
            .expect("a published correction follows a sounding mark");
        self.tempo = None;
        self.speeds.push((
            seq,
            SpeedOperation::Correction {
                cause: Cause::Commanded,
                state: CorrectionState::Pending(
                    RunningCorrection {
                        at: mark.session,
                        frames: FrameCount::new(48),
                        segment: mark.lane.segment,
                    },
                    mark,
                ),
            },
        ));
    }
}
