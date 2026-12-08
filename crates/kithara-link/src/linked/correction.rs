use kithara_command::{Rejection, Seq, When};
use kithara_play::{Bound, Outbox, PlayError, Position, Track, TrackCommand, TrackStatus};
use kithara_render::{LaneFrame, bridge::SlotMark};
use kithara_signal::{FrameCount, SessionFrame};
use kithara_sync::{Slew, SlewCause, slew};

use super::{
    Linked, LinkedPlayer, Waiting,
    core::Refusal,
    geometry::cue_position,
    state::{Cause, CorrectionState, Cue, Reissued, RunningCorrection, SpeedOperation},
};
use crate::{covers, entry, jump_target};

impl<P: Track> Linked<P> {
    pub(super) fn drain_lane_receipts(&mut self) {
        while self.lane_receipt().is_some() {}
    }

    /// Native success activates the new plan and retires the speed law it replaced.
    pub(super) fn correction_applied(&mut self, seq: Seq, lane: LaneFrame) {
        let Some(index) = self.speeds.iter().position(|(pending, _)| *pending == seq) else {
            return;
        };
        let (coverage, at) = match &mut self.speeds[index].1 {
            SpeedOperation::Correction { state, .. } => {
                if let CorrectionState::Pending(correction, mark) = state {
                    if let Some(at) = mark.session_at(lane) {
                        *state = CorrectionState::Applied(RunningCorrection { at, ..*correction });
                    } else {
                        self.speeds.remove(index);
                    }
                }
                return;
            }
            SpeedOperation::Relocation { state, coverage }
            | SpeedOperation::Alignment { state, coverage } => {
                let Some(CorrectionState::Pending(correction, mark)) = state else {
                    self.speeds.remove(index);
                    return;
                };
                let Some(at) = mark.session_at(lane) else {
                    self.speeds.remove(index);
                    return;
                };
                let applied = *correction;
                *state = Some(CorrectionState::Applied(applied));
                (*coverage, at)
            }
        };
        self.speeds.retain(|(pending, operation)| {
            !(*pending < seq && matches!(operation, SpeedOperation::Correction { .. }))
        });
        self.plan_sent(at, coverage);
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

    pub(super) fn correct(
        &mut self,
        at: SessionFrame,
        cause: Cause,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let (planned, mark) = self.plan_slew(&self.host, at, cause)?;
        self.close_phase(planned, cause, at, mark, out)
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
            matches!(operation, SpeedOperation::Relocation {
                state: Some(CorrectionState::Pending(landing, _) | CorrectionState::Applied(landing)), ..
            } | SpeedOperation::Alignment {
                state: Some(CorrectionState::Pending(landing, _) | CorrectionState::Applied(landing)), ..
            } if landing.segment == segment
                && at >= landing.at - track.declick && at < landing.at)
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

    /// A sounding deck owes a drift correction once the earliest frame it can
    /// command comes within half a horizon of its plan's end; in phase, that
    /// correction continues the same law.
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
            if pending_seek && let Some(relocation) = &mut self.relocation {
                relocation.sent = Some(Reissued::Lane(seq));
            }
            match plan {
                Some((at, coverage)) => self.plan_sent(at, coverage),
                None => self.plan_end = None,
            }
        }
        Ok(sent)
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
                if let Some(start) = self.start {
                    self.start_caller.get_or_insert(start);
                }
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

    /// An entry planned on the current grid owes that grid no correction.
    pub(super) fn entry_planned(&mut self) {
        if !matches!(
            self.inner.snapshot().as_ref().status,
            TrackStatus::Playing { .. }
        ) {
            self.alignment = None;
        }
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
        let mark = self
            .inner
            .snapshot()
            .as_ref()
            .mark
            .ok_or(PlayError::NotReady)?;
        let to = jump_target(&self.host, source, position, at).ok_or(PlayError::NotReady)?;
        let start = at - self.inner.snapshot().as_ref().declick;
        let (before, _) = self.planned(start)?;
        let (speed, coverage) = self.curve(source, before, start, Some((to, at)))?;
        let sent = self
            .inner
            .apply(TrackCommand::Align { to, speed, at }, out)?;
        if let Some(seq) = sent {
            let state = Some(CorrectionState::Pending(
                RunningCorrection {
                    at,
                    frames: FrameCount::new(0),
                    segment: mark.lane.segment,
                },
                mark,
            ));
            self.speeds
                .push((seq, SpeedOperation::Alignment { state, coverage }));
        }
        self.waiting = None;
        Ok(sent)
    }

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
}
