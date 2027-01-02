use kithara_audio::AudioObserver;
use kithara_bufpool::HasPool;
use kithara_command::{Seq, When};
use kithara_events::{ScopeLabel, TrackId};
use kithara_platform::time::Duration;
use kithara_play::{
    Outbox, OutputSnapshot, PlayError, Player, PlayerConfig, Position, ResourceLoad, Slot, Track,
    TrackCommand, TrackFactory, TrackStatus as PlayingStatus,
};
use tracing::warn;

use super::{
    Queue, Transition,
    slots::{LoadState, Parked, Role},
    transition::TransitionRequest,
    types::{
        Continuation, MaterialEntry, PendingHandover, Placement, SeekPosition, extract_track_name,
    },
};
use crate::{
    AdvanceReason, NavigationState, QueueError, QueueEvent, TrackSource, TrackStatus, consts,
    loading::TrackLoad, track::TrackRecord,
};

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    pub(super) fn insert_entry(
        &mut self,
        id: TrackId,
        source: TrackSource<S>,
        position: Position,
        placement: Placement,
    ) {
        let record = TrackRecord::new(id, extract_track_name(&source), source, position);
        let records = self.tracks.records_mut();
        let index = match placement {
            Placement::Append => {
                records.push(record);
                records.len() - 1
            }
            Placement::At(index) => {
                records.insert(index, record);
                index
            }
        };
        self.navigation.insert(id, self.current);
        self.announce(QueueEvent::TrackAdded { id, index });
        self.read_analysis(id);
        self.read_beat_grid(id);
    }

    pub(super) fn arm_initial_load(
        &mut self,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) {
        if self.clock.is_none() || output.is_none() || !self.initial_load_pending() {
            return;
        }
        if let Err(error) = self.next_target(
            Transition::None,
            AdvanceReason::InitialLoad,
            When::Next,
            self.config.should_autoplay,
            output,
            out,
        ) {
            warn!(%error, "the initial load could not start");
        }
    }

    pub(super) fn replace_entry(
        &mut self,
        index: usize,
        id: TrackId,
        source: TrackSource<S>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let old = self
            .tracks
            .records()
            .get(index)
            .ok_or_else(|| QueueError::InvalidIndex {
                index,
                len: self.tracks.records().len(),
            })?
            .id;
        if self.listed_material() == Some(old) {
            return self.queue_material(id, source, self.material_owner());
        }
        self.start_material((id, MaterialEntry::Origin), |queue| {
            queue.evict_entry(index, old, Some((id, source)), output, out)
        })
    }

    pub(super) fn remove_entry(
        &mut self,
        id: TrackId,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let index = self
            .tracks
            .records()
            .iter()
            .position(|record| record.id == id)
            .ok_or(QueueError::UnknownTrackId(id))?;
        self.evict_entry(index, id, None, output, out)
    }

    fn replacement_playing(&self, id: TrackId, has_successor: bool) -> Result<bool, PlayError> {
        let playing = self.is_entry_playing(id);
        if playing && has_successor {
            self.check_material_room(0)?;
        }
        Ok(playing)
    }

    fn evict_entry(
        &mut self,
        index: usize,
        id: TrackId,
        incoming: Option<(TrackId, TrackSource<S>)>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let current = self.current == Some(id);
        let pending = self
            .pending_handover
            .filter(|pending| pending.item == id && !pending.replacement);
        let replacement = (current || pending.is_some())
            .then(|| {
                incoming
                    .as_ref()
                    .map(|(new_id, _)| *new_id)
                    .or_else(|| self.neighbor_id(index))
            })
            .flatten();
        let replaced = incoming.is_some();
        let playing = self.replacement_playing(id, replacement.is_some())?;
        let shifted = !replaced && self.current_index().is_some_and(|current| current > index);
        if self.target.is_some_and(|target| target.to == id) {
            self.cancel_target(out)?;
        }
        let (sent, removal_seq) = self.release_removed_item(id, replacement, pending, out)?;
        if !replaced && self.depends_on_material(id) {
            self.material.clear();
        }
        self.remove_record(index, id, replacement);
        if let Some((new_id, source)) = incoming {
            self.insert_entry(new_id, source, Position::ZERO, Placement::At(index));
        }
        if shifted {
            self.announce(QueueEvent::CurrentTrackChanged { id: self.current });
        }
        if let Some(replacement) = replacement.filter(|_| current || removal_seq.is_some()) {
            let request = TransitionRequest::replacement(replacement, playing);
            let entry = self.request_transition(request, output, out)?;
            if let (Some(pending), Some(seq), Some(target)) =
                (pending, removal_seq, &mut self.target)
            {
                target.continued = Some(Continuation::Removal {
                    seq,
                    handover: pending.seq,
                    slot: pending.slot,
                    applied: false,
                });
            }
            return Ok(sent.or(entry));
        }
        if replaced {
            self.arm_initial_load(output, out);
        }
        self.reap_released();
        Ok(sent)
    }

    pub(super) fn remove_record(
        &mut self,
        index: usize,
        id: TrackId,
        replacement: Option<TrackId>,
    ) {
        drop(self.tracks.remove(index));
        if self.current == Some(id) && replacement.is_none() {
            self.current = None;
            self.held_position = None;
            self.announce(QueueEvent::CurrentTrackChanged { id: None });
        }
        self.navigation.reconcile(&self.track_ids());
        self.announce(QueueEvent::TrackRemoved { id });
    }

    fn neighbor_id(&self, index: usize) -> Option<TrackId> {
        let records = self.tracks.records();
        records
            .get(index + 1)
            .or_else(|| {
                index
                    .checked_sub(1)
                    .and_then(|previous| records.get(previous))
            })
            .map(|record| record.id)
    }

    pub(super) fn is_entry_playing(&self, id: TrackId) -> bool {
        if let Some(target) = self.target.filter(|target| target.to == id) {
            return target.playing;
        }
        self.active_current_index()
            .and_then(|index| self.active.get(index))
            .is_some_and(|active| {
                let snapshot = active.track.snapshot();
                let snapshot = snapshot.as_ref();
                active.item == id
                    && snapshot
                        .pending_playing
                        .unwrap_or(matches!(snapshot.status, PlayingStatus::Playing { .. }))
            })
    }

    fn release_removed_item(
        &mut self,
        id: TrackId,
        replacement: Option<TrackId>,
        pending: Option<PendingHandover>,
        out: &mut Outbox<'_>,
    ) -> Result<(Option<Seq>, Option<Seq>), PlayError> {
        let mut sent = None;
        let mut removal_seq = None;
        for active_index in self.active.indices(|active| {
            active.item == id && !(active.role == Role::Current && replacement.is_some())
        }) {
            let pending_owner = pending.is_some_and(|pending| {
                self.active
                    .get(active_index)
                    .is_some_and(|active| active.slot == pending.slot)
                    && self.active.is_replacement(active_index) == pending.replacement
            });
            let released = self.release_track(active_index, out)?;
            sent = released.or(sent);
            if pending_owner {
                removal_seq = released;
            }
        }
        for parked in self
            .active
            .parked_iter_mut()
            .filter(|parked| parked.item == id)
        {
            sent = parked.track.apply(TrackCommand::Release, out)?.or(sent);
        }
        Ok((sent, removal_seq))
    }

    pub(super) fn clear_entries(
        &mut self,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let sent = self.release_all(out)?;
        self.material.clear();
        self.target = None;
        self.current = None;
        self.held_position = None;
        let ids = self.track_ids();
        self.tracks.clear();
        let repeat = self.navigation.repeat_mode();
        let order = self.navigation.playback_order();
        self.navigation = NavigationState::new(self.navigation.history_limit());
        self.navigation.set_repeat(repeat);
        self.navigation.set_playback_order(order, &[], None);
        for id in ids {
            self.announce(QueueEvent::TrackRemoved { id });
        }
        self.reap_released();
        Ok(sent)
    }
}

struct AcquireRequest<T> {
    seat_slot: Option<Slot>,
    taken: Option<Parked<T>>,
    id: TrackId,
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn acquire_track(
        &mut self,
        request: AcquireRequest<F::Track>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Parked<F::Track>, QueueError> {
        let AcquireRequest {
            seat_slot,
            taken,
            id,
        } = request;
        let Some(mut parked) = taken else {
            let entry = self
                .take_load_entry(id)
                .or_else(|| self.held_position.and_then(SeekPosition::held));
            let opened = self.open_track(id, seat_slot, entry, output, out)?;
            if matches!(self.held_position, Some(SeekPosition::Held(_))) {
                self.held_position = None;
            }
            return Ok(opened);
        };
        let result: Result<(), PlayError> = (|| {
            if let Some(to) = self.held_position.and_then(SeekPosition::held)
                && !matches!(parked.load, Some(LoadState::Opening(_)))
            {
                if !Self::holds_position(&parked.track, to) {
                    parked.track.apply(TrackCommand::Seek { to }, out)?;
                }
                self.held_position = None;
            }
            if let Some(slot) = seat_slot {
                parked.track.apply(
                    TrackCommand::Seat {
                        slot,
                        at: When::Next,
                    },
                    out,
                )?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            if let Err(release_error) = parked.track.apply(TrackCommand::Release, out) {
                if seat_slot.is_some() {
                    warn!(error = %release_error, "a refused background seat waits to release");
                } else {
                    warn!(error = %release_error, "a refused background seek waits to release");
                }
            }
            self.active.park(parked);
            return Err(error.into());
        }
        Ok(parked)
    }

    fn evict_for(
        &mut self,
        id: TrackId,
        role: Role,
        taken: Option<Parked<F::Track>>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let staging = (|| {
            if let Some(index) = self.active.replacement_index() {
                self.release_track(index, out)?;
                self.reap_released();
            }
            let victim = if self.tracks.is_changing_source(id) {
                self.active_current_index()
            } else {
                self.active.quietest(&self.deck.mixer, |_| true)
            };
            let victim = victim.ok_or_else(|| PlayError::InvalidConfiguration {
                reason: "a mixer must have at least one slot".into(),
            })?;
            Ok::<_, QueueError>(
                self.active
                    .get(victim)
                    .ok_or(QueueError::NotReady(id))?
                    .slot,
            )
        })();
        let slot = match staging {
            Ok(slot) => slot,
            Err(error) => {
                if let Some(parked) = taken {
                    self.active.park(parked);
                }
                return Err(error);
            }
        };
        let opened = self.acquire_track(
            AcquireRequest {
                seat_slot: None,
                taken,
                id,
            },
            output,
            out,
        )?;
        let seq = opened.load.map(LoadState::seq);
        self.active.stage(opened.into_active(slot, role));
        Ok(seq)
    }

    pub(super) fn load_track(
        &mut self,
        id: TrackId,
        role: Role,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, QueueError> {
        let reusable_current = self.pending_handover.is_some()
            && self.current == Some(id)
            && self
                .target
                .is_some_and(|target| !target.auto && target.to == id);
        if let Some(index) = self.active.position(|active| {
            active.item == id
                && (matches!(active.role, Role::Incoming | Role::Preloaded)
                    || (reusable_current
                        && active.role == Role::Current
                        && matches!(
                            active.track.snapshot().as_ref().status,
                            PlayingStatus::Loaded
                                | PlayingStatus::Paused { .. }
                                | PlayingStatus::Playing { .. }
                                | PlayingStatus::Faded { .. }
                        )))
        }) {
            let active = self.active.get_mut(index).ok_or(QueueError::NotReady(id))?;
            if active.role != Role::Current {
                active.role = role;
            }
            return Ok(active.load.map(LoadState::seq));
        }
        if self
            .tracks
            .records()
            .iter()
            .any(|record| record.id == id && record.status == TrackStatus::Consumed)
        {
            self.tracks.set_status(id, TrackStatus::Pending);
        }
        if out.deck_available() == 0 {
            return Err(PlayError::Full("deck").into());
        }
        let taken = self
            .active
            .parked_position(|parked| {
                parked.item == id
                    && !matches!(
                        parked.track.snapshot().as_ref().status,
                        PlayingStatus::Failed { .. } | PlayingStatus::Released
                    )
            })
            .map(|index| self.active.take_parked(index));
        let Some(slot) = self.active.free_slot() else {
            return self.evict_for(id, role, taken, output, out);
        };
        let opened = self.acquire_track(
            AcquireRequest {
                seat_slot: Some(slot),
                taken,
                id,
            },
            output,
            out,
        )?;
        let seq = opened.load.map(LoadState::seq);
        self.active.push(opened.into_active(slot, role));
        Ok(seq)
    }

    fn open_track(
        &mut self,
        id: TrackId,
        slot: Option<Slot>,
        held_position: Option<Position>,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<Parked<F::Track>, QueueError> {
        if out.dispatcher_available() == 0 {
            return Err(PlayError::Full("dispatcher").into());
        }
        let (source, initial_position) = self
            .tracks
            .load_spec(id)
            .ok_or(QueueError::UnknownTrackId(id))?;
        let position = held_position.unwrap_or(initial_position);
        let observer = self
            .tracks
            .observer(id)
            .ok_or(QueueError::UnknownTrackId(id))?;
        let settings = self
            .current_track()
            .map_or(self.config.track, Track::projected);
        let mut track = self.config.factory.track(PlayerConfig {
            item: id,
            slot,
            settings,
        })?;
        let output = output.ok_or(PlayError::NotReady)?;
        let (item, load, signal_origin) = self.start_load(id, source, observer, output)?;
        let seq = track.apply(TrackCommand::Load { item, position }, out)?;
        self.tracks.begin_load(id, load);
        Ok(Parked {
            item: id,
            signal_origin,
            track,
            load: seq.map(LoadState::Opening),
        })
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn start_load(
        &self,
        id: TrackId,
        source: TrackSource<S>,
        observer: Box<dyn AudioObserver>,
        output: &OutputSnapshot,
    ) -> Result<(ResourceLoad, TrackLoad, u64), QueueError> {
        match source {
            TrackSource::Opener { open, .. } => {
                let prep = self.config.prep.as_ref().ok_or(PlayError::NotReady)?;
                let bus = prep.bus.scoped_labeled(ScopeLabel {
                    track: Some(id),
                    ..ScopeLabel::default()
                });
                let origin = bus.id();
                let (item, token) =
                    prep.prepare_opener(output, bus, observer, move |request| open(request))?;
                Ok((item, TrackLoad::from(token), origin))
            }
            #[cfg(feature = "sources")]
            source => {
                let loader =
                    self.loader
                        .as_ref()
                        .ok_or_else(|| PlayError::InvalidConfiguration {
                            reason: "a hosted queue requires resource preparation".into(),
                        })?;
                if let Some(target) = loader.prefetch_target(id, source.clone()) {
                    loader.prefetch.take_over(&target.key);
                }
                loader.start(id, source, observer, output)
            }
        }
    }

    #[cfg(not(feature = "sources"))]
    pub(super) fn commit_staged_source(&mut self, id: TrackId, duration: Option<Duration>) -> bool {
        self.tracks.commit_source(id, duration)
    }

    /// Restart only the reads whose requests changed with the source.
    #[cfg(feature = "sources")]
    pub(super) fn commit_staged_source(&mut self, id: TrackId, duration: Option<Duration>) -> bool {
        let request = self.tracks.analysis_request(id);
        let grid = self.tracks.beat_grid_request(id);
        let changed = self.tracks.commit_source(id, duration);
        if changed && self.tracks.analysis_request(id) != request {
            self.read_analysis(id);
        }
        if changed && self.tracks.beat_grid_request(id) != grid {
            self.read_beat_grid(id);
        }
        changed
    }

    #[cfg(feature = "sources")]
    pub(super) fn read_analysis(&mut self, id: TrackId) {
        let Some(read) = self.tracks.begin_analysis(id, &self.shutdown) else {
            return;
        };
        let number = read.number;
        let started = self
            .loader
            .as_ref()
            .ok_or(QueueError::NoRuntime)
            .and_then(|loader| loader.read_analysis(read));
        if let Err(error) = started {
            warn!(?id, %error, "the track's analysis document cannot be read");
            self.tracks.place_analysis(id, number, None);
        }
    }

    #[cfg(not(feature = "sources"))]
    pub(super) fn read_analysis(&mut self, _id: TrackId) {}

    #[cfg(feature = "sources")]
    fn read_beat_grid(&mut self, id: TrackId) {
        let Some(read) = self.tracks.begin_beat_grid(id, &self.shutdown) else {
            return;
        };
        let number = read.number;
        let started = self
            .loader
            .as_ref()
            .ok_or(QueueError::NoRuntime)
            .and_then(|loader| loader.read_beat_grid(read));
        if let Err(error) = started {
            self.tracks
                .place_beat_grid(id, number, Err(error.to_string()));
        }
    }

    #[cfg(not(feature = "sources"))]
    fn read_beat_grid(&mut self, _id: TrackId) {}
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    F: TrackFactory,
{
    pub(super) fn release_track(
        &mut self,
        index: usize,
        out: &mut Outbox<'_>,
    ) -> Result<Option<Seq>, PlayError> {
        let replacement = self.active.is_replacement(index);
        let active = self.active.get_mut(index).ok_or(PlayError::NoActiveSlot)?;
        let sent = active.track.apply(TrackCommand::Release, out)?;
        let slot = active.slot;
        active.role = Role::Leaving;
        if !replacement {
            self.active.clear_fade(slot);
        }
        Ok(sent)
    }

    pub(super) fn release_all(&mut self, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        let detach = self.active.iter().any(|active| active.track.attached());
        let dispatcher = self
            .active
            .tracks()
            .filter(|track| {
                !track.attached() && !track.source_closed() && track.source_request().is_none()
            })
            .count();
        if detach && out.deck_available() == 0 {
            return Err(PlayError::Full("deck"));
        }
        if out.dispatcher_available() < dispatcher {
            return Err(PlayError::Full("dispatcher"));
        }
        let mut release = |out: &mut Outbox<'_>| {
            for active in self.active.iter_mut() {
                active.track.apply(TrackCommand::Release, out)?;
            }
            for parked in self.active.parked_iter_mut() {
                parked.track.apply(TrackCommand::Release, out)?;
            }
            Ok::<(), PlayError>(())
        };
        let sent = if detach {
            out.together(When::Next, release)?.1
        } else {
            release(out)?;
            None
        };
        for active in self.active.iter_mut() {
            active.role = Role::Leaving;
        }
        Ok(sent)
    }

    pub(super) fn close_tracks(&mut self, out: &mut Outbox<'_>) -> Result<Option<Seq>, PlayError> {
        let sent = self.release_all(out)?;
        self.material.clear();
        self.target = None;
        self.shutdown.cancel();
        self.deck.meter_activation = None;
        self.reconcile_output_meter(out);
        self.tracks.cancel_loads();
        self.reap_released();
        Ok(sent)
    }

    pub(super) fn reap_released(&mut self) {
        for index in (0..self.active.parked_len()).rev() {
            if self.active.parked_get_mut(index).is_some_and(|parked| {
                parked.track.snapshot().as_ref().status == PlayingStatus::Released
                    && parked.track.source_closed()
                    && !matches!(parked.load, Some(LoadState::Opening(_)))
            }) {
                self.active.take_parked(index);
            }
        }
        for index in self
            .active
            .indices(|active| {
                active.track.snapshot().as_ref().status == PlayingStatus::Released
                    && !matches!(active.load, Some(LoadState::Opening(_)))
                    && self
                        .pending_handover
                        .is_none_or(|pending| pending.item != active.item)
            })
            .into_iter()
            .rev()
        {
            let active = self.active.remove(index);
            if !active.track.source_closed() {
                self.active.park(Parked {
                    item: active.item,
                    signal_origin: active.signal_origin,
                    track: active.track,
                    load: active.load,
                });
            }
            if active.role == Role::Leaving
                && self.current == Some(active.item)
                && self.active_current_index().is_none()
            {
                self.current = None;
                self.announce(QueueEvent::CurrentTrackChanged { id: None });
            }
        }
    }

    #[cfg(feature = "sources")]
    fn update_prefetch(&mut self) {
        let ids = self.track_ids();
        let mut cursor = self.navigation_cursor();
        let mut upcoming: Vec<TrackId> = Vec::new();
        for _ in 0..2 {
            let Some(id) = self.navigation.next(&ids, cursor, false, false) else {
                break;
            };
            if upcoming.contains(&id) {
                break;
            }
            upcoming.push(id);
            cursor = Some(id);
        }
        let Some(loader) = &self.loader else {
            return;
        };
        let targets = upcoming
            .into_iter()
            .filter_map(|id| {
                self.tracks
                    .load_spec(id)
                    .and_then(|(source, _)| loader.prefetch_target(id, source))
            })
            .collect();
        let active_keys: Vec<_> = self
            .active
            .iter()
            .map(|active| active.item)
            .chain(self.active.parked_iter().map(|parked| parked.item))
            .filter_map(|id| {
                self.tracks
                    .load_spec(id)
                    .and_then(|(source, _)| loader.prefetch_target(id, source))
            })
            .map(|target| target.key)
            .collect();
        loader.prefetch.release(&active_keys);
        loader.prefetch.update(targets);
    }

    #[cfg(not(feature = "sources"))]
    fn update_prefetch(&mut self) {}

    #[kithara_test_utils::kithara::hang_watchdog]
    pub(super) fn pump_loads(&mut self, output: Option<&OutputSnapshot>, out: &mut Outbox<'_>) {
        if self.shutdown.is_cancelled() || output.is_none() {
            return;
        }
        self.update_prefetch();
        while self.active.parked_len() < self.config.max_concurrent_loads.get()
            && out.dispatcher_available() > consts::SELECT_DISPATCH_RESERVE
        {
            hang_tick!();
            let Some(id) = self
                .tracks
                .records()
                .iter()
                .find(|record| record.status == TrackStatus::Pending)
                .map(|record| record.id)
            else {
                break;
            };
            match self.open_track(id, None, None, output, out) {
                Ok(opened) => self.active.park(opened),
                Err(QueueError::Play(PlayError::Full(_) | PlayError::Closed)) => break,
                Err(error) => {
                    let failure = self.tracks.fail(id, &error);
                    self.announce(QueueEvent::TrackLoadFailed {
                        id,
                        failure,
                        auto_skipped: false,
                    });
                }
            }
            hang_reset!();
        }
    }

    pub(super) fn reopen_requested_load(
        &mut self,
        index: usize,
        output: Option<&OutputSnapshot>,
        out: &mut Outbox<'_>,
    ) -> Result<(), QueueError> {
        let active = self.active.get(index).ok_or(PlayError::NoActiveSlot)?;
        let id = active.item;
        let position = active.track.snapshot().as_ref().position;
        let (source, _) = self
            .tracks
            .load_spec(id)
            .ok_or(QueueError::UnknownTrackId(id))?;
        let observer = self
            .tracks
            .observer(id)
            .ok_or(QueueError::UnknownTrackId(id))?;
        let output = output.ok_or(PlayError::NotReady)?;
        let (item, load, signal_origin) = self.start_load(id, source, observer, output)?;
        let active = self.active.get_mut(index).ok_or(PlayError::NoActiveSlot)?;
        let seq = active
            .track
            .apply(TrackCommand::Load { item, position }, out)?;
        active.signal_origin = signal_origin;
        active.load = seq.map(LoadState::Opening);
        self.tracks.begin_load(id, load);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use kithara_assets::{AssetStore, StorageBackend};
    use kithara_host::{Host, HostConfig, HostOwned};
    use kithara_platform::{
        time::{self, Duration},
        tokio::task::spawn_blocking,
    };
    use kithara_play::{
        DeckEvent, HostedDeck, PlayWorker, PlayWorkerConfig, ResourcePrep, Slot, SourceFailure,
        SourceFailureKind, TrackReceipt,
    };
    use kithara_test_utils::kithara;
    #[cfg(not(target_arch = "wasm32"))]
    use kithara_test_utils::off_thread::OffThread;
    use kithara_worker::Worker;

    use super::*;
    use crate::{
        QueueConfig, QueueControl,
        event::QueueEvent,
        queue::{
            QueueCommand,
            state::tests::{
                WorkerOwner, apply, make_queue, wait_for_queue_event, with_outbox, worker_owner,
            },
        },
        test_pools::{TestPools, pools},
    };

    #[cfg(not(target_arch = "wasm32"))]
    type QueueHost = OffThread<Host<TestPools>>;
    #[cfg(target_arch = "wasm32")]
    type QueueHost = Host<TestPools>;

    fn insert_queue(worker: &Worker, host: &mut Host<TestPools>) -> HostOwned<Queue<TestPools>> {
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(
                PlayWorkerConfig::builder(pools())
                    .worker(worker.clone())
                    .build(),
            ))
            .build();
        let config = QueueConfig::builder()
            .prep(prep)
            .store(
                AssetStore::builder(pools())
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .build();
        host.insert(Queue::new(config))
            .expect("insert fixture queue")
    }

    #[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
    #[kithara::flash(io)]
    async fn hosted_queue(worker: &Worker) -> (HostOwned<Queue<TestPools>>, QueueHost) {
        hang_tick!();
        let worker = worker.clone();
        let fixture = time::timeout(__hang_detector.remaining(), async move {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let host = OffThread::spawn("queue-lifecycle-host", || {
                    Host::new(HostConfig::offline(pools()).build())
                })
                .await
                .expect("fixture offline Host");
                let queue = host.call(move |host| insert_queue(&worker, host)).await;
                (queue, host)
            }
            #[cfg(target_arch = "wasm32")]
            {
                spawn_blocking(move || {
                    let mut host = Host::new(HostConfig::offline(pools()).build())
                        .expect("fixture offline Host");
                    let queue = insert_queue(&worker, &mut host);
                    (queue, host)
                })
                .await
                .expect("create queue on the blocking test worker")
            }
        })
        .await;
        hang_tick!();
        let fixture = fixture.expect("queue fixture initializes within its liveness budget");
        hang_reset!();
        fixture
    }

    #[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
    #[kithara::flash(io)]
    async fn close_host(host: QueueHost) {
        hang_tick!();
        let closed = time::timeout(__hang_detector.remaining(), async move {
            #[cfg(not(target_arch = "wasm32"))]
            host.close().await;
            #[cfg(target_arch = "wasm32")]
            drop(host);
        })
        .await;
        hang_tick!();
        closed.expect("queue Host teardown completes within its liveness budget");
        hang_reset!();
    }

    #[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
    #[kithara::flash(io)]
    async fn command<R: Send + 'static>(
        queue: &QueueControl<TestPools>,
        run: impl FnOnce(QueueControl<TestPools>) -> R + Send + 'static,
    ) -> R {
        let control = queue.clone();
        hang_tick!();
        let answer = time::timeout(
            __hang_detector.remaining(),
            spawn_blocking(move || run(control)),
        )
        .await;
        hang_tick!();
        let answer = answer
            .expect("queue command completes within its liveness budget")
            .expect("queue command worker must not panic");
        hang_reset!();
        answer
    }

    async fn append(queue: &QueueControl<TestPools>, source: &str) -> TrackId {
        let source = source.to_owned();
        command(queue, move |control| {
            control
                .append(source)
                .expect("BUG: open queue must accept a track")
        })
        .await
    }

    #[kithara::test(tokio)]
    async fn len_is_empty_reflect_append(#[by_ref] worker_owner: &WorkerOwner) {
        let (queue, host) = hosted_queue(&worker_owner.0).await;
        assert!(queue.is_empty());
        let _ = append(&queue, "https://example.com/a.mp3").await;
        let _ = append(&queue, "https://example.com/b.mp3").await;
        assert_eq!(queue.len(), 2);
        close_host(host).await;
    }

    #[kithara::test(tokio)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
    async fn append_returns_monotonic_ids_and_emits_track_added(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let (queue, host) = hosted_queue(&worker_owner.0).await;
        let mut rx = queue.subscribe();
        let a = append(&queue, "https://example.com/a.mp3").await;
        let b = append(&queue, "https://example.com/b.mp3").await;
        assert_ne!(a, b);
        assert!(a.as_u64() < b.as_u64());

        let mut seen = 0;
        while wait_for_queue_event(
            &mut rx,
            |ev| matches!(ev, QueueEvent::TrackAdded { .. }),
            200,
        )
        .await
        {
            hang_tick!();
            seen += 1;
            hang_reset!();
            if seen == 2 {
                break;
            }
        }
        assert_eq!(seen, 2);
        close_host(host).await;
    }

    #[kithara::test(tokio)]
    async fn remove_drops_from_queue_and_emits(#[by_ref] worker_owner: &WorkerOwner) {
        let (queue, host) = hosted_queue(&worker_owner.0).await;
        let a = append(&queue, "https://example.com/a.mp3").await;
        let _b = append(&queue, "https://example.com/b.mp3").await;
        let mut rx = queue.subscribe();

        command(&queue, move |control| control.remove(a))
            .await
            .expect("BUG: just-appended track must be removable");
        assert_eq!(queue.len(), 1);
        let saw_removed = wait_for_queue_event(
            &mut rx,
            |ev| matches!(ev, QueueEvent::TrackRemoved { id } if id == &a),
            300,
        )
        .await;
        assert!(saw_removed);
        close_host(host).await;
    }

    #[kithara::test(tokio)]
    async fn clear_empties_queue(#[by_ref] worker_owner: &WorkerOwner) {
        let (queue, host) = hosted_queue(&worker_owner.0).await;
        let _a = append(&queue, "https://example.com/a.mp3").await;
        let _b = append(&queue, "https://example.com/b.mp3").await;
        assert_eq!(queue.len(), 2);
        command(&queue, |control| control.clear())
            .await
            .expect("the idle deck takes the clear");
        assert_eq!(queue.len(), 0);
        close_host(host).await;
    }

    #[kithara::test(tokio)]
    async fn clear_discards_old_eof_before_reinsert(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let old = TrackId::allocate();
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Append {
                position: Position::ZERO,
                id: old,
                source: "https://example.com/old.mp3".into(),
            },
        )
        .expect("open queue accepts a track");
        queue.current = Some(old);
        let ended = DeckEvent::Ended {
            slot: Slot::new(0),
            at: kithara_signal::SessionFrame::new(0),
        };

        apply(&mut queue, &mut rig, QueueCommand::RemoveAll)
            .expect("the idle deck takes the clear");
        let replacement = TrackId::allocate();
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Append {
                position: Position::ZERO,
                id: replacement,
                source: "https://example.com/replacement.mp3".into(),
            },
        )
        .expect("open queue accepts a replacement track");
        queue.current = Some(replacement);
        with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            HostedDeck::settle(queue, TrackReceipt::Event(ended), pass, out);
            HostedDeck::tick(queue, pass, out);
        });

        assert_eq!(
            queue.control().current().map(|entry| entry.id),
            Some(replacement),
            "an EOF queued before clear must not end the replacement queue"
        );
    }

    #[kithara::test(tokio)]
    async fn set_tracks_replaces_queue(#[by_ref] worker_owner: &WorkerOwner) {
        let (queue, host) = hosted_queue(&worker_owner.0).await;
        let _a = append(&queue, "https://example.com/a.mp3").await;
        command(&queue, |control| {
            control.set_tracks(
                [
                    "https://example.com/1.mp3",
                    "https://example.com/2.mp3",
                    "https://example.com/3.mp3",
                ]
                .map(TrackSource::from),
            )
        })
        .await
        .expect("the idle deck takes the clear");
        assert_eq!(queue.len(), 3);
        close_host(host).await;
    }

    #[kithara::test(tokio)]
    async fn insert_after_id_places_next(#[by_ref] worker_owner: &WorkerOwner) {
        let (queue, host) = hosted_queue(&worker_owner.0).await;
        let a = append(&queue, "https://example.com/a.mp3").await;
        let b = append(&queue, "https://example.com/b.mp3").await;
        let mid = command(&queue, move |control| {
            control.insert("https://example.com/mid.mp3", Some(a))
        })
        .await
        .expect("BUG: insert relative to existing track");
        let snapshot = queue.tracks();
        let ids: Vec<TrackId> = snapshot.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![a, mid, b]);
        close_host(host).await;
    }

    #[kithara::test(tokio)]
    async fn track_source_is_keyed_by_id_across_removal(#[by_ref] worker_owner: &WorkerOwner) {
        let (queue, host) = hosted_queue(&worker_owner.0).await;
        let a = append(&queue, "https://example.com/a.mp3").await;
        let b = append(&queue, "https://example.com/b.mp3").await;

        assert_eq!(
            queue
                .track_source(a)
                .and_then(|s| s.uri().map(str::to_string)),
            Some("https://example.com/a.mp3".to_string()),
            "source resolves by identity"
        );

        command(&queue, move |control| control.remove(a))
            .await
            .expect("BUG: remove existing track");
        assert!(
            queue.track_source(a).is_none(),
            "removed track has no source"
        );
        assert_eq!(
            queue
                .track_source(b)
                .and_then(|s| s.uri().map(str::to_string)),
            Some("https://example.com/b.mp3".to_string()),
            "surviving track still resolves to its own source by id"
        );
        close_host(host).await;
    }

    #[kithara::test(tokio)]
    async fn begin_dedupes_live_attempt(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        queue.insert_entry(
            TrackId(1),
            concat!(env!("CARGO_MANIFEST_DIR"), "/missing.wav").into(),
            Position::ZERO,
            Placement::Append,
        );
        let first = with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            queue.load_track(TrackId(1), Role::Preloaded, Some(pass.output), out)
        })
        .expect("first load")
        .expect("new load has a sequence");
        let second = with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            queue.load_track(TrackId(1), Role::Preloaded, Some(pass.output), out)
        })
        .expect("duplicate load reuses the open");
        assert_eq!(second, Some(first));
        assert_eq!(queue.active.iter().count(), 1);
        assert_eq!(
            rig.open(Err(kithara_play::LoadRefusal::Cancelled))
                .expect("one open")
                .seq(),
            first
        );
        assert!(
            rig.open(Err(kithara_play::LoadRefusal::Cancelled))
                .is_none(),
            "no duplicate open"
        );
    }

    #[kithara::test(tokio)]
    async fn selection_reflects_only_the_requested_live_attempt(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        for id in [TrackId(1), TrackId(2)] {
            queue.insert_entry(
                id,
                concat!(env!("CARGO_MANIFEST_DIR"), "/missing.wav").into(),
                Position::ZERO,
                Placement::Append,
            );
        }
        assert!(!queue.target.is_some_and(|target| target.to == TrackId(1)));
        assert!(
            with_outbox(&mut queue, &mut rig, |queue, pass, out| {
                queue.load_track(TrackId(1), Role::Preloaded, Some(pass.output), out)
            })
            .expect("prefetch")
            .is_some()
        );
        assert!(
            apply(
                &mut queue,
                &mut rig,
                QueueCommand::Select {
                    id: TrackId(2),
                    transition: Transition::None,
                }
            )
            .expect("selected load")
            .is_some()
        );
        assert!(!queue.target.is_some_and(|target| target.to == TrackId(1)));
        assert!(queue.target.is_some_and(|target| target.to == TrackId(2)));
        assert!(
            queue
                .active
                .iter()
                .any(|active| active.item == TrackId(1) && active.role == Role::Preloaded)
        );
        assert!(
            queue
                .active
                .iter()
                .any(|active| active.item == TrackId(2) && active.role == Role::Incoming)
        );
    }

    #[kithara::test(tokio)]
    async fn promote_waiting_reuses_its_open_and_preserves_its_claim(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        queue.insert_entry(
            TrackId(1),
            concat!(env!("CARGO_MANIFEST_DIR"), "/missing.wav").into(),
            Position::ZERO,
            Placement::Append,
        );
        let queued = with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            queue.load_track(TrackId(1), Role::Preloaded, Some(pass.output), out)
        })
        .expect("queued preload")
        .expect("open sequence");
        let token = queue.tracks.records()[0]
            .load
            .as_ref()
            .expect("queued load")
            .token()
            .clone();
        let parked = queue.tracks.records()[0]
            .load
            .as_ref()
            .expect("queued load")
            .watch()
            .clone();
        let promoted = apply(
            &mut queue,
            &mut rig,
            QueueCommand::Select {
                id: TrackId(1),
                transition: Transition::None,
            },
        )
        .expect("select promotes the queued preload");
        assert!(
            !token.is_cancelled(),
            "promotion preserves the original load"
        );
        assert!(
            !parked.is_cancelled(),
            "the original attempt retains its claim"
        );
        let replacement = queue.tracks.records()[0]
            .load
            .as_ref()
            .expect("promoted load");
        assert!(
            !replacement.watch().is_cancelled(),
            "the promoted attempt owns its claim"
        );
        assert!(!replacement.token().is_cancelled());
        assert_eq!(promoted, Some(queued));
        assert!(queue.incoming_index(TrackId(1)).is_some());
        assert!(
            !queue
                .active
                .iter()
                .any(|active| active.role == Role::Preloaded)
        );
        assert_eq!(
            rig.open(Err(kithara_play::LoadRefusal::Cancelled))
                .expect("original open")
                .seq(),
            queued
        );
        assert!(
            rig.open(Err(kithara_play::LoadRefusal::Cancelled))
                .is_none(),
            "promotion must not open another source"
        );
    }

    #[kithara::test(tokio)]
    async fn promote_keeps_attempt_holding_permit(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        queue.insert_entry(
            TrackId(1),
            concat!(env!("CARGO_MANIFEST_DIR"), "/missing.wav").into(),
            Position::ZERO,
            Placement::Append,
        );
        let first = with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            queue.load_track(TrackId(1), Role::Preloaded, Some(pass.output), out)
        })
        .expect("preloaded open")
        .expect("open sequence");
        rig.opens.drain();
        let token = queue.tracks.records()[0]
            .load
            .as_ref()
            .expect("admitted load")
            .token()
            .clone();
        let promoted = apply(
            &mut queue,
            &mut rig,
            QueueCommand::Select {
                id: TrackId(1),
                transition: Transition::None,
            },
        )
        .expect("promote admitted open");
        assert_eq!(
            promoted,
            Some(first),
            "an attempt past the permit gate keeps its download"
        );
        assert!(!token.is_cancelled());
        assert_eq!(queue.active.iter().count(), 1);
        assert_eq!(
            rig.open(Err(kithara_play::LoadRefusal::Cancelled))
                .expect("one open")
                .seq(),
            first
        );
        assert!(
            rig.open(Err(kithara_play::LoadRefusal::Cancelled))
                .is_none()
        );
    }

    #[kithara::test]
    fn promote_vacant_is_noop(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        queue.insert_entry(
            TrackId(1),
            concat!(env!("CARGO_MANIFEST_DIR"), "/missing.wav").into(),
            Position::ZERO,
            Placement::Append,
        );
        assert!(
            with_outbox(&mut queue, &mut rig, |queue, _, out| {
                queue.transition_loaded(out)
            })
            .expect("no transition to promote")
            .is_none()
        );
        assert!(queue.tracks.records()[0].load.is_none());
        assert_eq!(queue.active.iter().count(), 0);
        assert!(
            rig.open(Err(kithara_play::LoadRefusal::Cancelled))
                .is_none()
        );
    }

    #[kithara::test]
    fn config_failure_without_runtime_updates_tracks_synchronously(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        use kithara_events::Envelope;

        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let source: TrackSource<TestPools> = "not a url".into();
        for id in [TrackId(42), TrackId(43)] {
            queue.insert_entry(id, source.clone(), Position::ZERO, Placement::Append);
        }
        queue.publish();
        let output = kithara_play::mock::output(None).get();
        let Err(expected) = queue.loader.as_ref().expect("loader").prepare_source(
            TrackId(42),
            source,
            &output,
            Box::new(kithara_audio::AudioObserverSlot::default().relay()),
        ) else {
            panic!("fixture source must be rejected");
        };
        assert!(matches!(expected, QueueError::InvalidUrl(_)));
        let expected_failure = SourceFailure::new(SourceFailureKind::Other, expected.to_string());
        let mut events = queue.subscribe::<QueueEvent>();
        for (index, id) in [TrackId(42), TrackId(43)].into_iter().enumerate() {
            assert!(matches!(
                with_outbox(&mut queue, &mut rig, |queue, pass, out| {
                    queue.request_transition(
                        TransitionRequest {
                            at: When::Next,
                            id,
                            transition: Transition::None,
                            reason: AdvanceReason::UserSelect,
                            auto: false,
                            playing: true,
                        },
                        Some(pass.output),
                        out,
                    )
                }),
                Err(QueueError::InvalidUrl(_))
            ));
            assert_eq!(
                queue.tracks.records()[index].status,
                TrackStatus::Failed(expected_failure.clone())
            );
            queue.publish();
            assert!(matches!(events.try_recv(), Ok(Envelope {
                event: QueueEvent::TrackStatusChanged { id: changed, status }, ..
            }) if changed == id && status == TrackStatus::Failed(expected_failure.clone())));
            assert!(matches!(
                events.try_recv(),
                Ok(Envelope {
                    event: QueueEvent::UpcomingChanged,
                    ..
                })
            ));
        }
        assert!(
            events.try_recv().is_err(),
            "config failure must not emit Loading"
        );
    }

    #[kithara::test]
    fn initial_load_output_demand_ignores_failed_and_cancelled_entries(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let (mut queue, _rig) = make_queue(&worker_owner.0);
        queue.clock = None;
        let id = TrackId::allocate();
        queue.insert_entry(
            id,
            TrackSource::Uri("file:///unopened.wav".to_owned()),
            Position::ZERO,
            Placement::Append,
        );
        assert!(queue.initial_load_pending());
        assert!(queue.wants_output());
        for status in [
            TrackStatus::Failed(SourceFailure::new(
                SourceFailureKind::Other,
                "fixture failure",
            )),
            TrackStatus::Cancelled,
        ] {
            queue.tracks.records_mut()[0].status = status;
            assert!(!queue.initial_load_pending());
            assert!(!queue.wants_output());
        }
        queue.tracks.records_mut()[0].status = TrackStatus::Pending;
        assert!(queue.initial_load_pending());
        assert!(queue.wants_output());
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod analysis_tests {
    use std::num::NonZeroU32;

    use axum::{Router, http::StatusCode, routing::get};
    use bytes::Bytes;
    use kithara_analysis::{
        AnalysisToken, BeatArtifact, BeatSnapshot, BeatState, JsonFields, KeyEstimate, Mode,
        MusicalKey, PitchClass, TrackAnalysis,
    };
    use kithara_assets::AssetStore;
    use kithara_audio::{AudioObserver, AudioObserverSlot};
    use kithara_download::{Downloader, DownloaderConfig};
    use kithara_events::EventReceiver;
    use kithara_net::{HttpClient, NetOptions};
    use kithara_platform::{
        CancelToken,
        sync::{Arc, Mutex},
        time::{WallInstant, sleep},
        tokio::{runtime::Handle, sync::watch},
    };
    use kithara_play::{
        AnalysisFormat, AnalysisSource, ArtifactState, MAX_ARTIFACT_BYTES, ResourceConfig,
        ResourceSrc, mock, mock::DeckRig,
    };
    use kithara_test_utils::{TestHttpServer, TestTempDir, kithara, temp_dir};

    use super::*;
    use crate::{
        loading::LoadReport,
        queue::{
            QueueCommand,
            state::tests::{WorkerOwner, apply, make_queue, make_store, with_outbox, worker_owner},
        },
        test_pools::{TestPools, pools},
    };

    fn document(revision: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        TrackAnalysis::builder()
            .token(AnalysisToken::from("served"))
            .source_sample_rate(NonZeroU32::new(44_100).expect("BUG: non-zero rate"))
            .media_origin(Duration::ZERO)
            .extent(44_100)
            .settled(true)
            .revision(revision)
            .build()
            .write_to(&mut bytes)
            .expect("BUG: a small snapshot encodes");
        bytes
    }

    #[derive(Clone)]
    struct Latch(watch::Sender<bool>);

    impl Latch {
        fn closed() -> Self {
            Self(watch::channel(false).0)
        }

        fn open(&self) {
            self.0.send_replace(true);
        }

        async fn opened(&self) {
            let mut rx = self.0.subscribe();
            assert!(
                rx.wait_for(|open| *open).await.is_ok(),
                "BUG: the latch outlives its waiters"
            );
        }
    }

    struct Served {
        server: TestHttpServer,
        seen: Arc<Mutex<Vec<&'static str>>>,
        arrived: Latch,
        release: Latch,
    }

    impl Served {
        async fn new() -> Self {
            let seen: Arc<Mutex<Vec<&'static str>>> = Arc::default();
            let (arrived, release) = (Latch::closed(), Latch::closed());
            let at_once = |name: &'static str, revision: u64| {
                let seen = Arc::clone(&seen);
                get(move || {
                    seen.lock().push(name);
                    async move { document(revision) }
                })
            };
            let held = {
                let (seen, arrived, release) =
                    (Arc::clone(&seen), arrived.clone(), release.clone());
                get(move || {
                    seen.lock().push("held");
                    arrived.open();
                    let release = release.clone();
                    async move {
                        release.opened().await;
                        document(9)
                    }
                })
            };
            let missing = {
                let seen = Arc::clone(&seen);
                get(move || {
                    seen.lock().push("missing");
                    async { StatusCode::NOT_FOUND }
                })
            };
            let router = Router::new()
                .route("/a", at_once("a", 1))
                .route("/b", at_once("b", 2))
                .route("/c", at_once("c", 3))
                .route("/held", held)
                .route("/missing", missing);
            Self {
                server: TestHttpServer::new(router).await,
                seen,
                arrived,
                release,
            }
        }

        fn url(&self, path: &str) -> AnalysisSource {
            AnalysisSource::Url {
                url: self.server.url(path),
                format: AnalysisFormat::Binary,
                headers: None,
            }
        }

        fn hits(&self, name: &str) -> usize {
            self.seen
                .lock()
                .iter()
                .filter(|seen| **seen == name)
                .count()
        }
    }

    fn downloader(max_concurrent: usize) -> Downloader {
        let client = HttpClient::new(NetOptions::default(), pools(), CancelToken::never());
        Downloader::new(
            DownloaderConfig::for_client(client)
                .runtime(Handle::current())
                .max_concurrent(max_concurrent)
                .build(),
        )
    }

    fn source(
        audio: &str,
        analysis: Option<AnalysisSource>,
        store: &AssetStore<TestPools>,
        downloader: &Downloader,
    ) -> TrackSource<TestPools> {
        ResourceConfig::for_src(ResourceSrc::parse(audio).expect("BUG: valid audio URL"))
            .store(store.clone())
            .downloader(downloader.clone())
            .maybe_analysis(analysis)
            .build()
            .into()
    }

    fn analysis(
        queue: &Queue<TestPools>,
        id: TrackId,
    ) -> ArtifactState<TrackAnalysis<Option<NonZeroU32>>> {
        queue
            .tracks
            .records()
            .iter()
            .find(|record| record.id == id)
            .expect("BUG: the track is queued")
            .entry()
            .analysis()
            .clone()
    }

    fn revision(state: &ArtifactState<TrackAnalysis<Option<NonZeroU32>>>) -> Option<u64> {
        match state {
            ArtifactState::Ready(analysis) => Some(analysis.revision()),
            ArtifactState::NotRequested | ArtifactState::Loading | ArtifactState::Failed => None,
        }
    }

    fn analysis_changes(
        queue: &mut Queue<TestPools>,
        events: &mut EventReceiver<QueueEvent>,
    ) -> Vec<TrackId> {
        queue.publish();
        std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|envelope| match envelope.event {
                QueueEvent::TrackAnalysisChanged { id } => Some(id),
                _ => None,
            })
            .collect()
    }

    #[kithara::flash(io)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
    async fn next_reports(queue: &mut Queue<TestPools>) -> Vec<QueueCommand<TestPools>> {
        let deadline = WallInstant::now() + Duration::from_secs(5);
        loop {
            hang_tick!();
            let posts: Vec<_> = queue.mailbox.drain().map(|post| post.command).collect();
            if !posts.is_empty() {
                hang_reset!();
                return posts;
            }
            assert!(WallInstant::now() < deadline, "no report arrived");
            sleep(Duration::from_millis(1)).await;
        }
    }

    async fn answered(queue: &mut Queue<TestPools>, rig: &mut DeckRig<TestPools>, ids: &[TrackId]) {
        while ids
            .iter()
            .any(|id| matches!(analysis(queue, *id), ArtifactState::Loading))
        {
            for command in next_reports(queue).await {
                apply(queue, rig, command).expect("BUG: a report applies");
            }
        }
    }

    #[kithara::test(native, tokio)]
    async fn a_track_added_with_a_request_is_read_before_any_play(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let served = Served::new().await;
        let (store, downloader) = (make_store(), downloader(5));
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let mut events = queue.bus.subscribe::<QueueEvent>();
        let id = TrackId(1);

        queue.insert_entry(
            id,
            source(
                "https://audio.example/a.mp3",
                Some(served.url("/a")),
                &store,
                &downloader,
            ),
            Position::ZERO,
            Placement::Append,
        );
        assert!(
            matches!(analysis(&queue, id), ArtifactState::Loading),
            "the read starts as the track is added, before any load"
        );
        answered(&mut queue, &mut rig, &[id]).await;

        assert_eq!(revision(&analysis(&queue, id)), Some(1));
        assert_eq!(
            analysis_changes(&mut queue, &mut events),
            [id, id],
            "loading, then ready"
        );
        assert!(queue.current.is_none(), "nothing was played");
    }

    #[kithara::test(native, tokio)]
    async fn loading_a_read_track_again_requests_nothing(#[by_ref] worker_owner: &WorkerOwner) {
        let served = Served::new().await;
        let (store, downloader) = (make_store(), downloader(5));
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let id = TrackId(1);
        let track = source(
            "https://audio.example/a.mp3",
            Some(served.url("/a")),
            &store,
            &downloader,
        );
        queue.insert_entry(id, track.clone(), Position::ZERO, Placement::Append);
        answered(&mut queue, &mut rig, &[id]).await;
        let output = mock::output(None).get();
        let observer = || Box::new(AudioObserverSlot::default().relay()) as Box<dyn AudioObserver>;

        for _ in 0..2 {
            let loader = queue
                .loader
                .as_ref()
                .expect("BUG: the queue prepares loads");
            drop(
                loader
                    .start(id, track.clone(), observer(), &output)
                    .expect("BUG: the track loads"),
            );
        }

        assert_eq!(served.hits("a"), 1);
        assert_eq!(revision(&analysis(&queue, id)), Some(1));
    }

    #[kithara::test(native, tokio)]
    async fn a_track_without_a_request_is_not_requested(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, _rig) = make_queue(&worker_owner.0);
        let mut events = queue.bus.subscribe::<QueueEvent>();
        let id = TrackId(1);

        queue.insert_entry(
            id,
            "https://audio.example/a.mp3".into(),
            Position::ZERO,
            Placement::Append,
        );

        assert!(matches!(analysis(&queue, id), ArtifactState::NotRequested));
        assert!(analysis_changes(&mut queue, &mut events).is_empty());
    }

    #[kithara::test(native, tokio)]
    async fn a_failed_read_leaves_the_track_playable(#[by_ref] worker_owner: &WorkerOwner) {
        let served = Served::new().await;
        let (store, downloader) = (make_store(), downloader(5));
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let id = TrackId(1);
        let track = source(
            "https://audio.example/a.mp3",
            Some(served.url("/missing")),
            &store,
            &downloader,
        );
        queue.insert_entry(id, track.clone(), Position::ZERO, Placement::Append);

        answered(&mut queue, &mut rig, &[id]).await;

        assert!(matches!(analysis(&queue, id), ArtifactState::Failed));
        assert!(
            !matches!(queue.tracks.status(id), Some(TrackStatus::Failed(_))),
            "a failed analysis read failed the track"
        );
        let loader = queue
            .loader
            .as_ref()
            .expect("BUG: the queue prepares loads");
        assert!(
            loader
                .start(
                    id,
                    track,
                    Box::new(AudioObserverSlot::default().relay()),
                    &mock::output(None).get(),
                )
                .is_ok(),
            "a failed analysis read must not stop the track from loading"
        );
        assert_eq!(
            served.hits("missing"),
            1,
            "a failed read is not tried again"
        );
    }

    #[kithara::test(native, tokio)]
    async fn removing_a_track_mid_download_cancels_the_read(#[by_ref] worker_owner: &WorkerOwner) {
        let served = Served::new().await;
        let (store, downloader) = (make_store(), downloader(5));
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let mut events = queue.bus.subscribe::<QueueEvent>();
        let id = TrackId(1);
        queue.insert_entry(
            id,
            source(
                "https://audio.example/a.mp3",
                Some(served.url("/held")),
                &store,
                &downloader,
            ),
            Position::ZERO,
            Placement::Append,
        );
        served.arrived.opened().await;
        drop(analysis_changes(&mut queue, &mut events));

        with_outbox(&mut queue, &mut rig, |queue, _, out| {
            queue.remove_entry(id, None, out)
        })
        .expect("BUG: the queued track is removed");
        let reports = next_reports(&mut queue).await;

        assert!(
            matches!(
                reports.as_slice(),
                [QueueCommand::Load(LoadReport::Analysis {
                    analysis: None,
                    ..
                })]
            ),
            "the download was not cancelled: it answered while the server still held it"
        );
        for command in reports {
            apply(&mut queue, &mut rig, command).expect("BUG: a report applies");
        }
        assert!(
            analysis_changes(&mut queue, &mut events).is_empty(),
            "a removed track's read placed its answer"
        );
        served.release.open();
    }

    #[kithara::test(native, tokio)]
    async fn closing_the_queue_fails_the_reads_in_flight(#[by_ref] worker_owner: &WorkerOwner) {
        let served = Served::new().await;
        let (store, downloader) = (make_store(), downloader(5));
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let mut events = queue.bus.subscribe::<QueueEvent>();
        let id = TrackId(1);
        queue.insert_entry(
            id,
            source(
                "https://audio.example/a.mp3",
                Some(served.url("/held")),
                &store,
                &downloader,
            ),
            Position::ZERO,
            Placement::Append,
        );
        served.arrived.opened().await;
        drop(analysis_changes(&mut queue, &mut events));

        with_outbox(&mut queue, &mut rig, |queue, _, out| {
            queue.close_tracks(out)
        })
        .expect("BUG: the queue closes");

        assert!(matches!(analysis(&queue, id), ArtifactState::Failed));
        assert_eq!(analysis_changes(&mut queue, &mut events), [id]);
        served.release.open();
    }

    #[kithara::test(native, tokio)]
    async fn a_source_with_another_request_drops_the_old_read(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let served = Served::new().await;
        let (store, downloader) = (make_store(), downloader(5));
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let id = TrackId(1);
        queue.insert_entry(
            id,
            source(
                "https://audio.example/a.mp3",
                Some(served.url("/held")),
                &store,
                &downloader,
            ),
            Position::ZERO,
            Placement::Append,
        );
        served.arrived.opened().await;

        queue
            .tracks
            .stage_source(
                id,
                source(
                    "https://audio.example/b.mp3",
                    Some(served.url("/b")),
                    &store,
                    &downloader,
                ),
                Position::ZERO,
            )
            .expect("BUG: the track takes a replacement");
        assert!(queue.commit_staged_source(id, None));
        answered(&mut queue, &mut rig, &[id]).await;
        served.release.open();
        let late = document(9);
        queue.tracks.apply_report(LoadReport::Analysis {
            id,
            read: 1,
            analysis: Some(Arc::new(
                TrackAnalysis::try_from(late.as_slice())
                    .expect("BUG: the late document reads")
                    .into(),
            )),
        });

        assert_eq!(
            revision(&analysis(&queue, id)),
            Some(2),
            "the old read's late answer replaced the new one"
        );
    }

    #[kithara::test(native, tokio)]
    async fn a_source_with_the_same_request_starts_no_read(#[by_ref] worker_owner: &WorkerOwner) {
        let served = Served::new().await;
        let (store, downloader) = (make_store(), downloader(5));
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let id = TrackId(1);
        queue.insert_entry(
            id,
            source(
                "https://audio.example/a.mp3",
                Some(served.url("/a")),
                &store,
                &downloader,
            ),
            Position::ZERO,
            Placement::Append,
        );
        answered(&mut queue, &mut rig, &[id]).await;
        let mut events = queue.bus.subscribe::<QueueEvent>();

        queue
            .tracks
            .stage_source(
                id,
                source(
                    "https://audio.example/b.mp3",
                    Some(served.url("/a")),
                    &store,
                    &downloader,
                ),
                Position::ZERO,
            )
            .expect("BUG: the track takes a replacement");
        assert!(queue.commit_staged_source(id, None));

        assert_eq!(revision(&analysis(&queue, id)), Some(1));
        assert!(analysis_changes(&mut queue, &mut events).is_empty());
        assert!(queue.mailbox.drain().next().is_none(), "a read started");
        assert_eq!(served.hits("a"), 1);
    }

    #[kithara::test(native, tokio)]
    async fn more_tracks_than_the_downloader_admits_all_end_ready(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let served = Served::new().await;
        let (store, downloader) = (make_store(), downloader(1));
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let tracks = [
            (TrackId(1), "/a", 1),
            (TrackId(2), "/b", 2),
            (TrackId(3), "/c", 3),
        ];
        for (id, path, _) in tracks {
            queue.insert_entry(
                id,
                source(
                    &format!("https://audio.example/{}.mp3", id.as_u64()),
                    Some(served.url(path)),
                    &store,
                    &downloader,
                ),
                Position::ZERO,
                Placement::Append,
            );
        }

        answered(&mut queue, &mut rig, &tracks.map(|(id, ..)| id)).await;

        for (id, _, expected) in tracks {
            assert_eq!(revision(&analysis(&queue, id)), Some(expected));
        }
    }

    fn grid_and_key_snapshot(revision: u64) -> TrackAnalysis {
        let key = KeyEstimate::new(
            MusicalKey {
                tonic: PitchClass::A,
                mode: Mode::Minor,
            },
            0.85,
        )
        .expect("BUG: fixture strength is in range");
        TrackAnalysis::builder()
            .token(AnalysisToken::from("queued"))
            .source_sample_rate(NonZeroU32::new(48_000).expect("BUG: non-zero rate"))
            .media_origin(Duration::ZERO)
            .extent(96_000)
            .coverage(std::iter::once(0..96_000).collect())
            .beat(BeatSnapshot::new(
                BeatArtifact::new(
                    120.0,
                    vec![(0, Some(0.9)), (24_000, Some(0.9)), (48_000, Some(0.9))],
                    vec![],
                ),
                BeatState::Final,
                vec![],
            ))
            .key(key)
            .settled(true)
            .revision(revision)
            .build()
    }

    #[kithara::test(native, tokio)]
    async fn queue_reads_all_four_analysis_source_variants(
        #[by_ref] worker_owner: &WorkerOwner,
        temp_dir: TestTempDir,
    ) {
        let snapshot = grid_and_key_snapshot(4);
        let mut binary = Vec::new();
        snapshot
            .write_to(&mut binary)
            .expect("BUG: binary v1 encodes");
        let partial_json = snapshot
            .to_json(JsonFields::GRID | JsonFields::KEY)
            .expect("BUG: JSON v1 encodes");

        let file_path = temp_dir.path().join("track.analysis.json");
        std::fs::write(&file_path, &partial_json).expect("BUG: write fixture file");

        let served = Served::new().await;
        let (store, downloader) = (make_store(), downloader(5));
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let mut events = queue.bus.subscribe::<QueueEvent>();

        let file_id = TrackId(1);
        let url_id = TrackId(2);
        let json_id = TrackId(3);
        let bin_id = TrackId(4);

        queue.insert_entry(
            file_id,
            ResourceConfig::for_src(
                ResourceSrc::parse("https://audio.example/file.mp3").expect("BUG: valid audio URL"),
            )
            .store(store.clone())
            .analysis(AnalysisSource::File {
                path: file_path,
                format: AnalysisFormat::Json,
            })
            .build()
            .into(),
            Position::ZERO,
            Placement::Append,
        );
        queue.insert_entry(
            url_id,
            source(
                "https://audio.example/url.mp3",
                Some(served.url("/a")),
                &store,
                &downloader,
            ),
            Position::ZERO,
            Placement::Append,
        );
        queue.insert_entry(
            json_id,
            ResourceConfig::for_src(
                ResourceSrc::parse("https://audio.example/json.mp3").expect("BUG: valid audio URL"),
            )
            .store(store.clone())
            .analysis(AnalysisSource::Json(Arc::from(partial_json.as_str())))
            .build()
            .into(),
            Position::ZERO,
            Placement::Append,
        );
        queue.insert_entry(
            bin_id,
            ResourceConfig::for_src(
                ResourceSrc::parse("https://audio.example/bin.mp3").expect("BUG: valid audio URL"),
            )
            .store(store.clone())
            .analysis(AnalysisSource::Binary(Bytes::from(binary)))
            .build()
            .into(),
            Position::ZERO,
            Placement::Append,
        );

        answered(&mut queue, &mut rig, &[file_id, url_id, json_id, bin_id]).await;

        for id in [file_id, json_id, bin_id] {
            let ArtifactState::Ready(ready) = analysis(&queue, id) else {
                panic!("expected ready analysis for {id:?}");
            };
            assert_eq!(ready.grid(), snapshot.grid());
            assert_eq!(ready.musical_key(), snapshot.musical_key());
            assert!(ready.waveform().is_none());
        }
        assert_eq!(revision(&analysis(&queue, url_id)), Some(1));
        assert_eq!(analysis_changes(&mut queue, &mut events).len(), 8);
    }

    #[kithara::test(native, tokio)]
    async fn oversized_inline_analysis_source_transitions_to_failed(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let store = make_store();
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let json_id = TrackId(1);
        let bin_id = TrackId(2);

        queue.insert_entry(
            json_id,
            ResourceConfig::for_src(
                ResourceSrc::parse("https://audio.example/big-json.mp3")
                    .expect("BUG: valid audio URL"),
            )
            .store(store.clone())
            .analysis(AnalysisSource::Json(Arc::from(
                " ".repeat(MAX_ARTIFACT_BYTES + 1),
            )))
            .build()
            .into(),
            Position::ZERO,
            Placement::Append,
        );
        queue.insert_entry(
            bin_id,
            ResourceConfig::for_src(
                ResourceSrc::parse("https://audio.example/big-bin.mp3")
                    .expect("BUG: valid audio URL"),
            )
            .store(store)
            .analysis(AnalysisSource::Binary(Bytes::from(vec![
                0_u8;
                MAX_ARTIFACT_BYTES
                    + 1
            ])))
            .build()
            .into(),
            Position::ZERO,
            Placement::Append,
        );

        answered(&mut queue, &mut rig, &[json_id, bin_id]).await;

        assert!(matches!(analysis(&queue, json_id), ArtifactState::Failed));
        assert!(matches!(analysis(&queue, bin_id), ArtifactState::Failed));
    }
}
