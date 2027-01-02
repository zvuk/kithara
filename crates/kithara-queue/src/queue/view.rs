use arc_swap::ArcSwap;
use kithara_audio::AudioObserver;
use kithara_bufpool::HasPool;
use kithara_command::Seq;
use kithara_events::{EventReceiver, EventSet, TrackId};
use kithara_platform::{sync::Arc, time::Duration};
use kithara_play::{
    DeckMixSettings, DeckMixerConfig, DeckParameter, DeckSnapshot, EngineLoadSnapshot, FxTarget,
    LayoutRevision, ParameterSnapshot, PlayError, Player, PlayerStatus, Position, SlotSnapshot,
    Track, TrackFactory, TrackSettings, TrackSnapshot, TrackStatus as PlayingStatus, WarpControls,
};
use kithara_signal::SessionFrame;

use super::{PlaybackView, Queue, QueueCommand, QueueControl, slots::Role, types::SeekPosition};
use crate::{
    ActionAtItemEnd, NavigationState, PlaybackOrder, QueueConfig, QueueSettings, RepeatMode,
    TrackEntry, TrackSource, TrackStatus,
    track::{TrackRecord, TrackRow, Tracks},
};

#[derive(Clone)]
pub(super) struct DeckObservation {
    pub(super) pending: Vec<(Seq, DeckParameter)>,
    pub(super) mix: DeckMixSettings,
    pub(super) mixer: DeckSnapshot,
    pub(super) suspended: bool,
    pub(super) meter_activation: Option<Seq>,
    pub(super) pending_eq_layout: Option<(LayoutRevision, usize)>,
    pub(super) pending_supersession: Option<(Seq, TrackId, TrackId)>,
    pub(super) superseded_transition: Option<(TrackId, TrackId)>,
}

impl DeckObservation {
    pub(super) fn new(config: DeckMixerConfig) -> Self {
        Self {
            pending: Vec::new(),
            mix: config.mix(),
            mixer: DeckSnapshot::new(config.slots(), config.eq_bands()),
            suspended: false,
            meter_activation: None,
            pending_eq_layout: None,
            pending_supersession: None,
            superseded_transition: None,
        }
    }
}

/// The queue's published rows, sounding track and navigation settings.
#[derive_where::derive_where(Clone)]
pub struct QueueSnapshot<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub current: Option<TrackId>,
    receiver: Option<(Role, u64)>,
    crossfade_active: bool,
    /// Sum of known track durations, maintained by the track store.
    pub total_duration: Duration,
    pub max_duration: Option<Duration>,
    pub(super) upcoming: Option<TrackId>,
    /// The shown voice retains its source position, mark and SYNC observation.
    pub track: Option<TrackSnapshot>,
    /// SYNC intent for subsequent tracks, including an empty linked deck.
    pub sync_default: Option<bool>,
    /// Host clock at the last queue pass.
    pub session_frame: Option<SessionFrame>,
    /// Seek preview in source time. This value does not confirm consumption.
    pub requested_position: Option<Position>,
    /// Confirmed source position, retained across pause for the same voice, segment, and epoch.
    pub confirmed_position: Option<Position>,
    follows_host: Option<bool>,
    pub settings: QueueSettings,
    rows: Arc<[TrackRow<S>]>,
    revision: u64,
    order: PlaybackOrder,
    repeat: RepeatMode,
    action: ActionAtItemEnd,
    initial: TrackSettings,
    projected_rate: f32,
    controls: Option<WarpControls>,
    slot: Option<SlotSnapshot>,
    sample_rate: u32,
    pub(super) deck: DeckObservation,
    engine_load: EngineLoadSnapshot,
}

impl<S> QueueSnapshot<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) fn applied_rate(&self) -> f32 {
        if self.deck.suspended {
            return 0.0;
        }
        self.track
            .as_ref()
            .filter(|track| {
                track.consumed_epoch.is_some()
                    && matches!(track.status, PlayingStatus::Playing { .. })
            })
            .map_or(0.0, |track| track.speed)
    }

    /// The 0-based playlist index of `current`, when present in the published rows.
    #[must_use]
    pub fn current_index(&self) -> Option<usize> {
        let id = self.current?;
        self.rows.iter().position(|row| row.entry.id == id)
    }

    /// The shown speed or its configured default before consumption.
    #[must_use]
    pub fn default_rate(&self) -> f32 {
        self.track
            .as_ref()
            .map_or_else(|| self.initial.speed(), |track| track.speed)
    }

    /// True until the queue publishes a filter or route edit or its refusal.
    #[must_use]
    pub fn edit_pending(&self, seq: Seq) -> bool {
        self.deck.pending.iter().any(|(edit, _)| *edit == seq)
    }

    #[must_use]
    pub const fn engine_load(&self) -> EngineLoadSnapshot {
        self.engine_load
    }

    /// The observed route, including its value and manual authority, if the unit exists.
    #[must_use]
    pub fn fx_route(&self, unit: usize) -> Option<ParameterSnapshot> {
        self.deck.mixer.parameter(DeckParameter::Fx {
            unit,
            target: FxTarget::Route,
        })
    }

    #[must_use]
    pub fn is_playing(&self) -> bool {
        !self.deck.suspended
            && self
                .track
                .as_ref()
                .is_some_and(|track| matches!(track.status, PlayingStatus::Playing { .. }))
    }

    /// Published source position in seconds, preferring a pending seek target.
    #[must_use]
    pub fn position_seconds(&self) -> Option<f64> {
        self.requested_position
            .or_else(|| self.track.as_ref().map(|track| track.position))
            .map(|position| position.as_secs_f64())
    }

    /// Binds the seek to the voice shown in this snapshot.
    /// # Errors
    /// Returns an error if the media time is out of range or the receiver is absent.
    pub fn seek_command(&self, seconds: f64) -> Result<QueueCommand<S>, PlayError> {
        let duration = self.track.as_ref().and_then(|track| track.duration);
        let to = QueueControl::<S>::seek_position(seconds, duration)?;
        Ok(match &self.track {
            Some(track) => QueueCommand::SeekTrack {
                item: track.item,
                signal_origin: self.receiver.ok_or(PlayError::NotReady)?.1,
                segment: track.segment,
                to,
            },
            None => QueueCommand::SeekEmpty {
                to,
                revision: self.revision,
            },
        })
    }

    delegate::delegate! {
        to self.deck {
            /// Mix settings applied by the deck's last receipt.
            #[must_use]
            #[field(mix)]
            pub const fn mix_settings(&self) -> DeckMixSettings;
            /// Latest future transition replaced before its boundary: `(superseded, replacement)`.
            #[must_use]
            #[field]
            pub const fn superseded_transition(&self) -> Option<(TrackId, TrackId)>;
        }
    }
}

#[derive_where::derive_where(Clone)]
pub(crate) struct QueueView<S>(Arc<ArcSwap<QueueSnapshot<S>>>)
where
    S: HasPool<u8> + Send + Sync + 'static;

impl<S> QueueView<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn new<F: TrackFactory>(
        tracks: &Tracks<S>,
        navigation: &NavigationState,
        config: &QueueConfig<S, F>,
        deck: DeckObservation,
    ) -> Self {
        Self(Arc::new(ArcSwap::from_pointee(QueueSnapshot {
            current: None,
            receiver: None,
            crossfade_active: false,
            total_duration: tracks.total_duration(),
            max_duration: tracks.max_duration(),
            upcoming: None,
            track: None,
            sync_default: config.factory.sync_default(),
            session_frame: None,
            requested_position: None,
            confirmed_position: None,
            follows_host: None,
            settings: config.settings,
            rows: tracks.rows(),
            revision: tracks.revision(),
            order: navigation.playback_order(),
            repeat: navigation.repeat_mode(),
            action: config.action_at_item_end,
            initial: config.track,
            projected_rate: config.track.speed(),
            controls: config.warp_controls(),
            slot: None,
            sample_rate: 0,
            deck,
            engine_load: EngineLoadSnapshot::default(),
        })))
    }

    pub(super) fn attach_observer(&self, id: TrackId, observer: Box<dyn AudioObserver>) {
        if let Some(row) = self.0.load().rows.iter().find(|row| row.entry.id == id) {
            row.observer.attach(observer);
        }
    }

    pub(super) fn publish(&self, snapshot: QueueSnapshot<S>) {
        self.0.store(Arc::new(snapshot));
    }

    pub(super) fn read(&self) -> Arc<QueueSnapshot<S>> {
        self.0.load_full()
    }
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + Send + Sync + 'static,
    F: TrackFactory,
{
    #[must_use]
    pub fn current(&self) -> Option<TrackEntry> {
        self.track(self.current?)
    }

    #[must_use]
    pub fn current_index(&self) -> Option<usize> {
        let id = self.current?;
        self.tracks
            .records()
            .iter()
            .position(|record| record.id == id)
    }

    pub(super) fn queue_snapshot(&mut self) -> QueueSnapshot<S> {
        let upcoming = self.upcoming();

        let receiver = self.shown_index().and_then(|index| self.active.get(index));
        let shown = receiver.map(|active| &active.track);
        let follows_host = shown.map(Track::follows_host);
        let projected_rate = shown.map_or(self.config.track, Track::projected).speed();
        let mut track = shown.map(|track| track.snapshot().as_ref().clone());
        if let Some(track) = &mut track {
            track.retain_epoch(self.deck.mixer.epoch);
            if self.current == Some(track.item) {
                track.duration = self.tracks.known_duration(track.item, track.duration);
            }
        }
        let requested_position = self
            .material_position()
            .or_else(|| self.held_position.map(SeekPosition::target));
        let slot = track
            .as_ref()
            .and_then(|track| track.slot)
            .and_then(|slot| self.deck.mixer.slots.get(usize::from(slot.get())).copied());
        let published = self.view.read();
        if let Some((withdrawn_seq, from, to)) = self.deck.pending_supersession
            && self
                .pending_handover
                .is_none_or(|pending| pending.seq != withdrawn_seq)
        {
            self.deck.pending_supersession = None;
            let applied = self.current == Some(from) && (from != to || self.target.is_none());
            if !applied {
                self.deck.superseded_transition = Some((from, to));
            }
        }
        if self.current.is_none() && self.target.is_none() {
            self.deck.pending_supersession = None;
            self.deck.superseded_transition = None;
        }
        let rows = if published.revision == self.tracks.revision() {
            Arc::clone(&published.rows)
        } else {
            self.tracks.rows()
        };
        let receiver_key = receiver.map(|active| (active.role, active.signal_origin));
        let confirmed_position = self.confirmed_position(&published, track.as_ref(), receiver_key);
        QueueSnapshot {
            current: self.current,
            receiver: receiver_key,
            crossfade_active: self.active.iter().any(|active| {
                active.role == Role::Outgoing
                    && self
                        .deck
                        .mixer
                        .slots
                        .get(usize::from(active.slot.get()))
                        .is_some_and(|slot| slot.fade_end.is_some())
            }),
            total_duration: self.tracks.total_duration(),
            max_duration: self.tracks.max_duration(),
            upcoming,
            track,
            sync_default: self.config.factory.sync_default(),
            session_frame: self.clock.map(|(now, _)| now),
            requested_position,
            confirmed_position,
            follows_host,
            settings: self.config.settings,
            rows,
            revision: self.tracks.revision(),
            order: self.navigation.playback_order(),
            repeat: self.navigation.repeat_mode(),
            action: self.config.action_at_item_end,
            initial: self.config.track,
            projected_rate,
            controls: self.config.warp_controls(),
            slot,
            sample_rate: self.deck.mixer.sample_rate,
            deck: self.deck.clone(),
            engine_load: self
                .config
                .prep
                .as_ref()
                .map_or_else(EngineLoadSnapshot::default, |prep| {
                    prep.engine_load.snapshot()
                }),
        }
    }

    fn confirmed_position(
        &self,
        published: &QueueSnapshot<S>,
        track: Option<&TrackSnapshot>,
        receiver: Option<(Role, u64)>,
    ) -> Option<Position> {
        let track = track?;
        let active = track.consumed_epoch.is_some()
            && track
                .mark
                .is_some_and(|mark| mark.lane.segment == track.segment);
        if active {
            return Some(track.position);
        }
        let same_voice = published.receiver == receiver
            && published.deck.mixer.epoch == self.deck.mixer.epoch
            && published.track.as_ref().is_some_and(|previous| {
                previous.item == track.item && previous.segment == track.segment
            });
        if same_voice {
            published.confirmed_position
        } else {
            None
        }
    }

    pub(super) fn record_supersession(&mut self, from: TrackId, to: TrackId) {
        if let Some(pending) = self.pending_handover
            && pending.item == from
        {
            self.deck.pending_supersession = Some((pending.seq, from, to));
        } else {
            self.deck.pending_supersession = None;
            self.deck.superseded_transition = Some((from, to));
        }
    }

    #[must_use]
    pub fn subscribe<E: EventSet>(&self) -> EventReceiver<E> {
        self.bus.subscribe()
    }

    #[must_use]
    pub fn track(&self, id: TrackId) -> Option<TrackEntry> {
        self.tracks
            .records()
            .iter()
            .find(|record| record.id == id)
            .map(TrackRecord::entry)
    }

    #[must_use]
    pub fn tracks(&self) -> Vec<TrackEntry> {
        self.tracks
            .records()
            .iter()
            .map(TrackRecord::entry)
            .collect()
    }

    fn upcoming(&mut self) -> Option<TrackId> {
        self.target.map(|target| target.to).or_else(|| {
            let ids = self.selectable_ids();
            let wrap = self.navigation.repeat_mode() == RepeatMode::All;
            self.navigation.next(&ids, self.current, true, wrap)
        })
    }
}

impl<S> QueueControl<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Renderer controls confirmed on the shown track, absent before a track opens.
    #[must_use]
    pub fn applied_controls(&self) -> Option<WarpControls> {
        self.view
            .read()
            .track
            .as_ref()
            .filter(|track| {
                matches!(
                    track.status,
                    PlayingStatus::Loaded
                        | PlayingStatus::Playing { .. }
                        | PlayingStatus::Paused { .. }
                        | PlayingStatus::Faded { .. }
                        | PlayingStatus::Ended { .. }
                )
            })
            .map(|track| track.controls)
    }

    pub fn attach_observer<O: AudioObserver>(&self, id: TrackId, observer: O) {
        self.view.attach_observer(id, Box::new(observer));
    }

    #[must_use]
    pub fn bus(&self) -> &kithara_events::EventBus {
        &self.bus
    }

    #[must_use]
    pub fn crossfade_settings(&self) -> kithara_play::CrossfadeSettings {
        self.view.read().settings.crossfade()
    }

    #[must_use]
    pub fn current(&self) -> Option<TrackEntry> {
        let snapshot = self.view.read();
        let id = snapshot.current?;
        snapshot
            .rows
            .iter()
            .find(|row| row.entry.id == id)
            .map(|row| row.entry.clone())
    }

    #[must_use]
    pub fn current_abr_handle(&self) -> Option<kithara_abr::AbrHandle> {
        self.view
            .read()
            .track
            .as_ref()
            .and_then(|track| track.abr.clone())
    }

    /// The current receiver's track and `EventMeta::origin` after handover.
    #[must_use]
    pub fn current_signal_origin(&self) -> Option<(TrackId, u64)> {
        let snapshot = self.view.read();
        let (Role::Current, origin) = snapshot.receiver? else {
            return None;
        };
        let item = snapshot.track.as_ref()?.item;
        (snapshot.current == Some(item)).then_some((item, origin))
    }

    #[must_use]
    pub fn current_variant(&self) -> Option<kithara_abr::VariantInfo> {
        self.current_abr_handle()?.current_variant()
    }

    /// The shown speed or its configured default before consumption.
    #[must_use]
    pub fn default_rate(&self) -> f32 {
        let snapshot = self.view.read();
        snapshot
            .track
            .as_ref()
            .map_or_else(|| snapshot.initial.speed(), |track| track.speed)
    }

    #[must_use]
    pub fn duration_seconds(&self) -> Option<f64> {
        let snapshot = self.view.read();
        snapshot
            .track
            .as_ref()
            .and_then(|track| track.duration.map(|duration| duration.as_secs_f64()))
    }

    /// Whether the host's tempo drives the current track; `None` with no track.
    #[must_use]
    pub fn follows_host(&self) -> Option<bool> {
        self.view.read().follows_host
    }

    /// True while the mixer fades out an outgoing track.
    #[must_use]
    pub fn is_crossfading(&self) -> bool {
        self.view.read().crossfade_active
    }

    #[must_use]
    pub fn is_playing(&self) -> bool {
        let snapshot = self.view.read();
        !snapshot.deck.suspended
            && snapshot
                .track
                .as_ref()
                .is_some_and(|track| matches!(track.status, PlayingStatus::Playing { .. }))
    }

    pub(super) fn output_window(&self) -> Option<kithara_play::OutputMeterReport> {
        let view = self.view.read();
        let report = view.deck.mixer.output_meter?;
        (!view.deck.suspended && view.deck.meter_activation == Some(report.activation))
            .then_some(report)
    }

    #[must_use]
    pub fn playback_view(&self) -> PlaybackView {
        let snapshot = self.view.read();
        let position = snapshot.position_seconds();
        let Some(track) = &snapshot.track else {
            return PlaybackView {
                position,
                ..PlaybackView::default()
            };
        };
        PlaybackView {
            buffered: snapshot
                .slot
                .map(|slot| slot.frontier.max(track.cached.as_secs_f64())),
            duration: track.duration.map(|duration| duration.as_secs_f64()),
            position,
            playing: !snapshot.deck.suspended
                && matches!(track.status, PlayingStatus::Playing { .. }),
        }
    }

    /// Current queue transport position, in seconds. Held and pending seeks
    /// report their target; otherwise the position comes from confirmed render.
    #[must_use]
    pub fn position_seconds(&self) -> Option<f64> {
        self.view.read().position_seconds()
    }

    /// Target playback speed for the shown track, including accepted
    /// in-flight rate changes before the audio thread confirms them.
    #[must_use]
    pub fn projected_rate(&self) -> f32 {
        self.view.read().projected_rate
    }

    #[must_use]
    pub fn status(&self) -> PlayerStatus {
        let snapshot = self.view.read();
        if snapshot.current.is_some_and(|id| {
            snapshot
                .rows
                .iter()
                .any(|row| row.entry.id == id && matches!(row.entry.status, TrackStatus::Failed(_)))
        }) {
            PlayerStatus::Failed
        } else if snapshot.track.as_ref().is_some_and(|track| {
            !matches!(
                track.status,
                PlayingStatus::Idle | PlayingStatus::Loading | PlayingStatus::Released
            )
        }) {
            PlayerStatus::ReadyToPlay
        } else {
            PlayerStatus::Unknown
        }
    }

    #[must_use]
    pub fn subscribe<E: EventSet>(&self) -> EventReceiver<E> {
        self.bus.subscribe()
    }

    #[must_use]
    pub fn track(&self, id: TrackId) -> Option<TrackEntry> {
        self.view
            .read()
            .rows
            .iter()
            .find(|row| row.entry.id == id)
            .map(|row| row.entry.clone())
    }

    /// Returns duration only when the published track matches `id`.
    #[must_use]
    pub fn track_duration_seconds(&self, id: TrackId) -> Option<f64> {
        let snapshot = self.view.read();
        snapshot
            .track
            .as_ref()
            .filter(|track| track.item == id)
            .and_then(|track| track.duration.map(|duration| duration.as_secs_f64()))
    }

    /// Settings inherited by this deck's active and later tracks.
    #[must_use]
    pub fn track_settings(&self) -> TrackSettings {
        self.view.read().initial
    }

    #[must_use]
    pub fn track_source(&self, id: TrackId) -> Option<TrackSource<S>> {
        self.view
            .read()
            .rows
            .iter()
            .find(|row| row.entry.id == id)
            .map(|row| row.source.clone())
    }

    #[must_use]
    pub fn tracks(&self) -> Vec<TrackEntry> {
        self.view
            .read()
            .rows
            .iter()
            .map(|row| row.entry.clone())
            .collect()
    }

    /// The track the queue enters next: its transition target, or the one
    /// navigation advances to.
    #[must_use]
    pub fn upcoming(&self) -> Option<TrackId> {
        self.view.read().upcoming
    }

    /// Renderer controls available on this deck's fixed backend.
    #[must_use]
    pub fn warp_controls(&self) -> Option<WarpControls> {
        self.view.read().controls
    }

    delegate::delegate! {
        to self.view.read() {
            #[must_use]
            pub fn current_index(&self) -> Option<usize>;
            /// Consumed speed during playback, or zero without a current mark.
            #[must_use]
            #[call(applied_rate)]
            pub fn rate(&self) -> f32;
            /// True until the queue publishes a filter or route edit or its refusal.
            #[must_use]
            pub fn edit_pending(&self, seq: Seq) -> bool;
            /// The observed route, including its value and manual authority, if the unit exists.
            #[must_use]
            pub fn fx_route(&self, unit: usize) -> Option<ParameterSnapshot>;
            /// Mix settings applied by the deck's last receipt.
            #[must_use]
            pub fn mix_settings(&self) -> DeckMixSettings;
        }
        to self.view.read().rows {
            #[must_use]
            pub fn len(&self) -> usize;
            #[must_use]
            pub fn is_empty(&self) -> bool;
        }
        to self.view {
            /// Reads the shown track and queue intent from one publication.
            #[must_use]
            #[call(read)]
            pub fn snapshot(&self) -> Arc<QueueSnapshot<S>>;
            #[must_use]
            #[expr($.order)]
            #[call(read)]
            pub fn playback_order(&self) -> PlaybackOrder;
            #[must_use]
            #[expr($.repeat)]
            #[call(read)]
            pub fn repeat_mode(&self) -> RepeatMode;
            #[must_use]
            #[expr($.action)]
            #[call(read)]
            pub fn action_at_item_end(&self) -> ActionAtItemEnd;
            #[must_use]
            #[expr($.sample_rate)]
            #[call(read)]
            pub fn sample_rate(&self) -> u32;
            /// Blocks rendered by this deck's mixer, published by its Host pass.
            #[must_use]
            #[expr($.deck.mixer.blocks)]
            #[call(read)]
            pub fn mixer_blocks(&self) -> u64;
            /// Real-time counters from the same published mixer observation.
            #[must_use]
            #[expr($.deck.mixer.metrics)]
            #[call(read)]
            pub fn mixer_metrics(&self) -> kithara_play::RtMetricsSnapshot;
            #[must_use]
            #[expr($.engine_load)]
            #[call(read)]
            pub fn engine_load(&self) -> EngineLoadSnapshot;
        }
        to self.view.read().deck.mixer.eq {
            #[must_use]
            #[call(bands)]
            pub fn eq_band_count(&self) -> usize;
            #[must_use]
            #[expr($.map(f32::from))]
            #[call(gain)]
            pub fn eq_gain(&self, band: usize) -> Option<f32>;
            /// The revision of the latest applied EQ layout, which addresses `set_eq_kill`.
            #[must_use]
            #[call(layout)]
            pub fn eq_layout(&self) -> Option<LayoutRevision>;
            /// Whether kill is engaged for `band` in that layout.
            #[must_use]
            #[call(killed)]
            pub fn eq_killed(&self, band: usize) -> Option<bool>;
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_platform::time::Duration;
    use kithara_play::{
        PlayWorker, PlayWorkerConfig, PlayerConfig, PlayerFactory, PlayerImpl, ResourcePrep, Slot,
        TrackFactory,
    };
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        QueueConfig,
        test_pools::{TestPools, pools},
    };

    #[kithara::test]
    fn published_duration_aggregates_remain_immutable_across_edits() {
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let mut queue: Queue<TestPools> = Queue::new(QueueConfig::builder().prep(prep).build());
        let id = TrackId(1);
        queue.tracks.records_mut().push(TrackRecord::new(
            id,
            "song".into(),
            "https://x/song.mp3".into(),
            Duration::ZERO,
        ));
        queue
            .tracks
            .known_duration(id, Some(Duration::from_secs(15)));
        queue.publish();
        let before = queue.view.read();
        assert_eq!(before.total_duration, Duration::from_secs(15));
        assert_eq!(before.max_duration, Some(Duration::from_secs(15)));
        queue.tracks.remove(0);
        queue.publish();
        let after = queue.view.read();
        assert_eq!(after.total_duration, Duration::ZERO);
        assert_eq!(after.max_duration, None);
        assert_eq!(before.total_duration, Duration::from_secs(15));
    }

    fn view_of(frontier: f64, cached: f64) -> PlaybackView {
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let queue = Queue::new(QueueConfig::builder().prep(prep).build());
        let player: PlayerImpl = PlayerFactory
            .track(PlayerConfig {
                item: TrackId::allocate(),
                slot: Some(Slot::new(0)),
                settings: TrackSettings::default(),
            })
            .expect("valid track settings");
        let mut snapshot = (*queue.view.read()).clone();
        let mut track = player.snapshot();
        track.duration = Some(Duration::from_secs(200));
        track.cached = Duration::from_secs_f64(cached);
        snapshot.track = Some(track);
        snapshot.slot = Some(SlotSnapshot {
            frontier,
            ..SlotSnapshot::default()
        });
        queue.view.publish(snapshot);
        queue.control().playback_view()
    }

    #[kithara::test]
    fn buffered_covers_the_cached_span() {
        let view = view_of(4.0, 120.0);
        assert_eq!(view.buffered, Some(120.0));
        assert_eq!(view.duration, Some(200.0));
    }

    #[kithara::test]
    fn buffered_never_falls_behind_the_decoded_frontier() {
        assert_eq!(view_of(90.0, 12.0).buffered, Some(90.0));
    }

    #[kithara::test]
    fn buffered_is_zero_when_nothing_is_available() {
        assert_eq!(view_of(0.0, 0.0).buffered, Some(0.0));
    }

    #[kithara::test]
    fn playback_shared_defaults() {
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let queue: Queue<TestPools> = Queue::new(QueueConfig::builder().prep(prep).build());
        let control = queue.control();
        let snapshot = control.view.read();

        assert!(!control.is_playing());
        assert!(
            snapshot
                .track
                .as_ref()
                .and_then(|track| track.mark)
                .is_none()
        );
        assert_eq!(control.position_seconds(), None);
        assert_eq!(control.duration_seconds(), None);
        assert_eq!(control.rate(), 0.0);
        assert_eq!(snapshot.sample_rate, 0);
    }

    #[kithara::test]
    fn snapshot_reads_all_fields_at_once() {
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let queue: Queue<TestPools> = Queue::new(QueueConfig::builder().prep(prep).build());
        let player: PlayerImpl = PlayerFactory
            .track(PlayerConfig {
                item: TrackId::allocate(),
                slot: Some(Slot::new(0)),
                settings: TrackSettings::default(),
            })
            .expect("valid track settings");
        let mut published = (*queue.view.read()).clone();
        let mut track = player.snapshot();
        track.status = PlayingStatus::Playing {
            since: SessionFrame::new(0),
        };
        track.position = Duration::from_secs(12);
        track.duration = Some(Duration::from_secs(180));
        track.speed = 1.25;
        published.track = Some(track);
        published.slot = Some(SlotSnapshot {
            position: 12.0,
            frontier: 20.0,
            ..SlotSnapshot::default()
        });
        published.sample_rate = 48_000;
        queue.view.publish(published);

        let snapshot = queue.control().view.read();
        let track = snapshot.track.as_ref().expect("published track");
        let slot = snapshot.slot.expect("published mixer slot");
        assert!(!snapshot.deck.suspended && matches!(track.status, PlayingStatus::Playing { .. }));
        assert!((track.position.as_secs_f64() - 12.0).abs() < f64::EPSILON);
        assert!((slot.frontier - 20.0).abs() < f64::EPSILON);
        assert!(
            (track.duration.expect("published duration").as_secs_f64() - 180.0).abs()
                < f64::EPSILON
        );
        assert!((track.speed - 1.25).abs() < f32::EPSILON);
        assert_eq!(snapshot.sample_rate, 48_000);
    }

    #[kithara::test]
    fn playback_view_exposes_held_position_when_no_track_is_published() {
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let queue: Queue<TestPools> = Queue::new(QueueConfig::builder().prep(prep).build());
        let mut snapshot = (*queue.view.read()).clone();
        snapshot.track = None;
        snapshot.requested_position = Some(Duration::from_secs_f64(17.5));
        queue.view.publish(snapshot);

        assert_eq!(queue.control().playback_view().position, Some(17.5));
    }

    #[kithara::test]
    fn track_duration_seconds_ignores_different_active_track() {
        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let queue: Queue<TestPools> = Queue::new(QueueConfig::builder().prep(prep).build());
        let active_id = TrackId::allocate();
        let other_id = TrackId::allocate();
        let player: PlayerImpl = PlayerFactory
            .track(PlayerConfig {
                item: active_id,
                slot: Some(Slot::new(0)),
                settings: TrackSettings::default(),
            })
            .expect("valid track settings");
        let mut snapshot = (*queue.view.read()).clone();
        let mut track = player.snapshot();
        track.duration = Some(Duration::from_secs(180));
        snapshot.track = Some(track);
        queue.view.publish(snapshot);

        assert_eq!(
            queue.control().track_duration_seconds(active_id),
            Some(180.0)
        );
        assert_eq!(queue.control().track_duration_seconds(other_id), None);
    }

    #[kithara::test]
    fn snapshot_retains_pending_route_and_filter_across_later_publications() {
        use kithara_command::mailbox;
        use kithara_play::FilterKnob;
        use kithara_render::bridge::FxSnapshot;

        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let queue: Queue<TestPools> = Queue::new(QueueConfig::builder().prep(prep).build());
        let (postbox, _mailbox) = mailbox::<(), ()>();
        let first = postbox.post(()).expect("open").seq();
        let second = postbox.post(()).expect("open").seq();
        let low_pass = FilterKnob::checked(-0.45).expect("low pass");
        let high_pass = FilterKnob::checked(0.65).expect("high pass");

        let mut pending = (*queue.view.read()).clone();
        pending.deck.pending = vec![
            (
                first,
                DeckParameter::Fx {
                    unit: 0,
                    target: FxTarget::Route,
                },
            ),
            (second, DeckParameter::Filter),
        ];
        pending.deck.mix = DeckMixSettings::builder().filter(low_pass).build();
        queue.view.publish(pending);
        let held = queue.control().snapshot();

        let mut settled = (*held).clone();
        settled.deck.pending.clear();
        settled.deck.mixer.fx.push(FxSnapshot::default());
        settled.deck.mix = DeckMixSettings::builder().filter(high_pass).build();
        queue.view.publish(settled);

        assert!(held.edit_pending(first));
        assert!(held.edit_pending(second));
        assert_eq!(held.fx_route(0), None);
        assert_eq!(held.mix_settings().filter(), low_pass);

        let latest = queue.control().snapshot();
        assert!(!latest.edit_pending(first));
        assert!(!latest.edit_pending(second));
        assert_eq!(latest.fx_route(0), Some(ParameterSnapshot::default()));
        assert_eq!(latest.mix_settings().filter(), high_pass);
    }

    #[kithara::test]
    fn deferred_supersession_distinguishes_applied_from_stale_handover() {
        use kithara_command::{When, mailbox};
        use kithara_play::CrossfadeSettings;

        use super::super::types::{Continuation, PendingHandover, Target};
        use crate::{AdvanceReason, Transition};

        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let mut queue: Queue<TestPools> = Queue::new(QueueConfig::builder().prep(prep).build());
        let (postbox, _mailbox) = mailbox::<(), ()>();
        let seq = postbox.post(()).expect("open").seq();
        let a = TrackId::allocate();
        let b = TrackId::allocate();

        let make_target = |to| Target {
            to,
            transition: Transition::None,
            settings: CrossfadeSettings::default(),
            reason: AdvanceReason::UserSelect,
            playing: true,
            bound: None,
            auto: false,
            stale: None,
            continued: None,
            repeat: None,
            chained: false,
            material: None,
        };

        queue.current = Some(a);
        queue.target = Some(make_target(b));
        queue.pending_handover = Some(PendingHandover {
            seq,
            item: b,
            slot: Slot::new(0),
            replacement: false,
            reason: AdvanceReason::UserSelect,
        });
        let _ = queue.queue_snapshot();

        queue.target = Some(make_target(a));
        queue.record_supersession(b, a);
        let while_held = queue.queue_snapshot();
        assert_eq!(while_held.superseded_transition(), None);

        queue.pending_handover = None;
        queue.current = Some(b);
        let applied = queue.queue_snapshot();
        assert_eq!(applied.superseded_transition(), None);

        let prep_stale = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let mut stale_queue: Queue<TestPools> =
            Queue::new(QueueConfig::builder().prep(prep_stale).build());
        stale_queue.current = Some(a);
        stale_queue.target = Some(make_target(b));
        stale_queue.pending_handover = Some(PendingHandover {
            seq,
            item: b,
            slot: Slot::new(0),
            replacement: false,
            reason: AdvanceReason::UserSelect,
        });
        let _ = stale_queue.queue_snapshot();

        stale_queue.target = Some(make_target(a));
        stale_queue.record_supersession(b, a);
        let while_held_stale = stale_queue.queue_snapshot();
        assert_eq!(while_held_stale.superseded_transition(), None);

        stale_queue.pending_handover = None;
        let stale = stale_queue.queue_snapshot();
        assert_eq!(stale.superseded_transition(), Some((b, a)));

        let prep_cancel = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let mut cancel_queue: Queue<TestPools> =
            Queue::new(QueueConfig::builder().prep(prep_cancel).build());
        let player_a: PlayerImpl = PlayerFactory
            .track(PlayerConfig {
                item: a,
                slot: Some(Slot::new(0)),
                settings: TrackSettings::default(),
            })
            .expect("valid track settings");
        cancel_queue.active.push(super::super::slots::Active {
            item: a,
            signal_origin: 1,
            slot: Slot::new(0),
            role: Role::Current,
            track: player_a,
            load: None,
        });
        cancel_queue.current = Some(a);
        let mut cancel_target = make_target(b);
        cancel_target.playing = false;
        cancel_target.continued = Some(Continuation::Pause(seq));
        cancel_queue.target = Some(cancel_target);
        let armed_cancel = cancel_queue.queue_snapshot();
        cancel_queue.view.publish(armed_cancel);
        let mut rig = kithara_play::mock::DeckRig::<TestPools>::new(DeckMixerConfig::default())
            .expect("deck rig");
        rig.with_outbox(|out| cancel_queue.resume_current(When::Next, out))
            .expect("outbox")
            .expect("resume_current cancels standing manual target");
        let cancelled = cancel_queue.queue_snapshot();
        assert_eq!(cancelled.superseded_transition(), Some((b, a)));

        let prep_refused = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let mut refused_queue: Queue<TestPools> =
            Queue::new(QueueConfig::builder().prep(prep_refused).build());
        refused_queue.current = Some(a);
        refused_queue.target = Some(make_target(b));
        refused_queue.pending_handover = Some(PendingHandover {
            seq,
            item: b,
            slot: Slot::new(0),
            replacement: false,
            reason: AdvanceReason::UserSelect,
        });
        let armed_refused = refused_queue.queue_snapshot();
        refused_queue.view.publish(armed_refused);
        refused_queue.target = None;
        refused_queue.pending_handover = None;
        let refused = refused_queue.queue_snapshot();
        assert_eq!(refused.superseded_transition(), None);

        let prep_paused = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let mut paused_queue: Queue<TestPools> =
            Queue::new(QueueConfig::builder().prep(prep_paused).build());
        paused_queue.current = Some(a);
        let mut paused_target = make_target(b);
        paused_target.playing = false;
        paused_target.continued = Some(Continuation::Pause(seq));
        paused_queue.target = Some(paused_target);
        let armed_paused = paused_queue.queue_snapshot();
        paused_queue.view.publish(armed_paused);
        paused_queue.target = None;
        let refused_paused = paused_queue.queue_snapshot();
        assert_eq!(refused_paused.superseded_transition(), None);
    }

    #[kithara::test]
    fn confirmed_position_retains_across_pause_and_clears_on_segment_voice_or_epoch_change() {
        use kithara_render::{LaneFrame, bridge::SlotMark};
        use kithara_signal::SessionEpoch;

        let prep = ResourcePrep::builder()
            .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
            .build();
        let mut queue: Queue<TestPools> = Queue::new(QueueConfig::builder().prep(prep).build());
        let a = TrackId(1);
        let b = TrackId(2);
        let receiver_a = Some((Role::Current, 1));
        let receiver_b = Some((Role::Current, 2));
        let epoch = SessionEpoch::new(1);
        queue.deck.mixer.epoch = Some(epoch);

        let mut unstarted = PlayerFactory
            .track(PlayerConfig {
                item: a,
                slot: Some(Slot::new(0)),
                settings: TrackSettings::default(),
            })
            .expect("valid track settings")
            .snapshot()
            .as_ref()
            .clone();
        unstarted.position = Duration::from_secs(12);
        let initial = queue.view.read();
        assert_eq!(
            queue.confirmed_position(&initial, Some(&unstarted), receiver_a),
            None
        );

        let mut active = unstarted.clone();
        active.consumed_epoch = Some(epoch);
        active.mark = Some(SlotMark {
            session: SessionFrame::new(0),
            lane: LaneFrame {
                segment: active.segment,
                frame: 256,
            },
            position: Duration::from_secs(12),
        });
        assert_eq!(
            queue.confirmed_position(&initial, Some(&active), receiver_a),
            Some(Duration::from_secs(12))
        );

        let mut playing_snapshot = queue.queue_snapshot();
        playing_snapshot.receiver = receiver_a;
        playing_snapshot.track = Some(active.clone());
        playing_snapshot.confirmed_position = Some(Duration::from_secs(12));
        queue.view.publish(playing_snapshot);

        let paused = unstarted.clone();
        let published = queue.view.read();
        assert_eq!(
            queue.confirmed_position(&published, Some(&paused), receiver_a),
            Some(Duration::from_secs(12))
        );

        let mut sought = paused.clone();
        sought.segment = active.segment.next();
        assert_eq!(
            queue.confirmed_position(&published, Some(&sought), receiver_a),
            None
        );

        let mut replaced = paused.clone();
        replaced.item = b;
        assert_eq!(
            queue.confirmed_position(&published, Some(&replaced), receiver_b),
            None
        );

        let next_epoch = SessionEpoch::new(999);
        assert_ne!(next_epoch, epoch);
        queue.deck.mixer.epoch = Some(next_epoch);
        assert_eq!(
            queue.confirmed_position(&published, Some(&paused), receiver_a),
            None
        );
    }
}
