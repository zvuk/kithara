use kithara_bufpool::HasPool;
use kithara_command::{Rejection, Seq, When};
use kithara_events::TrackId;
use kithara_play::{
    Bound, CrossfadeSettings, Outbox, OutputSnapshot, PlayError, Player, SessionBeat, Settled,
    SourceFailure, Track, TrackCommand, TrackFactory, TrackSnapshot, TrackStatus as PlayingStatus,
};
use kithara_signal::SessionFrame;
use kithara_sync::TempoTrajectory;

use super::super::{
    Queue, Transition,
    command::play_error,
    slots::{Active, LoadState, Role},
    types::{Continuation, MaterialEntry, SeekPosition, Target, TargetBound},
};
use crate::{
    AdvanceReason,
    CrossfadeLength::{Bars, Seconds},
    QueueError, QueueEvent, RepeatMode, TrackSource, TrackStatus,
};

#[derive(Clone, Copy)]
pub(in crate::queue) struct TransitionRequest {
    pub(in crate::queue) at: When<SessionFrame>,
    pub(in crate::queue) id: TrackId,
    pub(in crate::queue) transition: Transition,
    pub(in crate::queue) reason: AdvanceReason,
    pub(in crate::queue) auto: bool,
    pub(in crate::queue) playing: bool,
}

impl TransitionRequest {
    pub(in crate::queue) fn replacement(id: TrackId, playing: bool) -> Self {
        Self {
            id,
            playing,
            at: When::Next,
            transition: Transition::None,
            reason: AdvanceReason::RemovedCurrent,
            auto: false,
        }
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    pub(in crate::queue) fn replace_current_source(
        &mut self,
        id: TrackId,
        source: TrackSource<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        if self.current != Some(id)
            || self.pending_handover.is_some()
            || self.tracks.is_changing_source(id)
            || self.target.is_some_and(|target| !target.auto)
        {
            return Err(QueueError::NotReady(id));
        }
        let active = self
            .active_current_index()
            .and_then(|index| self.active.get(index))
            .ok_or(QueueError::NotReady(id))?;
        let snapshot = active.track.snapshot();
        let position = self
            .held_position
            .map_or_else(|| snapshot.as_ref().position, SeekPosition::target);
        let playing = matches!(snapshot.as_ref().status, PlayingStatus::Playing { .. });
        self.cancel_auto(out)?;
        self.tracks.stage_source(id, source, position)?;
        let result = self.request_transition(
            TransitionRequest {
                id,
                playing,
                at: When::Next,
                transition: Transition::None,
                reason: AdvanceReason::UserSelect,
                auto: false,
            },
            output,
            out,
        );
        if result.is_err() {
            self.tracks.fail_source(id);
        }
        result
    }

    pub(in crate::queue) fn auto_bound(
        &self,
        settings: CrossfadeSettings,
        tempo: Option<&TempoTrajectory>,
    ) -> Result<Option<Bound>, PlayError> {
        let Some(end) = self.current_end() else {
            return Ok(None);
        };
        let start = if self.config.settings.gapless() {
            end
        } else {
            match settings.duration {
                Seconds(seconds) => end - self.fade_frames(seconds)?,
                Bars(bars) => {
                    let tempo = tempo.ok_or(PlayError::Untimed)?;
                    let end_beat = tempo
                        .anchor_at(end)
                        .beat_at(end)
                        .map_err(|_| PlayError::Untimed)?;
                    let beat = SessionBeat::new(
                        f64::from(end_beat)
                            - f64::from(bars.get()) * f64::from(tempo.beats_per_bar().get()),
                    )
                    .map_err(|_| PlayError::Untimed)?;
                    tempo.try_frame_at(beat).ok_or(PlayError::Untimed)?
                }
            }
        };
        Ok(Some(Bound::AtOrBefore(start)))
    }

    pub(in crate::queue) fn next_target(
        &mut self,
        transition: Transition,
        reason: AdvanceReason,
        at: When<SessionFrame>,
        playing: bool,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let auto = matches!(
            reason,
            AdvanceReason::NaturalEof | AdvanceReason::TrackFailed
        );
        if let When::At(frame) = at
            && frame < self.earliest()?
        {
            return Err(PlayError::Late.into());
        }
        if at == When::Deferred {
            return Err(PlayError::Untimed.into());
        }
        let ids = self.selectable_ids();
        let wrap = self.navigation.repeat_mode() == RepeatMode::All;
        let cursor = self.navigation_cursor();
        let next = match self.target {
            Some(target) if !auto && target.auto && self.current != Some(target.to) => {
                Some(target.to)
            }
            _ => self.navigation.next(
                &ids,
                cursor,
                auto && reason != AdvanceReason::TrackFailed,
                wrap,
            ),
        };
        let Some(id) = next.or_else(|| self.same_frame_manual_successor(reason, at)) else {
            if matches!(at, When::At(_)) {
                return Err(PlayError::NotReady.into());
            }
            if auto {
                self.announce(QueueEvent::QueueEnded);
            }
            return Ok(None);
        };
        if let When::At(frame) = at {
            self.check_next_at(id, frame)?;
        }
        self.request_transition(
            TransitionRequest {
                at,
                id,
                transition,
                reason,
                auto,
                playing,
            },
            output,
            out,
        )
    }

    /// `id` at `frame` is the armed manual handover: that item, that exact
    /// frame, and the pending handover of the same item.
    pub(super) fn same_frame_pending_manual(&self, id: TrackId, frame: SessionFrame) -> bool {
        self.pending_handover
            .is_some_and(|pending| pending.item == id)
            && self.target.is_some_and(|target| {
                !target.auto
                    && target.to == id
                    && matches!(target.bound, Some(TargetBound::At(bound)) if bound == frame)
            })
    }

    /// The pending manual successor, when a user exact `Next` names that
    /// handover's frame and ordinary navigation has nothing after it.
    fn same_frame_manual_successor(
        &self,
        reason: AdvanceReason,
        at: When<SessionFrame>,
    ) -> Option<TrackId> {
        if reason != AdvanceReason::UserNext {
            return None;
        }
        let When::At(frame) = at else {
            return None;
        };
        let id = self.target?.to;
        self.same_frame_pending_manual(id, frame).then_some(id)
    }

    fn check_next_at(&self, id: TrackId, frame: SessionFrame) -> Result<(), PlayError> {
        if self.pending_handover.is_some()
            && self.target.is_some_and(|target| !target.auto)
            && !self.same_frame_pending_manual(id, frame)
        {
            return Err(PlayError::NotReady);
        }
        let prepared = self
            .active
            .iter()
            .filter(|active| {
                active.item == id && matches!(active.role, Role::Incoming | Role::Preloaded)
            })
            .map(|active| &active.track)
            .chain(
                self.active
                    .parked_iter()
                    .filter(|parked| parked.item == id)
                    .map(|parked| &parked.track),
            )
            .any(|track| track.entry(Bound::AtOrAfter(frame)) == Some(frame));
        if !prepared {
            return Err(PlayError::NotReady);
        }
        Ok(())
    }

    pub(in crate::queue) fn request_transition(
        &mut self,
        request: TransitionRequest,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let TransitionRequest {
            at,
            id,
            transition,
            reason,
            auto,
            ..
        } = request;
        let settings = transition
            .settings(self.config.settings.crossfade())
            .validate()
            .map_err(PlayError::from)?;
        if matches!(settings.duration, Bars(_)) && out.pass().is_none() {
            return Err(PlayError::Untimed.into());
        }

        let failed = matches!(self.tracks.status(id), Some(TrackStatus::Failed(_)));
        if !auto && !failed && self.can_resume_current(id, reason) {
            return self.resume_current(at, out);
        }
        if !auto && !failed && self.target.is_some_and(|target| target.to == id) {
            return self.retarget_request(request, settings, out);
        }
        let bound = self.transition_bound(request, settings, out)?;
        self.begin_transition(request, settings, bound, output, out)
    }

    /// Resumes the sounding track when navigation targets the current item
    /// (`Select`, `Previous`, `Next`), not the `Play`/`Pause` transport path.
    /// The request fails with `NotReady` while another transition holds the
    /// deck.
    pub(in crate::queue) fn resume_current(
        &mut self,
        at: When<SessionFrame>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let standing = self.target.filter(|target| !target.auto);
        if let Some(target) = standing
            && self.seat_in_flight(target)
        {
            return Err(QueueError::NotReady(target.to));
        }
        let sent = self.transport(TrackCommand::Play { at }, out)?;
        if let Some(replaced) = standing {
            self.cancel_target(out)?;
            if let Some(current) = self.current {
                self.record_supersession(replaced.to, current);
            }
        }
        Ok(sent)
    }

    fn transition_bound(
        &self,
        request: TransitionRequest,
        settings: CrossfadeSettings,
        out: &Outbox<'_>,
    ) -> Result<Option<TargetBound>, PlayError> {
        match request.at {
            When::At(frame) => Ok(Some(TargetBound::At(frame))),
            When::Next => Ok(match self.clock {
                None => None,
                Some(_) if request.auto && request.reason == AdvanceReason::NaturalEof => {
                    self.auto_bound(settings, out.pass().map(|pass| pass.planned_tempo))?
                }
                Some((now, delivery)) => Some(Bound::AtOrAfter(now + delivery)),
            }
            .map(TargetBound::Flexible)),
            When::Deferred => Err(PlayError::Untimed),
        }
    }

    fn can_resume_current(&self, id: TrackId, reason: AdvanceReason) -> bool {
        self.current == Some(id)
            && !self.tracks.is_changing_source(id)
            && self.pending_handover.is_none_or(|pending| {
                reason == AdvanceReason::UserSelect
                    && self.target.is_some_and(|target| {
                        target.auto
                            && target.chained
                            && target.reason == AdvanceReason::NaturalEof
                            && target.to == pending.item
                    })
            })
    }

    fn begin_transition(
        &mut self,
        request: TransitionRequest,
        settings: CrossfadeSettings,
        bound: Option<TargetBound>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let TransitionRequest {
            id,
            transition,
            reason,
            auto,
            playing,
            ..
        } = request;
        let target = Target {
            playing,
            to: id,
            bound,
            settings,
            transition,
            reason,
            auto,
            stale: None,
            continued: None,
            repeat: None,
            chained: false,
            material: self
                .starting_material
                .take_if(|(item, _)| *item == id)
                .map(|(_, entry)| entry)
                .or_else(|| MaterialEntry::for_reason(reason)),
        };
        if matches!(bound, Some(TargetBound::At(_))) {
            return self.enter_exact(target, auto, output, out);
        }
        let standing = self.target;
        self.cancel_target(out)?;
        if !auto {
            self.release_idle_preloads(id, out)?;
        }
        self.target = Some(target);
        match self.load_track(id, Role::Incoming, output, out) {
            Ok(load) => match self.enter_armed(out) {
                Ok(sent) => {
                    if let Some(replaced) = standing {
                        self.record_supersession(replaced.to, id);
                    }
                    Ok(sent.or(load))
                }
                Err(error) => {
                    self.cancel_target(out)?;
                    Err(error.into())
                }
            },
            Err(error) => {
                self.target = None;
                if !self.tracks.restore_source(id) {
                    self.tracks.fail(id, &error);
                }
                Err(error)
            }
        }
    }

    pub(super) fn initial_attachment(&self, index: usize) -> Result<bool, PlayError> {
        let prepared = self.current.is_none()
            && self
                .active
                .iter()
                .all(|active| matches!(active.role, Role::Incoming | Role::Preloaded))
            && !self.active.is_replacement(index)
            && self.active.get(index).is_some_and(|active| {
                let snapshot = active.track.snapshot();
                matches!(active.load, Some(LoadState::Attaching(_)))
                    && snapshot.as_ref().status == PlayingStatus::Loading
                    && snapshot.as_ref().attached
            });
        if !prepared {
            return Ok(false);
        }
        let earliest = self.earliest()?;
        Ok(self.target.is_some_and(
            |target| matches!(target.bound, Some(TargetBound::Flexible(Bound::AtOrAfter(frame))) if frame <= earliest),
        ))
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    /// Enters the armed target when its participants take the handover.
    /// A participant holding a published speed returns `NotReady` until its receipt.
    /// An untimed target waits for the next turn; an exact entry is refused.
    pub(in crate::queue) fn enter_armed(
        &mut self,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let exact = self
            .target
            .is_some_and(|target| matches!(target.bound, Some(TargetBound::At(_))));
        match self.transition_loaded(out) {
            Err(PlayError::NotReady) if self.target.is_some() && !exact => Ok(None),
            entered => entered,
        }
    }

    /// Admits the entry of a successor that already holds its media on the
    /// deck. `Ok(None)` means it cannot enter here: an untimed request falls
    /// back to the ordinary path, an exact one is refused. An error refused
    /// it while the target and the successor stood as they did.
    pub(super) fn enter_held(
        &mut self,
        target: Target,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let Some(index) = self.active.position(|active| {
            active.item == target.to && matches!(active.role, Role::Preloaded | Role::Incoming)
        }) else {
            return Ok(None);
        };
        let held = self.active.get(index).ok_or(PlayError::NoActiveSlot)?.role;
        self.active
            .get_mut(index)
            .ok_or(PlayError::NoActiveSlot)?
            .role = Role::Incoming;
        let standing = self.target;
        self.target = Some(target);
        let entered = self.transition_loaded(out);
        if matches!(entered, Ok(Some(_))) {
            return entered;
        }
        self.target = standing;
        if let Some(active) = self.active.get_mut(index)
            && active.role == Role::Incoming
        {
            active.role = held;
        }
        entered
    }

    pub(in crate::queue) fn transition_loaded(
        &mut self,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let Some((now, delivery)) = self.clock else {
            return Ok(None);
        };
        if let Some(target) = &mut self.target
            && !target.auto
            && target.bound.is_none()
        {
            target.bound = Some(TargetBound::Flexible(Bound::AtOrAfter(now + delivery)));
        }
        let Some(target) = self.target.filter(|target| {
            target.stale.is_none()
                && target.repeat.is_none()
                && !matches!(
                    target.continued,
                    Some(Continuation::Removal { applied: false, .. } | Continuation::Seat(_))
                )
        }) else {
            return Ok(None);
        };
        if self.pending_handover.is_some() {
            return Ok(None);
        }
        if let Some(index) = self.current_target_index(target) {
            return self.resume_target(index, target, out);
        }
        let Some(index) = self.incoming_index(target.to) else {
            return Ok(None);
        };
        if !self.prepare_target(index, target, out)? {
            return Ok(None);
        }
        if !target.playing || target.awaits_seat() {
            return self.pause_target(index, target, out);
        }
        let Some(bound) = self.target_entry_bound(target, out)? else {
            return Ok(None);
        };
        let Some(frame) = self.transition_entry(index, bound, out)? else {
            return Ok(None);
        };
        let sent = self.send_transition(index, frame, out)?;
        if sent.is_some()
            && let Some(target) = &mut self.target
        {
            target.continued = None;
        }
        Ok(sent)
    }

    fn current_target_index(&self, target: Target) -> Option<usize> {
        if !target.auto
            && self.current == Some(target.to)
            && !self.tracks.records().iter().any(|record| {
                record.id == target.to && matches!(record.status, TrackStatus::Failed(_))
            })
            && self.incoming_index(target.to).is_none()
        {
            self.active_current_index()
        } else {
            None
        }
    }

    fn resume_target(
        &mut self,
        index: usize,
        target: Target,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if let Some(to) = target.material.and_then(MaterialEntry::held) {
            return self.resume_material_seek(to, out);
        }
        if target.material.is_some()
            && let Some(SeekPosition::Pending { segment, .. }) = self.held_position
        {
            let track = &self.active.get(index).ok_or(PlayError::NoActiveSlot)?.track;
            let snapshot = track.snapshot();
            if segment != Some(snapshot.as_ref().segment)
                || snapshot.as_ref().pending_lane
                || track.entry(Bound::AtOrAfter(self.earliest()?)).is_none()
            {
                return Ok(None);
            }
        }
        let command = if target.playing {
            let at = match target.bound {
                Some(bound @ TargetBound::At(_)) => self
                    .transition_entry(index, bound, out)?
                    .map(When::At)
                    .ok_or(PlayError::NotReady)?,
                _ => When::Next,
            };
            TrackCommand::Play { at }
        } else {
            TrackCommand::Pause { at: When::Next }
        };
        let sent = self
            .active
            .get_mut(index)
            .ok_or(PlayError::NoActiveSlot)?
            .track
            .apply(command, out)?;
        self.target = None;
        Ok(sent)
    }

    fn prepare_target(
        &mut self,
        index: usize,
        target: Target,
        out: &mut Outbox<'_>,
    ) -> Result<bool, PlayError> {
        if self.end_failed_source_change(index, out)? {
            return Ok(false);
        }
        let Some(active) = self.preparing_target(index) else {
            return Ok(false);
        };
        let initial_attachment = target.playing && self.initial_attachment(index)?;
        if !initial_attachment && !holds_media(&active.track.snapshot().as_ref().status) {
            return Ok(false);
        }
        if let Some(load) = active.load.filter(|_| !initial_attachment)
            && !self.continue_load(index, load, out)?
        {
            return Ok(false);
        }
        let seek = match self.held_position {
            Some(SeekPosition::Held(to)) => Some(to),
            Some(SeekPosition::Opening {
                item,
                signal_origin,
                to,
            }) if self.shown_index() == Some(index)
                && self.active.get(index).is_some_and(|active| {
                    active.item == item && active.signal_origin == signal_origin
                }) =>
            {
                Some(to)
            }
            _ => None,
        };
        if let Some(to) = seek {
            self.seek_to(to, out).map_err(play_error)?;
        }
        self.prepare_material(index, out)
    }

    fn preparing_target(&self, index: usize) -> Option<&Active<F::Track>> {
        self.active.get(index).filter(|active| {
            matches!(active.role, Role::Incoming)
                && (!matches!(active.load, Some(LoadState::Opening(_)))
                    || self.active.is_replacement(index))
                && !self.active.iter().any(|other| {
                    other.slot == active.slot
                        && other.role == Role::Leaving
                        && other.track.attached()
                        && other.track.snapshot().as_ref().status != PlayingStatus::Released
                })
        })
    }

    /// Commits the opened load of the target, or cancels the target when the
    /// load cannot finish.
    fn continue_load(
        &mut self,
        index: usize,
        load: LoadState,
        out: &mut Outbox<'_>,
    ) -> Result<bool, PlayError> {
        if !self.finish_load(index)? {
            self.cancel_target(out).map_err(play_error)?;
            return Ok(false);
        }
        if let Some(target) = &mut self.target {
            target.continued = Some(Continuation::Load(load.seq()));
        }
        Ok(true)
    }

    /// An incoming private receiver that failed terminally ends its source change.
    fn end_failed_source_change(
        &mut self,
        index: usize,
        out: &mut Outbox<'_>,
    ) -> Result<bool, PlayError> {
        let Some(active) = self
            .active
            .get(index)
            .filter(|active| matches!(active.role, Role::Incoming))
        else {
            return Ok(false);
        };
        let PlayingStatus::Failed { fault, .. } = active.track.snapshot().as_ref().status else {
            return Ok(false);
        };
        if !self.tracks.is_changing_source(active.item) {
            return Ok(false);
        }
        self.fail_source_change(active.item, SourceFailure::from(fault), out)?;
        Ok(true)
    }

    fn pause_target(
        &mut self,
        index: usize,
        target: Target,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        if self
            .target
            .is_some_and(|target| matches!(target.continued, Some(Continuation::Pause(_))))
        {
            return Ok(None);
        }
        let replacement = self.active.is_replacement(index);
        let command = if replacement {
            TrackCommand::Seat {
                slot: self.active.get(index).ok_or(PlayError::NoActiveSlot)?.slot,
                at: When::At(self.earliest()?),
            }
        } else {
            TrackCommand::Pause { at: When::Next }
        };
        let sent = self
            .active
            .get_mut(index)
            .ok_or(PlayError::NoActiveSlot)?
            .track
            .apply(command, out)?;
        if let Some(seq) = sent {
            self.target.as_mut().ok_or(PlayError::NotReady)?.continued = Some(if replacement {
                Continuation::Seat(seq)
            } else {
                Continuation::Pause(seq)
            });
        } else {
            self.enter_target(index, self.earliest()?, target.reason)?;
        }
        Ok(sent)
    }

    fn target_entry_bound(
        &mut self,
        target: Target,
        out: &Outbox<'_>,
    ) -> Result<Option<TargetBound>, PlayError> {
        let bound = if target.auto && target.reason == AdvanceReason::NaturalEof {
            let Some(bound) =
                self.auto_bound(target.settings, out.pass().map(|pass| pass.planned_tempo))?
            else {
                return Ok(None);
            };
            let bound = TargetBound::Flexible(bound);
            self.target.as_mut().ok_or(PlayError::NotReady)?.bound = Some(bound);
            bound
        } else if target.reason == AdvanceReason::RemovedCurrent
            || matches!(
                target.continued,
                Some(Continuation::Removal { applied: true, .. })
            )
        {
            let bound = TargetBound::Flexible(Bound::AtOrAfter(self.earliest()?));
            self.target.as_mut().ok_or(PlayError::NotReady)?.bound = Some(bound);
            bound
        } else {
            target.bound.ok_or(PlayError::Untimed)?
        };
        Ok(Some(bound))
    }

    /// Resolve an entry, cancelling an exact target that can no longer enter.
    fn transition_entry(
        &mut self,
        index: usize,
        bound: TargetBound,
        out: &mut Outbox<'_>,
    ) -> Result<Option<SessionFrame>, PlayError> {
        let earliest = self.earliest()?;
        let bound = match bound {
            TargetBound::Flexible(bound) => bound,
            TargetBound::At(frame) => {
                let rejection = if frame < earliest {
                    Some(PlayError::Late)
                } else {
                    let track = &self.active.get(index).ok_or(PlayError::NoActiveSlot)?.track;
                    (track.entry(Bound::AtOrAfter(frame)) != Some(frame))
                        .then_some(PlayError::NotReady)
                };
                if let Some(error) = rejection {
                    self.cancel_target(out).map_err(play_error)?;
                    return Err(error);
                }
                return Ok(Some(frame));
            }
        };
        let active = self.active.get(index).ok_or(PlayError::NoActiveSlot)?;
        if self.continues_source(active.item)
            && let Bound::AtOrAfter(frame) = bound
        {
            return Ok(Some(frame.max(earliest)));
        }
        let (bound, earliest) = if self.material_cut_slot().is_some()
            && let Bound::AtOrAfter(frame) = bound
        {
            let floor = self.material_floor(earliest) + self.material_ramp_frames()?;
            (Bound::AtOrAfter(frame.max(floor)), floor)
        } else {
            (bound, earliest)
        };
        let Some(frame) = active.track.entry(bound) else {
            return Ok(None);
        };
        Ok(if frame < earliest {
            active.track.entry(Bound::AtOrAfter(earliest))
        } else {
            Some(frame)
        })
    }
}

/// Whether a receiver in `status` holds media a transition can enter.
fn holds_media(status: &PlayingStatus) -> bool {
    matches!(
        status,
        PlayingStatus::Loaded
            | PlayingStatus::Paused { .. }
            | PlayingStatus::Playing { .. }
            | PlayingStatus::Faded { .. }
    )
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    pub(in crate::queue) fn accept_load(&mut self, index: usize, seq: Seq) {
        let Some(active) = self.active.get_mut(index) else {
            return;
        };
        let snapshot = active.track.snapshot();
        active.load = Some(LoadState::Attaching(seq));
        if active.role != Role::Leaving && !snapshot.as_ref().pending_lane {
            self.announce_loaded(snapshot.as_ref());
        }
    }

    pub(in crate::queue) fn announce_loaded(&mut self, snapshot: &TrackSnapshot) {
        let id = snapshot.item;
        if !self.tracks.loaded(id, &snapshot.metadata) {
            return;
        }
        self.tracks.known_duration(id, snapshot.duration);
        if let Some(position) = self
            .tracks
            .records()
            .iter()
            .position(|record| record.id == id)
        {
            self.announce(QueueEvent::NextTrackReady {
                id,
                index: position,
            });
        }
    }

    pub(in crate::queue) fn finish_load(&mut self, index: usize) -> Result<bool, PlayError> {
        let active = self.active.get_mut(index).ok_or(PlayError::NoActiveSlot)?;
        active.load = None;
        Ok(match self.tracks.status(active.item) {
            Some(status) => *status != TrackStatus::Cancelled,
            None => self
                .target
                .is_some_and(|target| target.to == active.item && target.material.is_some()),
        })
    }

    pub(super) fn load_settled(
        &mut self,
        index: usize,
        settled: &Settled,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        let _ = self.active.get(index).ok_or(PlayError::NoActiveSlot)?;
        let wanted = self
            .target
            .is_some_and(|target| self.incoming_index(target.to) == Some(index));
        let applied = matches!(settled, Settled::Applied { .. });
        if applied && self.finish_load(index)? {
            self.enter_armed(out)?;
        } else if !applied {
            self.reject_load(index, settled, wanted, out)?;
        } else if wanted {
            self.cancel_target(out).map_err(play_error)?;
        }
        Ok(())
    }

    fn reject_load(
        &mut self,
        index: usize,
        settled: &Settled,
        wanted: bool,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        let reason = match settled {
            Settled::Rejected { reason, .. } => Some(reason),
            Settled::Applied { .. } | Settled::Pending => None,
        };
        self.reject_load_reason(index, reason, wanted, out)
    }

    pub(super) fn reject_load_reason(
        &mut self,
        index: usize,
        reason: Option<&Rejection<PlayError>>,
        wanted: bool,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        let active = self.active.get(index).ok_or(PlayError::NoActiveSlot)?;
        let id = active.item;
        if self.tracks.is_changing_source(id)
            && let Some(reason) = reason
        {
            let error = QueueError::Play(super::super::hosted::refusal(reason));
            return self.fail_source_change(id, crate::track::failure_of(&error), out);
        }
        let preloaded = active.role == Role::Preloaded;
        let leaving = active.role == Role::Leaving;
        self.active
            .get_mut(index)
            .ok_or(PlayError::NoActiveSlot)?
            .load = None;
        if let Some(reason) = reason
            && !leaving
            && self.tracks.records().iter().any(|record| {
                record.id == id
                    && matches!(
                        record.status,
                        TrackStatus::Loading | TrackStatus::Slow | TrackStatus::Loaded
                    )
            })
        {
            if self
                .target
                .is_some_and(|target| target.to == id && target.auto)
                || preloaded
            {
                self.tracks.set_status(id, TrackStatus::Consumed);
            } else {
                let error = QueueError::Play(super::super::hosted::refusal(reason));
                let failure = self.tracks.fail(id, &error);
                self.announce(QueueEvent::TrackLoadFailed {
                    id,
                    failure,
                    auto_skipped: false,
                });
            }
        }
        self.release_track(index, out)?;
        if wanted
            && (self.target.is_some_and(|target| target.auto)
                || !self.tracks.records().iter().any(|record| {
                    record.id == id && matches!(record.status, TrackStatus::Failed(_))
                }))
        {
            self.target = None;
        }
        Ok(())
    }

    /// Ends `id`'s source change on its receiver's terminal `failure`: the
    /// staged receiver is released and the accepted source stays current.
    fn fail_source_change(
        &mut self,
        id: TrackId,
        failure: SourceFailure,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        self.cancel_target(out).map_err(play_error)?;
        self.tracks.fail_source(id);
        self.announce(QueueEvent::TrackLoadFailed {
            id,
            failure,
            auto_skipped: false,
        });
        Ok(())
    }
}

/// A track loaded ahead of the current one and waiting outside a transition
/// to `keep`: not that item, preloaded and opened.
pub(super) fn idle_preload<T>(keep: TrackId) -> impl Fn(&Active<T>) -> bool {
    move |active| active.item != keep && active.role == Role::Preloaded && active.load.is_none()
}
