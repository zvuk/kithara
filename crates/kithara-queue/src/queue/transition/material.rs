use std::collections::VecDeque;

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
        Queue, Transition,
        command::play_error,
        slots::Role,
        types::{MaterialEntry, Placement, SeekPosition, Target},
    },
    TransitionRequest,
};
use crate::{AdvanceReason, QueueError, QueueEvent, TrackSource, consts, track::failure_of};

struct PendingMaterial<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    source: TrackSource<S>,
    entry: Option<Position>,
    replaces: Option<TrackId>,
    id: TrackId,
}

#[derive_where::derive_where(Default)]
pub(in crate::queue) struct MaterialBacklog<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pending: VecDeque<PendingMaterial<S>>,
    starting: Option<(TrackId, MaterialEntry)>,
}

impl<S> MaterialBacklog<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(in crate::queue) fn clear(&mut self) {
        self.pending.clear();
    }

    pub(in crate::queue) fn is_waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(super) fn take_start(&mut self, id: TrackId) -> Option<MaterialEntry> {
        self.starting
            .take_if(|(starting, _)| *starting == id)
            .map(|(_, entry)| entry)
    }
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
        self.material.pending.iter().any(|pending| pending.id == id)
    }

    pub(in crate::queue) fn depends_on_material(&self, id: TrackId) -> bool {
        self.active_material().is_some_and(|target| target.to == id)
            || self
                .material
                .pending
                .iter()
                .any(|pending| pending.id == id || pending.replaces == Some(id))
    }

    fn listed_material(&self) -> Option<TrackId> {
        self.material
            .pending
            .front()
            .map(|pending| pending.replaces.unwrap_or(pending.id))
            .or_else(|| self.material_owner())
    }

    fn material_owner(&self) -> Option<TrackId> {
        self.material
            .pending
            .back()
            .map(|pending| pending.id)
            .or_else(|| self.active_material().map(|target| target.to))
    }

    pub(in crate::queue) fn material_position(&self) -> Option<Position> {
        self.material
            .pending
            .iter()
            .rev()
            .find_map(|pending| pending.entry)
            .or_else(|| self.active_material()?.material?.position())
    }

    fn queue_material(
        &mut self,
        id: TrackId,
        source: TrackSource<S>,
        replaces: Option<TrackId>,
    ) -> Result<Option<Seq>, QueueError> {
        if self.material.pending.len() >= consts::MATERIAL_BACKLOG {
            return Err(PlayError::Full("material").into());
        }
        self.material.pending.push_back(PendingMaterial {
            source,
            replaces,
            id,
            entry: None,
        });
        Ok(None)
    }

    pub(in crate::queue) fn supersede_material<G>(
        &mut self,
        run: G,
    ) -> Result<Option<Seq>, QueueError>
    where
        G: FnOnce(&mut Self) -> Result<Option<Seq>, QueueError>,
    {
        let standing = self.target.map(|target| target.to);
        let result = run(self);
        if result.is_ok() || self.target.map(|target| target.to) != standing {
            self.material.pending.clear();
        }
        result
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    pub(in crate::queue) fn admit_entry_replacement(
        &mut self,
        index: usize,
        id: TrackId,
        source: TrackSource<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let old = self.tracks.records().get(index).map(|record| record.id);
        if old.is_some() && old == self.listed_material() {
            return self.queue_material(id, source, self.material_owner());
        }
        self.start_material((id, MaterialEntry::Origin), |queue| {
            queue.replace_entry(index, id, source, output, out)
        })
    }

    pub(in crate::queue) fn admit_source_replacement(
        &mut self,
        id: TrackId,
        source: TrackSource<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        if self.material_owner() == Some(id) {
            self.check_material_source(id, &source)?;
            return self.queue_material(id, source, None);
        }
        self.start_material((id, MaterialEntry::Unbound), |queue| {
            queue.replace_current_source(id, source, output, out)
        })
    }

    pub(in crate::queue) fn bind_material_seek(
        &mut self,
        to: Position,
        out: &mut Outbox<'_>,
    ) -> Result<bool, QueueError> {
        if self.material_owner().is_none() {
            return Ok(false);
        }
        let occupied = self.material.pending.back().map_or_else(
            || {
                self.target
                    .and_then(|target| target.material?.position())
                    .is_some()
            },
            |pending| pending.entry.is_some(),
        );
        if occupied {
            return Err(PlayError::Full("material entry").into());
        }
        self.refuse_material_custody()?;
        if self.pending_handover.is_some() && self.material.pending.is_empty() {
            let target = self.target.ok_or(PlayError::NotReady)?;
            let index = self.incoming_index(target.to).ok_or(PlayError::NotReady)?;
            self.active
                .get_mut(index)
                .ok_or(PlayError::NoActiveSlot)?
                .track
                .apply(TrackCommand::Supersede, out)?;
            self.target.as_mut().ok_or(PlayError::NotReady)?.stale =
                self.pending_handover.map(|pending| pending.seq);
        }
        if let Some(pending) = self.material.pending.back_mut() {
            pending.entry = Some(to);
        } else if let Some(target) = &mut self.target {
            target.material = Some(MaterialEntry::Held(to));
            if let Err(error) = self.enter_armed(out) {
                warn!(%error, "replacement entry waits for the next owner turn");
            }
        }
        Ok(true)
    }

    fn check_material_source(
        &self,
        id: TrackId,
        source: &TrackSource<S>,
    ) -> Result<(), QueueError> {
        if let Some(loader) = &self.loader {
            loader.source_config(id, source.clone())?;
        }
        Ok(())
    }

    fn refuse_material_custody(&mut self) -> Result<(), PlayError> {
        let incoming = self
            .active_material()
            .and_then(|target| self.incoming_index(target.to));
        for index in [self.active_current_index(), incoming]
            .into_iter()
            .flatten()
        {
            if self
                .active
                .get_mut(index)
                .is_some_and(|active| active.track.arbitrate_tempo_custody())
            {
                return Err(PlayError::NotReady);
            }
        }
        Ok(())
    }

    fn start_material<G>(
        &mut self,
        start: (TrackId, MaterialEntry),
        run: G,
    ) -> Result<Option<Seq>, QueueError>
    where
        G: FnOnce(&mut Self) -> Result<Option<Seq>, QueueError>,
    {
        self.material.starting = Some(start);
        let result = run(self);
        self.material.starting = None;
        result
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn activate_material(
        &mut self,
        pending: PendingMaterial<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) {
        let PendingMaterial {
            source,
            entry,
            replaces,
            id,
        } = pending;
        let entry = match (entry, replaces) {
            (Some(to), _) => MaterialEntry::Held(to),
            (None, Some(_)) => MaterialEntry::Origin,
            (None, None) => MaterialEntry::Unbound,
        };
        let result = self.start_material((id, entry), |queue| match replaces {
            None => queue.replace_current_source(id, source, output, out),
            Some(old) => queue.enter_queued_material((old, id), source, output, out),
        });
        if let Err(error) = result {
            warn!(?id, %error, "queued material replacement cannot start");
            if replaces.is_none() {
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
        if !self.material.is_waiting() || self.shutdown.is_cancelled() {
            return;
        }
        for _ in 0..self.material.pending.len() {
            if output.is_none()
                || out.deck_available() == 0
                || out.dispatcher_available() == 0
                || self.material_busy()
            {
                return;
            }
            if let Err(error) = self.cancel_auto(out) {
                tracing::debug!(%error, "material preparation waits for dispatcher room");
                return;
            }
            if out.dispatcher_available() == 0 || out.deck_available() == 0 {
                return;
            }
            if let Some(pending) = self.material.pending.pop_front() {
                self.activate_material(pending, output, out);
            }
        }
    }

    fn material_busy(&self) -> bool {
        self.pending_handover.is_some()
            || self.target.is_some_and(|target| {
                !target.auto
                    && (target.material.is_some() || self.incoming_index(target.to).is_some())
            })
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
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
        let playing = self
            .target
            .filter(|target| target.material.is_some())
            .map_or_else(
                || {
                    self.current
                        .is_some_and(|current| self.is_entry_playing(current))
                },
                |target| target.playing,
            );
        self.remove_record(index, old, Some(id));
        self.insert_entry(id, source, Position::ZERO, Placement::At(index));
        self.request_transition(
            TransitionRequest {
                at: When::Next,
                id,
                transition: Transition::None,
                reason: AdvanceReason::RemovedCurrent,
                auto: false,
                playing,
            },
            output,
            out,
        )
    }

    pub(super) fn material_floor(&self, earliest: SessionFrame) -> SessionFrame {
        let since = self
            .active_current_index()
            .and_then(|index| self.active.get(index))
            .and_then(|active| match active.track.snapshot().as_ref().status {
                PlayingStatus::Playing { since } => Some(since),
                _ => None,
            });
        since.map_or(earliest, |since| {
            earliest.max(since + consts::MATERIAL_DWELL)
        })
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
        let track = &mut self
            .active
            .get_mut(index)
            .ok_or(PlayError::NoActiveSlot)?
            .track;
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
        let track = &self.active.get(index).ok_or(PlayError::NoActiveSlot)?.track;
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
