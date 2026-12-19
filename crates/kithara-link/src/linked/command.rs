use std::mem;

use kithara_command::{Seq, When};
use kithara_play::{
    Bound, CrossfadeEnvelope, FadeDir, Outbox, PlayError, Position, SeekBatch, Track, TrackCommand,
    TrackSettingsChange, TrackStatus,
};
use kithara_signal::{FrameCount, SessionFrame};
use kithara_sync::{SourceGrid, TempoTrajectory};
use tracing::warn;

use super::{
    Linked, LinkedPlayer, Waiting,
    geometry::{PastEnd, Placement, cue_position, place},
    state::{ContinuationAdmission, CorrectionState, Cue, RunningCorrection, SpeedOperation},
};
use crate::{covers, entry, jump_target};

impl<P: Track> Linked<P> {
    pub(super) fn check_synced_fade(
        &self,
        at: When<SessionFrame>,
        dir: FadeDir,
        out: &Outbox<'_>,
    ) -> Result<(), PlayError> {
        if dir == FadeDir::In
            && !matches!(
                self.inner.snapshot().as_ref().status,
                TrackStatus::Playing { .. }
            )
        {
            let When::At(frame) = at else {
                return Err(PlayError::Untimed);
            };
            let host = Self::plan(out)?;
            let grid = self.grid.as_ref().ok_or(PlayError::NotReady)?;
            let source = self.source(host, grid)?;
            if self.inner.entry(Bound::AtOrAfter(frame), out).is_none()
                || self.inner.prepared_speed()
                    != Some(
                        &self
                            .curve(
                                host,
                                &source,
                                cue_position(self.inner.snapshot().as_ref()),
                                frame,
                                None,
                            )?
                            .0,
                    )
            {
                return Err(PlayError::NotReady);
            }
        }
        Ok(())
    }

    /// A fade out drops a waiting Play; a fade in clears a silent deck's owed correction.
    pub(super) fn fade_synced(
        &mut self,
        at: When<SessionFrame>,
        envelope: CrossfadeEnvelope,
        dir: FadeDir,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let continuation = out.source_continuation().and_then(|(_, to)| {
            (dir == FadeDir::In && self.inner.snapshot().as_ref().slot == Some(to)).then_some(to)
        });
        if continuation.is_some() {
            if !matches!(at, When::At(_)) {
                return Err(PlayError::Untimed);
            }
            if !self
                .continuation
                .as_ref()
                .is_some_and(|entry| matches!(entry.admission, ContinuationAdmission::Preparing))
            {
                return Err(PlayError::NotReady);
            }
        } else {
            self.check_synced_fade(at, dir, out)?;
        }
        let sent = self
            .inner
            .apply(TrackCommand::Fade { at, envelope, dir }, out)?;
        if dir == FadeDir::Out && matches!(self.waiting, Some(Waiting::Play { .. })) {
            self.waiting = None;
        }
        if let (Some(to), Some(entry)) = (continuation, &mut self.continuation) {
            entry.admission = ContinuationAdmission::Staged(to);
        } else if dir == FadeDir::In {
            self.entry_planned();
        }
        Ok(sent)
    }

    /// The in-phase position a deck paused in place resumes on, once ready after `bound`.
    fn in_place_target(
        &mut self,
        host: &TempoTrajectory,
        source: &SourceGrid,
        required: Position,
        bound: SessionFrame,
    ) -> Result<Option<Position>, PlayError> {
        let status = self.inner.snapshot().as_ref().status;
        if !matches!(
            status,
            TrackStatus::Paused { .. } | TrackStatus::Faded { .. }
        ) || !mem::take(&mut self.paused_in_place)
        {
            return Ok(None);
        }
        let target = jump_target(host, source, required, self.prepared(host, bound)?);
        Ok(target.filter(|target| {
            self.grid
                .as_ref()
                .is_some_and(|grid| covers(grid.geometry(), *target))
        }))
    }

    /// Seeks to the requested source position at a phase-compatible frame.
    fn jump_to(
        &mut self,
        host: &TempoTrajectory,
        source: &SourceGrid,
        to: Position,
        at: SessionFrame,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let mark = self
            .inner
            .snapshot()
            .as_ref()
            .mark
            .ok_or(PlayError::NotReady)?;
        let start = at - self.inner.snapshot().as_ref().declick;
        let (position, _) = self.planned(host, start)?;
        let (speed, coverage) = self.curve(host, source, position, start, Some((to, at)))?;
        let snapshot = self.inner.snapshot();
        tracing::debug!(landing = ?at, ?start, ring_depth = ?snapshot.as_ref().ring_depth,
            engine_latency = ?snapshot.as_ref().engine_latency, declick = ?snapshot.as_ref().declick,
            "admitting a synchronized seek");
        let sent = self.inner.apply(
            TrackCommand::Align {
                to,
                speed,
                at,
            },
            out,
        )?;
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
                .push((seq, SpeedOperation::Relocation { state, coverage }));
            self.alignment = None;
        }
        Ok(sent)
    }

    pub(super) fn load_item(
        &mut self,
        item: kithara_play::ResourceLoad,
        position: Position,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let seq = self
            .inner
            .apply(TrackCommand::Load { item, position }, out)?;
        self.clear_grid();
        self.correction = None;
        self.alignment = None;
        self.speeds.clear();
        self.relocation = None;
        self.paused_in_place = false;
        self.start = None;
        self.continuation = None;
        self.cue = self.synced().then_some(Cue::Beat(position));
        self.waiting = self
            .synced()
            .then_some(Waiting::Load { required: position });
        Ok(seq)
    }

    /// A Play outside the grid waits. A stopped track moves to the grid
    /// boundary, or refuses SYNC when a final grid holds none.
    fn park_play(&mut self, required: Position, at: When<SessionFrame>, out: &mut Outbox<'_>) {
        self.waiting = Some(Waiting::Play { required, at });
        let snapshot = self.inner.snapshot();
        let track = snapshot.as_ref();
        if matches!(track.status, TrackStatus::Playing { .. }) || track.pending_lane {
            return;
        }
        let Some(grid) = self.grid.as_ref() else {
            return;
        };
        let cue = Cue::Beat(required);
        match place(grid, cue, PastEnd::Refused) {
            Placement::At(_) if self.cue.is_none() => {
                self.cue = Some(cue);
                self.prepare_cue(out);
            }
            Placement::Refused => {
                warn!(?required, "the final grid holds no beat for this Play");
                self.refuse_sync(out);
            }
            Placement::At(_) | Placement::Wait => {}
        }
    }

    /// The frame a synchronized Play starts from: its own, or the earliest start for Next.
    fn play_bound(
        &self,
        at: When<SessionFrame>,
        out: &Outbox<'_>,
    ) -> Result<SessionFrame, PlayError> {
        let frame = match at {
            When::Next => return self.earliest(out),
            When::At(frame) => frame,
            When::Deferred => {
                return Err(PlayError::Internal(
                    "a linked Play has no deferred executor moment".into(),
                ));
            }
        };
        if frame < self.earliest(out)? {
            return Err(PlayError::Late);
        }
        Ok(frame)
    }

    pub(super) fn play_synced(
        &mut self,
        at: When<SessionFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if at != When::Next {
            self.play_bound(at, out)?;
        }
        let track = self.inner.snapshot();
        let required = cue_position(track.as_ref());
        let Some(grid) = self
            .grid
            .as_ref()
            .filter(|grid| covers(grid.geometry(), required))
        else {
            self.park_play(required, at, out);
            return Ok(None);
        };
        if matches!(
            track.as_ref().status,
            TrackStatus::Idle | TrackStatus::Loading
        ) || self.cue.is_some()
        {
            self.waiting = Some(Waiting::Play { required, at });
            return Ok(None);
        }

        let bound = self.play_bound(at, out)?;
        let host = Self::plan(out)?;
        let source = self.source(host, grid)?;
        self.start_synced(host, &source, required, bound, at, out)
    }

    fn seek_playing(
        &mut self,
        to: Position,
        out: &mut Outbox<'_>,
    ) -> Result<Option<SeekBatch>, PlayError> {
        let Some(grid) = self.grid.as_ref() else {
            self.waiting = Some(Waiting::Seek { required: to });
            return Ok(None);
        };
        if !covers(grid.geometry(), to) {
            if matches!(grid.as_raw().state, kithara_beat::BeatGridState::Final) {
                warn!(?to, "the final grid does not cover this seek");
                self.waiting = None;
                return Err(PlayError::NotReady);
            }
            self.waiting = Some(Waiting::Seek { required: to });
            return Ok(None);
        }
        let host = Self::plan(out)?;
        let source = self.source(host, grid)?;
        let safe = self.jump_frame(out)?;
        let at = entry(host, &source, to, Bound::AtOrAfter(safe)).ok_or(PlayError::NotReady)?;
        let sent = self.jump_to(host, &source, to, at, out)?;
        self.waiting = None;
        Ok(sent.map(SeekBatch::Lane))
    }

    pub(super) fn jump_synced(
        &mut self,
        to: Position,
        at: SessionFrame,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let status = self.inner.snapshot().as_ref().status;
        if !matches!(status, TrackStatus::Playing { .. }) {
            return self.inner.apply(TrackCommand::Jump { to, at }, out);
        }
        let Some(grid) = self.grid.as_ref() else {
            return Err(PlayError::NotReady);
        };
        if !covers(grid.geometry(), to) {
            return Err(PlayError::NotReady);
        }
        if at < self.jump_frame(out)? {
            return Err(PlayError::Late);
        }
        let host = Self::plan(out)?;
        let source = self.source(host, grid)?;
        if entry(host, &source, to, Bound::AtOrAfter(at)) != Some(at) {
            return Err(PlayError::NotReady);
        }
        self.jump_to(host, &source, to, at, out)
    }

    pub(super) fn seek_synced(
        &mut self,
        to: Position,
        out: &mut Outbox<'_>,
    ) -> Result<Option<SeekBatch>, PlayError> {
        let status = self.inner.snapshot().as_ref().status;
        if status == TrackStatus::Loading && self.cue.is_some() {
            self.cue = Some(Cue::Beat(to));
            if let Some(Waiting::Load { required } | Waiting::Play { required, .. }) =
                self.waiting.as_mut()
            {
                *required = to;
            }
            return Ok(None);
        }
        if !matches!(status, TrackStatus::Playing { .. }) {
            let sent = self.inner.seek(to, out)?;
            self.withdraw_start(to);
            if self.cue.is_some() {
                self.cue = Some(Cue::Beat(to));
            }
            return Ok(sent);
        }
        self.seek_playing(to, out)
    }

    /// Starts on the first in-phase entry from `bound`; a deck paused in place
    /// first cues the in-phase position nearest its cue.
    fn start_synced(
        &mut self,
        host: &TempoTrajectory,
        source: &SourceGrid,
        required: Position,
        bound: SessionFrame,
        at: When<SessionFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if let Some(target) = self.in_place_target(host, source, required, bound)? {
            self.cue = Some(Cue::Covered(target));
            self.waiting = Some(Waiting::Play {
                required: target,
                at,
            });
            self.prepare_cue(out);
            return Ok(None);
        }

        let frame = entry(host, source, required, Bound::AtOrAfter(bound))
            .ok_or(PlayError::NotReady)?;
        if !self.prepare_entry(frame, out)? {
            self.waiting = Some(Waiting::Play { required, at });
            return Ok(None);
        }
        let sent = self.inner.apply(
            TrackCommand::Play {
                at: When::At(frame),
            },
            out,
        )?;
        self.waiting = None;
        self.start = sent;
        self.entry_planned();
        Ok(sent)
    }

    pub(super) fn synced_speed(&self, change: TrackSettingsChange) -> Result<(), PlayError> {
        if self.synced()
            && let TrackSettingsChange::Speed(speed) = change
        {
            return Err(PlayError::InvalidParameter {
                name: "speed while synchronized".into(),
                value: speed,
            });
        }
        Ok(())
    }
}
