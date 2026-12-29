use kithara_command::{Rejection, Seq, When};
use kithara_play::{Bound, Outbox, PlayError, Position, Track, TrackCommand, TrackStatus};
use kithara_render::{LaneFrame, bridge::SlotMark};
use kithara_signal::{FrameCount, SessionFrame};
use kithara_sync::{Slew, SlewCause, slew};

use super::{
    Linked, LinkedPlayer, Waiting,
    core::Refusal,
    geometry::cue_position,
    state::{Cause, CorrectionState, Cue, Program, Reissued, RunningCorrection, SpeedOperation},
};
use crate::{covers, entry, jump_target};

impl<P: Track> Linked<P> {
    pub(super) fn align(&mut self, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        let track = self.inner.snapshot();
        let required = cue_position(track.as_ref());
        if !matches!(track.as_ref().status, TrackStatus::Playing { .. }) {
            self.cue = Some(Cue::Covered(required));
            self.waiting.get_or_insert(Waiting::Sync { required });
            let answer = self.cue_on_beat(out);
            if let Err(error) = &answer
                && let Refusal::Unsyncable = self.triage(error, out)
            {
                return Ok(None);
            }
            return answer;
        }
        let Some(grid) = self.grid.as_ref() else {
            self.waiting = Some(Waiting::Sync { required });
            return Ok(None);
        };
        let source = self.source(grid)?;
        let at = self.jump_frame(out)?;
        let (position, _speed) = self.planned(at)?;
        if !covers(grid.geometry(), position) {
            self.waiting = Some(Waiting::Align { required: position });
            return Ok(None);
        }
        self.align_playing(&source, position, at, out)
    }

    fn align_playing(
        &mut self,
        source: &kithara_sync::SourceGrid,
        position: Position,
        at: SessionFrame,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if self.lane_room() == 0 {
            return Err(PlayError::Full("lane"));
        }
        if out.deck_available() == 0 {
            return Err(PlayError::Full("deck"));
        }
        let snapshot = self.inner.snapshot();
        let mark = snapshot.as_ref().mark.ok_or(PlayError::NotReady)?;
        let declick = snapshot.as_ref().declick;
        let to = jump_target(&self.host, source, position, at).ok_or(PlayError::NotReady)?;
        let start = at - declick;
        let (before, _) = self.planned(start)?;
        let (speed, coverage) = self.curve(source, before, start, Some((to, at)))?;
        let sent = self
            .inner
            .apply(TrackCommand::Align { to, speed, at }, out)?;
        if let Some(seq) = sent {
            let state = CorrectionState::Pending(
                RunningCorrection {
                    program: Program::sent(out),
                    at,
                    frames: FrameCount::new(0),
                    segment: mark.lane.segment,
                },
                mark,
            );
            self.speeds.push((
                seq,
                SpeedOperation::Alignment {
                    state,
                    declick,
                    coverage,
                },
            ));
        }
        self.waiting = None;
        Ok(sent)
    }

    /// Sends a bounded correction without relocating the sounding track.
    fn close_phase(
        &mut self,
        planned: Option<Slew>,
        cause: Cause,
        at: SessionFrame,
        mark: SlotMark,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let (curve, frames, coverage) = match planned {
            Some(Slew::Corrects {
                curve,
                frames,
                coverage,
            }) => (curve, frames, coverage),
            Some(Slew::Uncovered) => {
                return Err(PlayError::NotReady);
            }
            None => {
                return Err(PlayError::Internal(
                    "source phase correction has no playable grid law".into(),
                ));
            }
        };

        let frames = usize::try_from(frames)
            .map(FrameCount::new)
            .map_err(|error| PlayError::Internal(error.to_string()))?;
        let speed = TrackCommand::SetSpeed {
            speed: curve,
            at: When::At(at),
        };
        let sent = self.inner.apply(speed, out)?;
        if let Some(seq) = sent {
            let state = CorrectionState::Pending(
                RunningCorrection {
                    program: Program::sent(out),
                    at,
                    frames,
                    segment: mark.lane.segment,
                },
                mark,
            );
            self.speeds
                .push((seq, SpeedOperation::Correction { cause, state }));
            self.plan_sent(at, coverage);
        }
        Ok(sent)
    }

    pub(super) fn correct(
        &mut self,
        at: SessionFrame,
        cause: Cause,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let (planned, mark) = self.plan_slew(&self.host, at, cause)?;
        self.close_phase(planned, cause, at, mark, out)
    }

    pub(super) fn correction_applied(&mut self, seq: Seq, lane: LaneFrame) {
        let Some(index) = self.speeds.iter().position(|(pending, _)| *pending == seq) else {
            return;
        };
        let (state, declick, coverage) = match &mut self.speeds[index].1 {
            SpeedOperation::Correction { state, .. } => (state, FrameCount::new(0), None),
            SpeedOperation::Alignment {
                state,
                declick,
                coverage,
            }
            | SpeedOperation::Relocation {
                state,
                declick,
                coverage,
            } => (state, *declick, Some(*coverage)),
        };
        let CorrectionState::Pending(operation, mark) = state else {
            return;
        };
        let Some(start) = mark.session_at(lane) else {
            self.speeds.remove(index);
            return;
        };
        let applied = RunningCorrection {
            at: start + declick,
            ..*operation
        };
        *state = CorrectionState::Applied(applied, lane.frame);
        if let Some(coverage) = coverage {
            self.plan_sent(start, coverage);
        }
    }

    pub(super) fn drain_lane_receipts(&mut self) {
        while self.lane_receipt().is_some() {}
    }

    /// An entry planned on the current grid owes that grid no correction.
    pub(super) fn entry_planned(&mut self) {
        if !matches!(
            self.inner.snapshot().as_ref().status,
            TrackStatus::Playing { .. }
        ) {
            self.alignment = None;
        }
    }

    pub(super) fn plan_slew(
        &self,
        trajectory: &crate::TempoTrajectory,
        at: SessionFrame,
        cause: Cause,
    ) -> Result<(Option<Slew>, SlotMark), PlayError> {
        let Some(grid) = self.grid.as_ref() else {
            return Err(PlayError::NotReady);
        };
        let snapshot = self.inner.snapshot();
        let track = snapshot.as_ref();
        let mark = track.mark.ok_or(PlayError::NotReady)?;
        let segment = mark.lane.segment;
        if self.speeds.iter().any(|(_, operation)| {
            let (SpeedOperation::Relocation { state, declick, .. }
            | SpeedOperation::Alignment { state, declick, .. }) = operation
            else {
                return false;
            };
            let landing = state.operation();
            landing.segment == segment && at >= landing.at - *declick && at < landing.at
        }) {
            return Err(PlayError::NotReady);
        }
        let (position, from) = self.planned(at)?;
        if !covers(grid.geometry(), position) {
            return Err(PlayError::NotReady);
        }
        if self.lane_room() == 0 {
            return Err(PlayError::Full("lane"));
        }

        let source = self.source(grid)?;
        let law = match cause {
            Cause::Commanded => SlewCause::Commanded { from },
            Cause::Drift => SlewCause::Drift { from },
        };
        let planned = slew(
            trajectory,
            &source,
            position,
            at,
            self.config.epsilon(),
            law,
            self.horizon(),
        );
        Ok((planned, mark))
    }

    pub(super) fn realign(&mut self, out: &mut Outbox<'_>) {
        let Some(cause) = self.alignment else {
            return;
        };
        if !matches!(
            self.inner.snapshot().as_ref().status,
            TrackStatus::Playing { .. }
        ) {
            return;
        }
        let result = self
            .earliest(out)
            .and_then(|at| self.correct(at, cause, out));
        match result {
            Ok(_) => self.alignment = None,
            Err(error) => {
                if let Refusal::Drop = self.triage(&error, out) {
                    self.alignment = None;
                }
            }
        }
    }

    /// A sounding deck owes a drift correction once its earliest commandable
    /// frame comes within half a horizon of plan end. In phase, that correction
    /// continues the same law.
    pub(super) fn renew_plan(&mut self, out: &Outbox<'_>) {
        let Some(end) = self.plan_end else {
            return;
        };
        if self.alignment.is_some()
            || !matches!(
                self.inner.snapshot().as_ref().status,
                TrackStatus::Playing { .. }
            )
        {
            return;
        }
        let Ok(half) = usize::try_from(self.horizon() / 2) else {
            return;
        };
        if self
            .earliest(out)
            .is_ok_and(|earliest| earliest + FrameCount::new(half) >= end)
        {
            self.alignment = Some(Cause::Drift);
        }
    }

    pub(super) fn retime_silent(&mut self, at: SessionFrame, out: &mut Outbox<'_>) {
        if self.continuation.is_some() {
            return;
        }
        let Some(grid) = self.grid.as_ref() else {
            return;
        };
        let snapshot = self.inner.snapshot();
        let required = cue_position(snapshot.as_ref());
        let Ok(source) = self.source(grid) else {
            return;
        };
        let Some(entry_frame) = entry(&self.host, &source, required, Bound::AtOrAfter(at)) else {
            return;
        };
        let sent =
            self.curve(&source, required, entry_frame, None)
                .and_then(|(curve, coverage)| {
                    self.send_cue(required, curve, Some((entry_frame, coverage)), out)
                });
        match sent {
            Ok(Some(_)) => {
                self.withdraw_start(required);
            }
            Ok(None) => {}
            Err(error) => {
                self.triage(&error, out);
            }
        }
    }

    /// A sounding deck follows each commanded frame without changing its position.
    pub(super) fn retime_sounding(&mut self, frames: &[SessionFrame], out: &mut Outbox<'_>) {
        for &at in frames {
            match self.correct(at, Cause::Commanded, out) {
                Ok(_) => {}
                Err(error) => {
                    if let Refusal::Retry = self.triage(&error, out) {
                        self.alignment = Some(Cause::Commanded);
                        if matches!(error, PlayError::Late) {
                            self.realign(out);
                        }
                    } else if !self.synced() {
                        return;
                    }
                }
            }
        }
    }

    /// Cues `position` with `speed`; `plan` is where a speed plan of this
    /// deck's own starts and how far it reaches, `None` for a caller's speed.
    pub(super) fn send_cue(
        &mut self,
        position: Position,
        speed: kithara_sync::SpeedCurve,
        plan: Option<(SessionFrame, kithara_sync::Coverage)>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let pending_seek = self.relocation.is_some_and(|seek| {
            matches!(seek.sent, Some(Reissued::Lane(seq)) if self.inner.seek_applied(seq).is_none())
        });
        let sent = self.inner.cue(position, speed, out)?;
        if let Some(seq) = sent {
            match self.relocation.as_mut().and_then(|seek| seek.sent.as_mut()) {
                Some(Reissued::Cue(sent)) => *sent = seq,
                Some(Reissued::Lane(sent)) if pending_seek => *sent = seq,
                _ => {}
            }
            match plan {
                Some((at, coverage)) => self.plan_sent(at, coverage),
                None => self.plan_end = None,
            }
        }
        Ok(sent)
    }

    /// A synchronized track owes a refused speed's step again.
    pub(super) fn speed_rejected(&mut self, seq: Seq, reason: &Rejection<PlayError>) {
        let Some(index) = self.speeds.iter().position(|(pending, _)| *pending == seq) else {
            return;
        };
        let (_, operation) = self.speeds.remove(index);
        if !self.synced() {
            return;
        }
        let newer_seek = self.speeds.iter().any(|(pending, operation)| {
            *pending > seq && matches!(operation, SpeedOperation::Relocation { .. })
        });
        match (operation, reason) {
            (SpeedOperation::Correction { cause, .. }, Rejection::Late | Rejection::Refused(_))
                if !newer_seek =>
            {
                self.alignment = Some(cause);
            }
            (SpeedOperation::Alignment { .. }, Rejection::Late | Rejection::Refused(_)) => {
                let required = self.inner.snapshot().as_ref().position;
                self.waiting.get_or_insert(Waiting::Align { required });
            }
            (SpeedOperation::Relocation { .. }, Rejection::Late | Rejection::Stale) => {
                if let Some(relocation) = self
                    .relocation
                    .as_mut()
                    .filter(|relocation| relocation.sent == Some(Reissued::Lane(seq)))
                {
                    self.waiting = Some(Waiting::Seek {
                        required: relocation.required,
                    });
                    relocation.sent = None;
                }
            }
            _ => {}
        }
    }
}
