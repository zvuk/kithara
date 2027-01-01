use kithara_bufpool::HasPool;
use kithara_command::{Seq, When};
use kithara_events::TrackId;
use kithara_play::{
    Bound, Outbox, OutputSnapshot, PlayError, Player, Position, Track, TrackCommand, TrackFactory,
    TrackStatus as PlayingStatus,
};
use kithara_signal::SessionFrame;
use tracing::warn;

use super::{
    super::{
        Queue,
        command::play_error,
        slots::Role,
        types::{MaterialEntry, Placement, Target},
    },
    TransitionRequest,
};
use crate::{QueueError, QueueEvent, TrackSource, consts, track::failure_of};

pub(in crate::queue) struct PendingMaterial<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    source: TrackSource<S>,
    entry: Option<Position>,
    replaces: Option<TrackId>,
    id: TrackId,
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn active_material(&self) -> Option<Target> {
        self.target.filter(|target| {
            target.material.is_some()
                && (self.current == Some(target.to)
                    || self
                        .active
                        .iter()
                        .any(|active| active.item == target.to && active.role == Role::Incoming))
        })
    }

    pub(in crate::queue) fn has_queued_material(&self, id: TrackId) -> bool {
        self.material.iter().any(|pending| pending.id == id)
    }

    pub(in crate::queue) fn depends_on_material(&self, id: TrackId) -> bool {
        self.active_material().is_some_and(|target| target.to == id)
            || self
                .material
                .iter()
                .any(|pending| pending.id == id || pending.replaces == Some(id))
    }

    pub(in crate::queue) fn listed_material(&self) -> Option<TrackId> {
        self.material
            .front()
            .map(|pending| pending.replaces.unwrap_or(pending.id))
            .or_else(|| self.material_owner())
    }

    pub(in crate::queue) fn material_owner(&self) -> Option<TrackId> {
        self.material
            .back()
            .map(|pending| pending.id)
            .or_else(|| self.active_material().map(|target| target.to))
    }

    pub(in crate::queue) fn material_position(&self) -> Option<Position> {
        self.material
            .iter()
            .rev()
            .find_map(|pending| pending.entry)
            .or_else(|| self.active_material()?.material?.position())
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    pub(in crate::queue) fn check_material_play(
        &self,
        at: When<SessionFrame>,
    ) -> Result<(), PlayError> {
        if let Some(target) = self.active_material()
            && self.incoming_index(target.to).is_some()
        {
            if matches!(at, When::At(_)) && !target.seated() {
                return Err(PlayError::NotReady);
            }
            if !target.playing
                && !target.awaits_seat()
                && (!self.material.is_empty()
                    || !matches!(target.material, Some(MaterialEntry::Unbound)))
            {
                self.check_material_room(self.material.len())?;
            }
        }
        Ok(())
    }

    pub(in crate::queue) fn check_material_room(&self, ahead: usize) -> Result<(), PlayError> {
        let (now, delivery) = self.clock.ok_or(PlayError::Untimed)?;
        let ramp = self.material_ramp_frames()?;
        let mut entry = self.material_floor(now + delivery) + ramp;
        for _ in 0..ahead {
            entry = entry + delivery.max(consts::MATERIAL_DWELL) + ramp;
        }
        if entry > now + self.frames(consts::MATERIAL_HOLD)? {
            return Err(PlayError::Full("material"));
        }
        Ok(())
    }

    pub(in crate::queue) fn queue_material(
        &mut self,
        id: TrackId,
        source: TrackSource<S>,
        replaces: Option<TrackId>,
    ) -> Result<Option<Seq>, QueueError> {
        let ahead = self.material.len() + usize::from(self.active_material().is_some());
        self.check_material_room(ahead)?;
        self.material.push_back(PendingMaterial {
            source,
            entry: None,
            replaces,
            id,
        });
        Ok(None)
    }

    pub(in crate::queue) fn bind_material_seek(
        &mut self,
        to: Position,
        out: &mut Outbox<'_>,
    ) -> Result<bool, QueueError> {
        if self.material_owner().is_none() {
            return Ok(false);
        }
        self.check_material_seek()?;
        if let Some(pending) = self.pending_handover.filter(|_| self.material.is_empty()) {
            let target = self.target.ok_or(PlayError::NotReady)?;
            let index = self.incoming_index(target.to).ok_or(PlayError::NotReady)?;
            let active = self.active.get_mut(index).ok_or(PlayError::NoActiveSlot)?;
            active.track.apply(TrackCommand::Supersede, out)?;
            self.target.as_mut().ok_or(PlayError::NotReady)?.stale = Some(pending.seq);
        }
        if let Some(pending) = self.material.back_mut() {
            pending.entry = Some(to);
        } else if let Some(target) = &mut self.target {
            target.material = Some(MaterialEntry::Held(to));
            if let Err(error) = self.enter_armed(out) {
                warn!(%error, "replacement entry waits for the next owner turn");
            }
        }
        Ok(true)
    }

    fn check_material_seek(&mut self) -> Result<(), PlayError> {
        let entry = self.material.back().map_or_else(
            || self.target?.material?.position(),
            |pending| pending.entry,
        );
        if entry.is_some() {
            return Err(PlayError::Full("material entry"));
        }
        if self.material.is_empty() && self.target.is_some_and(|target| target.playing) {
            self.check_material_room(0)?;
        }
        let incoming = self
            .active_material()
            .and_then(|target| self.incoming_index(target.to));
        let participants = [self.active_current_index(), incoming];
        if participants.into_iter().flatten().any(|index| {
            self.active
                .get_mut(index)
                .is_some_and(|active| active.track.arbitrate_tempo_custody())
        }) {
            return Err(PlayError::NotReady);
        }
        Ok(())
    }

    pub(super) fn resume_material_seek(
        &mut self,
        to: Position,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        match self.seek_to(to, out) {
            Ok(seq) => {
                self.target.as_mut().ok_or(PlayError::NotReady)?.material =
                    Some(MaterialEntry::Bound(to));
                Ok(seq)
            }
            Err(QueueError::Play(PlayError::NotReady | PlayError::Full(_))) => Ok(None),
            Err(error) => {
                self.target = None;
                Err(play_error(error))
            }
        }
    }

    pub(in crate::queue) fn start_material(
        &mut self,
        start: (TrackId, MaterialEntry),
        run: impl FnOnce(&mut Self) -> Result<Option<Seq>, QueueError>,
    ) -> Result<Option<Seq>, QueueError> {
        self.starting_material = Some(start);
        let result = run(self);
        self.starting_material = None;
        result
    }

    fn activate_material(
        &mut self,
        pending: PendingMaterial<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) {
        let id = pending.id;
        let entry = match (pending.entry, pending.replaces) {
            (Some(to), _) => MaterialEntry::Held(to),
            (None, Some(_)) => MaterialEntry::Origin,
            (None, None) => MaterialEntry::Unbound,
        };
        let result = self.start_material((id, entry), |queue| match pending.replaces {
            None => queue.replace_current_source(id, pending.source, output, out),
            Some(old) => queue.enter_queued_material((old, id), pending.source, output, out),
        });
        if let Err(error) = result {
            warn!(?id, %error, "queued material replacement cannot start");
            if pending.replaces.is_none() {
                self.tracks.fail_source(id);
            }
            self.announce(QueueEvent::TrackLoadFailed {
                id,
                failure: failure_of(&error),
                auto_skipped: false,
            });
        }
    }

    pub(in crate::queue) fn advance_material(
        &mut self,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) {
        if self.material.is_empty() || output.is_none() || self.shutdown.is_cancelled() {
            return;
        }
        let full = |out: &Outbox<'_>| out.deck_available() == 0 || out.dispatcher_available() == 0;
        for _ in 0..self.material.len() {
            if full(out) || self.material_busy() {
                return;
            }
            if let Err(error) = self.cancel_auto(out) {
                tracing::debug!(%error, "material preparation waits for dispatcher room");
                return;
            }
            if full(out) {
                return;
            }
            if let Some(pending) = self.material.pop_front() {
                self.activate_material(pending, output, out);
            }
        }
    }

    fn material_busy(&self) -> bool {
        self.pending_handover.is_some()
            || self.active_material().is_some()
            || self
                .target
                .is_some_and(|target| !target.auto && self.incoming_index(target.to).is_some())
    }

    pub(super) fn continues_source(&self, id: TrackId) -> bool {
        self.tracks.is_changing_source(id) && self.target.is_none_or(|target| !target.needs_cut())
    }

    fn enter_queued_material(
        &mut self,
        (old, id): (TrackId, TrackId),
        source: TrackSource<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let index = self
            .tracks
            .records()
            .iter()
            .position(|record| record.id == old)
            .ok_or(QueueError::UnknownTrackId(old))?;
        let playing = match self.target {
            Some(target) if target.material.is_some() => target.playing,
            _ => self.current.is_some_and(|id| self.is_entry_playing(id)),
        };
        self.remove_record(index, old, Some(id));
        self.insert_entry(id, source, Position::ZERO, Placement::At(index));
        self.request_transition(TransitionRequest::replacement(id, playing), output, out)
    }

    pub(super) fn material_floor(&self, earliest: SessionFrame) -> SessionFrame {
        let earliest = self.clock.map_or(earliest, |(_, delivery)| {
            earliest.max(self.deck.mixer.at + delivery)
        });
        let current = self.active_current_index().and_then(|i| self.active.get(i));
        match current.map(|active| active.track.snapshot().as_ref().status) {
            Some(PlayingStatus::Playing { since }) => earliest.max(since + consts::MATERIAL_DWELL),
            _ => earliest,
        }
    }

    pub(super) fn prepare_material(
        &mut self,
        index: usize,
        out: &mut Outbox<'_>,
    ) -> Result<bool, PlayError> {
        let Some(target) = self.target.filter(|target| target.material.is_some()) else {
            return Ok(true);
        };
        let earliest = self.earliest()?;
        let active = self.active.get_mut(index).ok_or(PlayError::NoActiveSlot)?;
        let track = &mut active.track;
        if let Some(to) = target.material.and_then(MaterialEntry::held) {
            if !Self::holds_position(track, to) {
                match track.seek(to, out) {
                    Ok(_) => {}
                    Err(PlayError::Full(_) | PlayError::NotReady) => return Ok(false),
                    Err(error) => {
                        self.reject_material(target.to, error, out)?;
                        return Ok(false);
                    }
                }
            }
            if let Some(target) = &mut self.target {
                target.material = Some(MaterialEntry::Bound(to));
            }
        } else if !target.needs_cut() {
            return Ok(true);
        }
        Ok(target.playing
            || track.follows_host()
            || track.entry(Bound::AtOrAfter(earliest)).is_some())
    }

    fn reject_material(
        &mut self,
        id: TrackId,
        error: PlayError,
        out: &mut Outbox<'_>,
    ) -> Result<(), PlayError> {
        let changing = self.tracks.is_changing_source(id);
        let error = QueueError::Play(error);
        self.cancel_target(out).map_err(play_error)?;
        let failure = if changing {
            self.tracks.fail_source(id);
            failure_of(&error)
        } else {
            self.tracks.fail(id, &error)
        };
        self.announce(QueueEvent::TrackLoadFailed {
            id,
            failure,
            auto_skipped: false,
        });
        Ok(())
    }

    pub(in crate::queue) fn take_load_entry(&mut self, id: TrackId) -> Option<Position> {
        let target = self.target.as_mut().filter(|target| target.to == id)?;
        let to = target.material?.held()?;
        target.material = Some(MaterialEntry::Bound(to));
        Some(to)
    }
}
