use std::{collections::BTreeMap, vec};

use kithara_audio::{AudioObserver, AudioObserverSlot};
use kithara_bufpool::HasPool;
use kithara_decode::TrackMetadata;
use kithara_events::TrackId;
use kithara_platform::{maybe_send::BoxFuture, sync::Arc, time::Duration};
use kithara_play::{OpenRequest, Position, ResourceOpen, SourceFailure};
use tracing::debug;

use crate::{
    error::QueueError,
    event::{QueueEvent, TrackStatus},
    loading::TrackLoad,
};

#[derive(Debug, Clone, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct TrackEntry {
    /// The URL or path when the source has a UTF-8 location.
    pub url: Option<String>,
    pub name: String,
    pub search_text: String,
    /// The source's metadata, filled from decoder tags once the resource is admitted.
    /// The cover read from the source's artwork becomes its artwork.
    #[field(get)]
    metadata: TrackMetadata,
    #[cfg(feature = "sources")]
    #[field(get)]
    analysis: sources::TrackAnalysisState,
    #[cfg(feature = "sources")]
    #[field(get)]
    beat_grid: sources::BeatGridSlot,
    #[cfg(feature = "sources")]
    pub beat_grid_requested: bool,
    pub id: TrackId,
    pub status: TrackStatus,
    pub source_changing: bool,
    pub source_failed: bool,
    #[cfg(feature = "sources")]
    pub protocol: sources::ProtocolSlot,
}

fn search_text(metadata: &TrackMetadata, name: &str) -> String {
    let stem = std::path::Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name);
    [
        metadata.title.as_deref(),
        metadata.artist.as_deref(),
        metadata.album.as_deref(),
        metadata.album_artist.as_deref(),
        metadata.initial_key.as_deref(),
        Some(stem),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<&str>>()
    .join(" ")
    .to_lowercase()
}

type Opener<S> = dyn Fn(OpenRequest<S>) -> BoxFuture<'static, ResourceOpen> + Send + Sync;

/// Each selection can open the same track again.
#[cfg_attr(feature = "sources", derive(derive_more::From))]
#[non_exhaustive]
#[derive_where::derive_where(Clone; S: HasPool<u8> + Send + Sync + 'static)]
pub enum TrackSource<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    Opener {
        name: Arc<str>,
        open: Arc<Opener<S>>,
    },
    #[cfg(feature = "sources")]
    #[from]
    Uri(String),
    #[cfg(feature = "sources")]
    #[from]
    Config(Box<sources::ResourceConfig<S>>),
}

impl<S> TrackSource<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn metadata(&self) -> Option<&TrackMetadata> {
        sources::metadata(self)
    }

    /// The URL or path when the source has a UTF-8 location.
    #[must_use]
    pub fn uri(&self) -> Option<&str> {
        sources::uri(self)
    }
}

/// Single owner of everything the queue knows about one track. Dropping the
/// record aborts its load through [`TrackLoad`].
pub(crate) struct TrackRecord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) load: Option<TrackLoad>,
    pub(crate) url: Option<String>,
    pub(crate) name: String,
    search_text: String,
    pub(crate) metadata: TrackMetadata,
    sources: sources::RecordSources,
    pub(crate) id: TrackId,
    pub(crate) source: TrackSource<S>,
    source_change: Option<SourceChange<S>>,
    source_failed: bool,
    logical_duration: Option<Duration>,
    pub(crate) initial_position: Position,
    pub(crate) status: TrackStatus,
    observer: AudioObserverSlot,
}

impl<S> TrackRecord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn new(
        id: TrackId,
        name: String,
        source: TrackSource<S>,
        initial_position: Position,
    ) -> Self {
        let metadata = source.metadata().cloned().unwrap_or_default();
        let search_text = search_text(&metadata, &name);
        Self {
            id,
            name,
            search_text,
            metadata,
            sources: sources::RecordSources::default(),
            url: source.uri().map(str::to_string),
            status: TrackStatus::Pending,
            source,
            source_change: None,
            source_failed: false,
            logical_duration: None,
            initial_position,
            load: None,
            observer: AudioObserverSlot::default(),
        }
    }

    pub(crate) fn entry(&self) -> TrackEntry {
        sources::build_entry(self)
    }

    fn load_cancelled(&self) -> bool {
        self.load
            .as_ref()
            .is_some_and(|load| load.token().is_cancelled())
    }
}

struct SourceChange<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    source: TrackSource<S>,
    position: Position,
    previous_status: TrackStatus,
    previous_protocol: sources::ProtocolSlot,
}

pub(crate) struct TrackRow<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) entry: TrackEntry,
    pub(crate) source: TrackSource<S>,
    pub(crate) observer: AudioObserverSlot,
}

/// Authoritative store for the queue's track list.
///
/// Single owner of `Vec<TrackRecord>`, held by the [`Queue`](crate::Queue)
/// alone; load outcomes arrive through the deck track that opened it.
/// Every status change must use [`Tracks::set_status`] or the load ops below.
/// They record [`QueueEvent::TrackStatusChanged`] so rows and events stay in sync.
/// Every edit moves [`Tracks::revision`] to mark published rows out of date.
#[derive_where::derive_where(Default)]
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Tracks<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    #[field(get, vis = "pub(crate)", copy)]
    revision: u64,
    artifact_reads: sources::ArtifactReads,
    total_nanos: u128,
    durations: BTreeMap<Duration, usize>,
    events: Vec<QueueEvent>,
    #[field(get, vis = "pub(crate)")]
    records: Vec<TrackRecord<S>>,
}

impl<S> Tracks<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) fn total_duration(&self) -> Duration {
        let seconds = self.total_nanos / 1_000_000_000;
        let nanos = self.total_nanos % 1_000_000_000;
        u64::try_from(seconds).map_or(Duration::MAX, |seconds| {
            Duration::from_secs(seconds)
                + Duration::from_nanos(
                    u64::try_from(nanos).expect("nanosecond remainder below one billion fits u64"),
                )
        })
    }

    pub(crate) fn max_duration(&self) -> Option<Duration> {
        self.durations
            .last_key_value()
            .map(|(duration, _)| *duration)
    }

    fn change_duration(&mut self, previous: Option<Duration>, next: Option<Duration>) {
        if previous == next {
            return;
        }
        if let Some(previous) = previous {
            self.total_nanos -= previous.as_nanos();
            if let std::collections::btree_map::Entry::Occupied(mut entry) =
                self.durations.entry(previous)
            {
                *entry.get_mut() -= 1;
                if *entry.get() == 0 {
                    entry.remove();
                }
            }
        }
        if let Some(next) = next {
            self.total_nanos += next.as_nanos();
            *self.durations.entry(next).or_default() += 1;
        }
    }

    pub(crate) fn remove(&mut self, index: usize) -> TrackRecord<S> {
        let record = self.records_mut().remove(index);
        self.change_duration(record.logical_duration, None);
        record
    }

    pub(crate) fn clear(&mut self) {
        self.records_mut().clear();
        self.total_nanos = 0;
        self.durations.clear();
    }

    #[cfg(test)]
    pub(crate) fn attach_observer(&self, id: TrackId, observer: Box<dyn AudioObserver>) {
        if let Some(record) = self.find(id) {
            record.observer.attach(observer);
        }
    }

    pub(crate) fn begin_load(&mut self, id: TrackId, load: TrackLoad) {
        let Some(record) = self.record_mut(id) else {
            return;
        };
        sources::set_load_protocol(record, &load);
        record.load = Some(load);
        if !matches!(record.status, TrackStatus::Loading | TrackStatus::Slow) {
            self.set_status(id, TrackStatus::Loading);
        }
    }

    pub(crate) fn cancel_loads(&mut self) {
        sources::cancel_loads(self);
    }

    fn cancel_pending(&mut self) {
        let loading: Vec<TrackId> = self
            .records
            .iter()
            .filter(|record| record.load.is_some())
            .map(|record| record.id)
            .collect();
        for id in loading {
            self.set_status(id, TrackStatus::Cancelled);
        }
    }

    pub(crate) fn commit_source(&mut self, id: TrackId, duration: Option<Duration>) -> bool {
        let Some(record) = self.record_mut(id) else {
            return false;
        };
        let Some(change) = record.source_change.take() else {
            return false;
        };
        record.url = change.source.uri().map(str::to_owned);
        record.source = change.source;
        let previous = record.logical_duration;
        let next = duration.or(previous);
        record.logical_duration = next;
        record.search_text = search_text(&record.metadata, &record.name);
        self.change_duration(previous, next);
        true
    }

    pub(crate) fn drain_events(&mut self) -> vec::Drain<'_, QueueEvent> {
        self.events.drain(..)
    }

    /// Fail `id` with `error`, classified from its typed causes. Its load
    /// gives the track's token up rather than cancelling it: a cover read
    /// beside the load still lands. Returns the failure the track took.
    pub(crate) fn fail(&mut self, id: TrackId, error: &QueueError) -> SourceFailure {
        let failure = failure_of(error);
        self.fail_with(id, failure.clone());
        failure
    }

    pub(crate) fn fail_with(&mut self, id: TrackId, failure: SourceFailure) {
        if let Some(mut load) = self.record_mut(id).and_then(|record| record.load.take()) {
            load.disarm();
        }
        self.set_status(id, TrackStatus::Failed(failure));
    }

    pub(crate) fn fail_source(&mut self, id: TrackId) {
        self.restore_source(id);
        if let Some(record) = self.record_mut(id) {
            record.source_failed = true;
        }
    }

    fn find(&self, id: TrackId) -> Option<&TrackRecord<S>> {
        self.records.iter().find(|record| record.id == id)
    }

    pub(crate) fn known_duration(
        &mut self,
        id: TrackId,
        own: Option<Duration>,
    ) -> Option<Duration> {
        let previous = self.find(id)?.logical_duration;
        let next = own.or(previous);
        if next != previous {
            self.record_mut(id)?.logical_duration = next;
            self.change_duration(previous, next);
        }
        next
    }

    pub(crate) fn load_spec(&self, id: TrackId) -> Option<(TrackSource<S>, Position)> {
        self.find(id).map(|record| {
            record.source_change.as_ref().map_or_else(
                || (record.source.clone(), record.initial_position),
                |change| (change.source.clone(), change.position),
            )
        })
    }

    /// Records that `id` opened on the deck or in the background.
    /// Passes the token to the resource, fills unset metadata, and marks `Loaded`.
    /// Returns `false` if cancelled, leaving the track `Cancelled` for release.
    /// A record outside `Loading` or `Slow` returns `false` without changing revision.
    pub(crate) fn loaded(&mut self, id: TrackId, metadata: &TrackMetadata) -> bool {
        let Some(record) = self.find(id) else {
            return false;
        };
        if !matches!(record.status, TrackStatus::Loading | TrackStatus::Slow) {
            return false;
        }
        if record.load_cancelled() {
            self.set_status(id, TrackStatus::Cancelled);
            return false;
        }
        let Some(record) = self.record_mut(id) else {
            return false;
        };
        if let Some(mut load) = record.load.take() {
            load.disarm();
        }
        let previous = record.metadata.clone();
        record.metadata.fill_missing_from(metadata);
        record.search_text = search_text(&record.metadata, &record.name);
        if previous != record.metadata {
            self.events.push(QueueEvent::TrackMetadataChanged { id });
        }
        self.set_status(id, TrackStatus::Loaded);
        true
    }

    fn record_mut(&mut self, id: TrackId) -> Option<&mut TrackRecord<S>> {
        self.records_mut().iter_mut().find(|record| record.id == id)
    }

    /// The records for a direct edit. Callers that only flip status
    /// must use [`Self::set_status`].
    pub(crate) fn records_mut(&mut self) -> &mut Vec<TrackRecord<S>> {
        self.revision += 1;
        &mut self.records
    }

    /// `id`'s open was refused with `failure`. Returns whether to ask again.
    ///
    /// A cancel is the last word on a load, whatever its open ended with.
    /// A retryable refusal keeps a `wanted` track loading until the network answers.
    /// An unwanted load fails. A track no longer loading has nothing to fail.
    pub(crate) fn refused(
        &mut self,
        id: TrackId,
        failure: &SourceFailure,
        asks_again: bool,
        wanted: bool,
    ) -> bool {
        let Some(record) = self.find(id) else {
            return false;
        };
        if !matches!(record.status, TrackStatus::Loading | TrackStatus::Slow) {
            return false;
        }
        if record.load_cancelled() {
            self.set_status(id, TrackStatus::Cancelled);
            return false;
        }
        if asks_again && wanted {
            debug!(?id, %failure, "a wanted load failed on a cause a later ask can answer; asking again");
            return true;
        }
        self.fail_with(id, failure.clone());
        false
    }

    pub(crate) fn restore_source(&mut self, id: TrackId) -> bool {
        let Some(record) = self.record_mut(id) else {
            return false;
        };
        let Some(change) = record.source_change.take() else {
            return false;
        };
        drop(record.load.take());
        sources::restore_protocol(record, &change);
        self.set_status(id, change.previous_status);
        true
    }

    pub(crate) fn rows(&self) -> Arc<[TrackRow<S>]> {
        self.records
            .iter()
            .map(|record| TrackRow {
                entry: record.entry(),
                source: record.source.clone(),
                observer: record.observer.clone(),
            })
            .collect()
    }

    /// Set `record.status` and record [`QueueEvent::TrackStatusChanged`] when
    /// it differs from the status the track had.
    /// `Cancelled` also aborts the track's live load: a cancelled track never
    /// keeps loading.
    /// No-op when `id` is not present (caller raced `Queue::remove`).
    pub(crate) fn set_status(&mut self, id: TrackId, status: TrackStatus) {
        let Some(record) = self.record_mut(id) else {
            return;
        };
        let changed = record.status != status;
        record.status = status.clone();
        let aborted = matches!(status, TrackStatus::Cancelled)
            .then(|| record.load.take())
            .flatten();
        drop(aborted);
        if changed {
            self.events
                .push(QueueEvent::TrackStatusChanged { id, status });
        }
    }

    pub(crate) fn stage_source(
        &mut self,
        id: TrackId,
        source: TrackSource<S>,
        position: Position,
    ) -> Result<(), QueueError> {
        let record = self.record_mut(id).ok_or(QueueError::UnknownTrackId(id))?;
        if record.source_change.is_some() {
            return Err(QueueError::NotReady(id));
        }
        record.source_change = Some(SourceChange {
            source,
            position,
            previous_status: record.status.clone(),
            previous_protocol: sources::current_protocol(record),
        });
        record.source_failed = false;
        Ok(())
    }

    delegate::delegate! {
        to self {
            #[expr($.map(|record| Box::new(record.observer.relay()) as Box<dyn AudioObserver>))]
            #[call(find)]
            pub(crate) fn observer(&self, id: TrackId) -> Option<Box<dyn AudioObserver>>;
            #[expr($.is_some_and(|record| record.source_change.is_some()))]
            #[call(find)]
            pub(crate) fn is_changing_source(&self, id: TrackId) -> bool;
            #[expr($.map(|record| &record.status))]
            #[call(find)]
            pub(crate) fn status(&self, id: TrackId) -> Option<&TrackStatus>;
        }
    }
}

#[cfg(feature = "sources")]
mod sources {
    use std::num::NonZeroU32;

    use kithara_analysis::TrackAnalysis;
    use kithara_beat::BeatGridModel;
    use kithara_bufpool::HasPool;
    use kithara_decode::TrackMetadata;
    use kithara_events::TrackId;
    use kithara_platform::{CancelToken, sync::Arc};
    pub(super) use kithara_play::ResourceConfig;
    use kithara_play::{
        AnalysisSource, ArtifactState, BeatGridSource, ResourceSrc, SourceProtocol,
    };

    use super::{SourceChange, TrackEntry, TrackRecord, TrackSource, Tracks};
    use crate::{
        event::{QueueEvent, TrackStatus},
        loading::{AnalysisRead, ArtifactClaim, BeatGridRead, LoadReport, TrackLoad},
    };

    pub(super) type ArtifactReads = u64;
    pub(super) type BeatGridSlot = Option<Result<Arc<BeatGridModel>, String>>;
    pub(super) type ProtocolSlot = Option<SourceProtocol>;
    pub(super) type TrackAnalysisState = ArtifactState<TrackAnalysis<Option<NonZeroU32>>>;

    pub(super) struct RecordSources {
        analysis: ArtifactState<TrackAnalysis>,
        analysis_read: Option<ArtifactClaim>,
        beat_grid: BeatGridSlot,
        beat_grid_read: Option<ArtifactClaim>,
        protocol: ProtocolSlot,
    }

    impl Default for RecordSources {
        fn default() -> Self {
            Self {
                analysis: ArtifactState::NotRequested,
                analysis_read: None,
                beat_grid: None,
                beat_grid_read: None,
                protocol: None,
            }
        }
    }

    pub(super) fn metadata<S>(source: &TrackSource<S>) -> Option<&TrackMetadata>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        match source {
            TrackSource::Config(config) => config.metadata(),
            TrackSource::Uri(_) | TrackSource::Opener { .. } => None,
        }
    }

    pub(super) fn uri<S>(source: &TrackSource<S>) -> Option<&str>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        match source {
            TrackSource::Opener { .. } => None,
            TrackSource::Uri(s) => Some(s),
            TrackSource::Config(cfg) => match cfg.source() {
                ResourceSrc::Url(url) => Some(url.as_str()),
                ResourceSrc::Path(path) => path.to_str(),
            },
        }
    }

    pub(super) fn build_entry<S>(record: &TrackRecord<S>) -> TrackEntry
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        TrackEntry {
            id: record.id,
            name: record.name.clone(),
            search_text: record.search_text.clone(),
            metadata: record.metadata.clone(),
            analysis: record.sources.analysis.clone(),
            beat_grid: record.sources.beat_grid.clone(),
            beat_grid_requested: record.source.beat_grid().is_some(),
            url: record.url.clone(),
            status: record.status.clone(),
            source_changing: record.source_change.is_some(),
            source_failed: record.source_failed,
            protocol: record
                .source_change
                .as_ref()
                .map_or(record.sources.protocol, |change| change.previous_protocol),
        }
    }

    pub(super) fn current_protocol<S>(record: &TrackRecord<S>) -> ProtocolSlot
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        record.sources.protocol
    }

    pub(super) fn set_load_protocol<S>(record: &mut TrackRecord<S>, load: &TrackLoad)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        record.sources.protocol = load.protocol();
    }

    pub(super) fn restore_protocol<S>(record: &mut TrackRecord<S>, change: &SourceChange<S>)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        record.sources.protocol = change.previous_protocol;
    }

    pub(super) fn cancel_loads<S>(tracks: &mut Tracks<S>)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let mut grids_changed = false;
        for record in &mut tracks.records {
            if let Some(read) = record.sources.beat_grid_read.take() {
                drop(read);
                if record.sources.beat_grid.is_none() {
                    record.sources.beat_grid = Some(Err(
                        "the queue closed before the beat grid arrived".to_owned(),
                    ));
                    tracks
                        .events
                        .push(QueueEvent::TrackBeatGridChanged { id: record.id });
                    grids_changed = true;
                }
            }
        }
        if grids_changed {
            tracks.revision += 1;
        }
        tracks.cancel_pending();
        let reading: Vec<TrackId> = tracks
            .records
            .iter()
            .filter(|record| matches!(record.sources.analysis, ArtifactState::Loading))
            .map(|record| record.id)
            .collect();
        for id in reading {
            if let Some(record) = tracks.record_mut(id) {
                drop(record.sources.analysis_read.take());
                record.sources.analysis = ArtifactState::Failed;
            }
            tracks.events.push(QueueEvent::TrackAnalysisChanged { id });
        }
    }

    impl<S> TrackSource<S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        pub(crate) fn analysis(&self) -> Option<&AnalysisSource> {
            match self {
                Self::Config(config) => config.analysis(),
                Self::Uri(_) | Self::Opener { .. } => None,
            }
        }

        pub(crate) fn beat_grid(&self) -> Option<&BeatGridSource> {
            match self {
                Self::Config(config) => config.beat_grid(),
                Self::Uri(_) | Self::Opener { .. } => None,
            }
        }
    }

    impl<S> From<&str> for TrackSource<S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        fn from(s: &str) -> Self {
            Self::Uri(s.to_string())
        }
    }

    impl<S> From<ResourceConfig<S>> for TrackSource<S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        fn from(c: ResourceConfig<S>) -> Self {
            Self::Config(Box::new(c))
        }
    }

    impl<S> Tracks<S>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        pub(crate) fn apply_report(&mut self, report: LoadReport) {
            match report {
                LoadReport::Slow { id, watch } => {
                    if !watch.is_cancelled() {
                        self.set_status(id, TrackStatus::Slow);
                    }
                }
                LoadReport::Protocol {
                    id,
                    watch,
                    protocol,
                } => {
                    if !watch.is_cancelled()
                        && let Some(record) = self.record_mut(id)
                        && record.sources.protocol != Some(protocol)
                    {
                        record.sources.protocol = Some(protocol);
                        self.events.push(QueueEvent::TrackProtocolChanged { id });
                    }
                }
                LoadReport::Cover { id, load, cover } => self.place_cover(id, &load, cover),
                LoadReport::Analysis { id, read, analysis } => {
                    self.place_analysis(id, read, analysis);
                }
                LoadReport::BeatGrid { id, read, grid } => self.place_beat_grid(id, read, grid),
            }
        }

        /// Begin `id`'s analysis read for the request its source carries now,
        /// under a child of `master`. The read the track held is cancelled; a
        /// source without a request leaves the track not requested. A change of
        /// state records [`QueueEvent::TrackAnalysisChanged`].
        pub(crate) fn begin_analysis(
            &mut self,
            id: TrackId,
            master: &CancelToken,
        ) -> Option<AnalysisRead<S>> {
            self.artifact_reads += 1;
            let number = self.artifact_reads;
            let record = self.record_mut(id)?;
            drop(record.sources.analysis_read.take());
            let read = match &record.source {
                TrackSource::Config(config) => config.analysis().map(|source| AnalysisRead {
                    id,
                    number,
                    token: master.child(),
                    config: (**config).clone(),
                    source: source.clone(),
                }),
                TrackSource::Uri(_) | TrackSource::Opener { .. } => None,
            };
            let state = match &read {
                Some(read) => {
                    record.sources.analysis_read =
                        Some(ArtifactClaim::new(read.token.clone(), number));
                    ArtifactState::Loading
                }
                None => ArtifactState::NotRequested,
            };
            let changed = !matches!(
                (&record.sources.analysis, &state),
                (ArtifactState::Loading, ArtifactState::Loading)
                    | (ArtifactState::NotRequested, ArtifactState::NotRequested)
            );
            record.sources.analysis = state;
            if changed {
                self.events.push(QueueEvent::TrackAnalysisChanged { id });
            }
            read
        }

        pub(crate) fn begin_beat_grid(
            &mut self,
            id: TrackId,
            master: &CancelToken,
        ) -> Option<BeatGridRead<S>> {
            self.artifact_reads += 1;
            let number = self.artifact_reads;
            let record = self.record_mut(id)?;
            let previous = record.sources.beat_grid_read.take();
            let requested_before = previous.is_some() || record.sources.beat_grid.is_some();
            drop(previous);
            record.sources.beat_grid = None;
            let read = match &record.source {
                TrackSource::Config(config) => config.beat_grid().map(|source| BeatGridRead {
                    id,
                    number,
                    token: master.child(),
                    config: (**config).clone(),
                    source: source.clone(),
                }),
                TrackSource::Uri(_) | TrackSource::Opener { .. } => None,
            };
            if let Some(read) = &read {
                record.sources.beat_grid_read =
                    Some(ArtifactClaim::new(read.token.clone(), number));
            }
            if requested_before || read.is_some() {
                self.events.push(QueueEvent::TrackBeatGridChanged { id });
            }
            read
        }

        /// Place `id`'s analysis result `read` and record [`QueueEvent::TrackAnalysisChanged`].
        /// Drops the answer if the track was removed or its request changed.
        pub(crate) fn place_analysis(
            &mut self,
            id: TrackId,
            read: u64,
            analysis: Option<Arc<TrackAnalysis<Option<NonZeroU32>>>>,
        ) {
            let Some(record) = self.record_mut(id) else {
                return;
            };
            if !record
                .sources
                .analysis_read
                .as_ref()
                .is_some_and(|claim| claim.holds(read))
            {
                return;
            }
            record.sources.analysis = analysis.map_or(ArtifactState::Failed, ArtifactState::Ready);
            self.events.push(QueueEvent::TrackAnalysisChanged { id });
        }

        pub(crate) fn place_beat_grid(
            &mut self,
            id: TrackId,
            read: u64,
            grid: Result<Arc<BeatGridModel>, String>,
        ) {
            let Some(record) = self.record_mut(id) else {
                return;
            };
            if !record
                .sources
                .beat_grid_read
                .as_ref()
                .is_some_and(|claim| claim.holds(read))
            {
                return;
            }
            record.sources.beat_grid = Some(grid);
            self.events.push(QueueEvent::TrackBeatGridChanged { id });
        }

        /// Place the cover a load read for `id` and record
        /// [`QueueEvent::TrackMetadataChanged`], unless that load's token `load`
        /// is cancelled: a superseded load's cover is dropped.
        pub(crate) fn place_cover(&mut self, id: TrackId, load: &CancelToken, cover: Arc<Vec<u8>>) {
            if load.is_cancelled() {
                return;
            }
            let Some(record) = self.record_mut(id) else {
                return;
            };
            record.metadata.artwork = Some(cover);
            record.metadata.artwork_mime = None;
            self.events.push(QueueEvent::TrackMetadataChanged { id });
        }

        delegate::delegate! {
            to self {
                #[expr($.and_then(|record| record.source.analysis().cloned()))]
                #[call(find)]
                pub(crate) fn analysis_request(&self, id: TrackId) -> Option<AnalysisSource>;
                #[expr($?.source.beat_grid().cloned())]
                #[call(find)]
                pub(crate) fn beat_grid_request(&self, id: TrackId) -> Option<BeatGridSource>;
            }
        }
    }
}

#[cfg(not(feature = "sources"))]
mod sources {
    use kithara_bufpool::HasPool;
    use kithara_decode::TrackMetadata;

    use super::{SourceChange, TrackEntry, TrackRecord, TrackSource, Tracks};
    use crate::loading::TrackLoad;

    pub(super) type ArtifactReads = ();
    pub(super) type ProtocolSlot = ();

    #[derive(Default)]
    pub(super) struct RecordSources;

    pub(super) fn metadata<S>(_source: &TrackSource<S>) -> Option<&TrackMetadata>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        None
    }

    pub(super) fn uri<S>(_source: &TrackSource<S>) -> Option<&str>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        None
    }

    pub(super) fn build_entry<S>(record: &TrackRecord<S>) -> TrackEntry
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        TrackEntry {
            id: record.id,
            name: record.name.clone(),
            search_text: record.search_text.clone(),
            metadata: record.metadata.clone(),
            url: record.url.clone(),
            status: record.status.clone(),
            source_changing: record.source_change.is_some(),
            source_failed: record.source_failed,
        }
    }

    pub(super) fn current_protocol<S>(_record: &TrackRecord<S>) -> ProtocolSlot
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
    }

    pub(super) fn set_load_protocol<S>(_record: &mut TrackRecord<S>, _load: &TrackLoad)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
    }

    pub(super) fn restore_protocol<S>(_record: &mut TrackRecord<S>, _change: &SourceChange<S>)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
    }

    pub(super) fn cancel_loads<S>(tracks: &mut Tracks<S>)
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        tracks.cancel_pending();
    }
}

/// The failure a queue error describes.
/// [`QueueError::Play`] is transparent, so the classifier inspects the play error itself.
/// A failure already classified by the engine stays unchanged.
pub(crate) fn failure_of(error: &QueueError) -> SourceFailure {
    match error {
        QueueError::Play(play_error) => SourceFailure::classify(play_error),
        error => SourceFailure::classify(error),
    }
}

#[cfg(test)]
mod tests {
    use kithara_assets::AssetStore;
    use kithara_audio::{AudioObserveError, AudioObserver};
    use kithara_platform::{
        CancelToken,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use kithara_play::{
        BeatGridSource, PlayError, ResourceConfig, ResourceSrc, SourceFailureKind, SourceProtocol,
    };
    use kithara_signal::{AudioChunk, AudioChunkInfo};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        loading::{LoadReport, tests::config},
        test_pools::{TestPools, pools, sample_buffer},
    };

    #[kithara::test]
    fn metadata_arrival_preserves_explicit_fields_and_publishes_search_and_event() {
        let id = TrackId(1);
        let mut tracks = Tracks::default();
        let source = ResourceConfig::for_src(ResourceSrc::Path(
            "/music/Artist/Album/01 - Track.mp3".into(),
        ))
        .store(AssetStore::builder(pools()).build())
        .metadata(TrackMetadata {
            title: Some("Explicit".into()),
            ..TrackMetadata::default()
        })
        .build();
        tracks.records_mut().push(TrackRecord::<TestPools>::new(
            id,
            "01 - Track.mp3".into(),
            source.into(),
            Position::ZERO,
        ));
        begin(&mut tracks, id);
        let tags = TrackMetadata {
            title: Some("Container".into()),
            artist: Some("ARTIST".into()),
            album_artist: Some("Various".into()),
            initial_key: Some("Am".into()),
            ..TrackMetadata::default()
        };
        let before = tracks.rows();
        assert!(tracks.loaded(id, &tags));
        let rows = tracks.rows();
        assert_eq!(rows[0].entry.metadata().title.as_deref(), Some("Explicit"));
        assert_eq!(rows[0].entry.metadata().artist.as_deref(), Some("ARTIST"));
        assert_eq!(
            rows[0].entry.search_text,
            "explicit artist various am 01 - track"
        );
        assert!(before[0].entry.metadata().artist.is_none());
        assert_eq!(tracks.drain_events().filter(|event| matches!(event, QueueEvent::TrackMetadataChanged { id: changed } if *changed == id)).count(), 1);
        assert!(!tracks.loaded(id, &tags));
        assert_eq!(tracks.drain_events().count(), 0);
    }

    #[kithara::test]
    fn asynchronous_cover_replacement_clears_the_previous_mime() {
        let id = TrackId(1);
        let mut tracks = tracks_with(id);
        let load = begin(&mut tracks, id);
        tracks.loaded(
            id,
            &TrackMetadata {
                artwork: Some(Arc::new(vec![1])),
                artwork_mime: Some("image/png".into()),
                ..TrackMetadata::default()
            },
        );
        let replacement = Arc::new(vec![2, 3]);
        tracks.place_cover(id, &load, Arc::clone(&replacement));
        let rows = tracks.rows();
        assert_eq!(
            rows[0].entry.metadata().artwork.as_ref(),
            Some(&replacement)
        );
        assert!(rows[0].entry.metadata().artwork_mime.is_none());
        load.cancel();
        tracks.place_cover(id, &load, Arc::new(vec![4]));
        assert_eq!(
            tracks.rows()[0].entry.metadata().artwork.as_ref(),
            Some(&replacement)
        );
    }

    #[kithara::test]
    #[case::unresolved(None)]
    #[case::known(Some(Duration::from_secs(10)))]
    fn unchanged_duration_preserves_row_revision(#[case] duration: Option<Duration>) {
        let id = TrackId(1);
        let mut tracks = tracks_with(id);
        let expected = tracks.known_duration(id, duration);
        let revision = tracks.revision();
        assert_eq!(tracks.known_duration(id, duration), expected);
        assert_eq!(tracks.revision(), revision);
        assert_eq!(tracks.known_duration(id, None), expected);
        assert_eq!(tracks.revision(), revision);
    }

    #[kithara::test]
    fn saturated_duration_total_recovers_after_removal() {
        let mut tracks = tracks_with(TrackId(1));
        tracks.records_mut().push(TrackRecord::new(
            TrackId(2),
            "two".into(),
            "https://x/b.mp3".into(),
            Position::ZERO,
        ));
        tracks.known_duration(TrackId(1), Some(Duration::MAX));
        tracks.known_duration(TrackId(2), Some(Duration::from_secs(1)));
        assert_eq!(tracks.total_duration(), Duration::MAX);
        tracks.remove(0);
        assert_eq!(tracks.total_duration(), Duration::from_secs(1));
    }

    #[kithara::test]
    fn duration_index_handles_updates_duplicate_maxima_removal_and_clear() {
        let first = TrackId(1);
        let second = TrackId(2);
        let mut tracks = tracks_with(first);
        tracks.records_mut().push(TrackRecord::new(
            second,
            "two".into(),
            "https://x/b.mp3".into(),
            Position::ZERO,
        ));
        assert_eq!(tracks.total_duration(), Duration::ZERO);
        assert_eq!(tracks.max_duration(), None);
        tracks.known_duration(first, Some(Duration::from_secs(10)));
        tracks.known_duration(second, Some(Duration::from_secs(10)));
        assert_eq!(tracks.total_duration(), Duration::from_secs(20));
        assert_eq!(tracks.max_duration(), Some(Duration::from_secs(10)));
        tracks.known_duration(first, Some(Duration::from_secs(3)));
        assert_eq!(tracks.total_duration(), Duration::from_secs(13));
        tracks.remove(1);
        assert_eq!(tracks.total_duration(), Duration::from_secs(3));
        assert_eq!(tracks.max_duration(), Some(Duration::from_secs(3)));
        tracks.clear();
        assert_eq!(tracks.total_duration(), Duration::ZERO);
        assert_eq!(tracks.max_duration(), None);
    }

    #[kithara::test]
    #[case::from_str("https://example.com/song.mp3")]
    #[case::from_string("https://example.com/track.m3u8")]
    fn track_source_from_string_kind(#[case] url: &str) {
        let owned = url.to_string();
        let from_owned: TrackSource<TestPools> = owned.into();
        assert_eq!(from_owned.uri(), Some(url));
        let from_ref: TrackSource<TestPools> = url.into();
        assert_eq!(from_ref.uri(), Some(url));
    }

    #[kithara::test]
    fn track_source_from_resource_config() {
        let src =
            ResourceSrc::parse("https://example.com/a.mp3").expect("BUG: hard-coded URL is valid");
        let cfg = ResourceConfig::for_src(src)
            .store(AssetStore::builder(pools()).build())
            .build();
        let src: TrackSource<TestPools> = cfg.into();
        assert!(matches!(src, TrackSource::Config(_)));
        assert_eq!(src.uri(), Some("https://example.com/a.mp3"));
    }

    fn status(tracks: &Tracks<TestPools>) -> TrackStatus {
        tracks.records()[0].status.clone()
    }

    fn refusal(reason: &str) -> QueueError {
        QueueError::Resource(reason.to_owned())
    }

    fn refusal_failure(reason: &str) -> SourceFailure {
        failure_of(&refusal(reason))
    }

    #[kithara::test]
    fn a_queue_error_yields_the_failure_it_carries() {
        let classified = SourceFailure::new(
            SourceFailureKind::RateLimited {
                retry_after_secs: Some(12),
            },
            "HTTP 429",
        );

        assert_eq!(
            failure_of(&QueueError::Play(PlayError::ItemFailed(classified.clone()))),
            classified
        );
        let text = failure_of(&QueueError::InvalidUrl("not a url".to_owned()));
        assert_eq!(text.kind, SourceFailureKind::Other);
        assert_eq!(text.detail, "invalid URL or path: not a url");
    }

    fn begin(tracks: &mut Tracks<TestPools>, id: TrackId) -> CancelToken {
        let token = CancelToken::never().child();
        let load = TrackLoad::new(&config("https://x/a.mp3", token.clone()))
            .expect("the config carries its token");
        tracks.begin_load(id, load);
        token
    }

    fn tracks_with(id: TrackId) -> Tracks<TestPools> {
        let mut tracks = Tracks::default();
        tracks.records_mut().push(TrackRecord::new(
            id,
            String::new(),
            "https://x/a.mp3".into(),
            Position::ZERO,
        ));
        tracks
    }

    #[kithara::test]
    fn only_the_current_prepared_grid_read_can_answer_an_occurrence() {
        let id = TrackId(1);
        let mut tracks = tracks_with(id);
        let config =
            ResourceConfig::for_src(ResourceSrc::parse("https://x/a.mp3").expect("source URL"))
                .store(AssetStore::builder(pools()).build())
                .beat_grid(BeatGridSource::Json("{}".to_owned()))
                .build();
        tracks.record_mut(id).expect("queued occurrence").source = config.into();
        let master = CancelToken::never();
        let old = tracks.begin_beat_grid(id, &master).expect("first read");
        let current = tracks
            .begin_beat_grid(id, &master)
            .expect("replacement read");
        assert!(old.token.is_cancelled());
        tracks.place_beat_grid(id, old.number, Err("stale".to_owned()));
        assert!(
            tracks
                .find(id)
                .expect("queued occurrence")
                .entry()
                .beat_grid()
                .is_none()
        );
        tracks.place_beat_grid(id, current.number, Err("current".to_owned()));
        assert!(
            matches!(tracks.find(id).expect("queued occurrence").entry().beat_grid(), Some(Err(reason)) if reason == "current")
        );
        tracks.records_mut().clear();
        assert!(current.token.is_cancelled());
        tracks.place_beat_grid(id, current.number, Err("late removed answer".to_owned()));
        assert!(tracks.records().is_empty());
    }

    fn two_tracks() -> Tracks<TestPools> {
        let mut tracks = Tracks::default();
        let records = tracks.records_mut();
        records.push(TrackRecord::new(
            TrackId(1),
            String::new(),
            "https://x/first.mp3".into(),
            Position::ZERO,
        ));
        records.push(TrackRecord::new(
            TrackId(2),
            String::new(),
            "https://x/second.mp3".into(),
            Position::ZERO,
        ));
        tracks
    }

    #[kithara::test]
    fn a_changed_source_carries_its_end_until_its_own_is_known() {
        let mut tracks = two_tracks();
        let (first, second) = (TrackId(1), TrackId(2));
        let secs = Duration::from_secs;
        tracks
            .stage_source(first, "https://x/alternate.mp3".into(), Position::ZERO)
            .expect("the first track accepts a source change");
        assert!(tracks.commit_source(first, Some(secs(64))));
        assert_eq!(tracks.known_duration(first, None), Some(secs(64)));
        assert_eq!(tracks.known_duration(first, Some(secs(70))), Some(secs(70)));
        assert_eq!(tracks.known_duration(first, None), Some(secs(70)));
        assert_eq!(tracks.known_duration(second, None), None);
    }

    fn slot(tracks: &Tracks<TestPools>, id: TrackId) -> &AudioObserverSlot {
        &tracks.find(id).expect("the track is queued").observer
    }

    struct CountingObserver(Arc<AtomicUsize>);

    impl AudioObserver for CountingObserver {
        fn try_observe(&mut self, _chunk: &AudioChunk) -> Result<(), AudioObserveError> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[kithara::test]
    fn an_attached_observer_reaches_its_own_tracks_decoder() {
        let pools = pools();
        let tracks = two_tracks();
        let seen = Arc::new(AtomicUsize::new(0));
        tracks.attach_observer(TrackId(2), Box::new(CountingObserver(Arc::clone(&seen))));
        let mut relay = slot(&tracks, TrackId(2)).relay();

        let chunk = AudioChunk::new(AudioChunkInfo::default(), sample_buffer(&pools, &[]));
        relay.try_observe(&chunk).expect("the observer accepts it");

        assert_eq!(seen.load(Ordering::Relaxed), 1);
    }

    #[kithara::test]
    fn an_attached_observer_does_not_reach_another_track() {
        let pools = pools();
        let tracks = two_tracks();
        let seen = Arc::new(AtomicUsize::new(0));
        tracks.attach_observer(TrackId(2), Box::new(CountingObserver(Arc::clone(&seen))));
        let mut relay = slot(&tracks, TrackId(1)).relay();

        let chunk = AudioChunk::new(AudioChunkInfo::default(), sample_buffer(&pools, &[]));
        relay
            .try_observe(&chunk)
            .expect("an empty relay is a no-op");

        assert_eq!(seen.load(Ordering::Relaxed), 0);
    }

    #[kithara::test]
    fn a_track_reports_its_own_source() {
        let tracks = two_tracks();

        assert_eq!(
            tracks
                .load_spec(TrackId(2))
                .as_ref()
                .and_then(|(source, _)| source.uri()),
            Some("https://x/second.mp3")
        );
    }

    #[kithara::test]
    fn an_unqueued_track_has_no_source() {
        let tracks = two_tracks();

        assert!(tracks.load_spec(TrackId(3)).is_none());
    }

    #[kithara::test]
    fn an_unwanted_load_refused_for_now_fails_its_track() {
        let mut tracks = tracks_with(TrackId(1));
        begin(&mut tracks, TrackId(1));

        assert!(!tracks.refused(
            TrackId(1),
            &refusal_failure("connection refused"),
            true,
            false
        ));

        assert_eq!(
            status(&tracks),
            TrackStatus::Failed(refusal_failure("connection refused"))
        );
    }

    #[kithara::test]
    fn a_wanted_load_refused_for_now_is_asked_again() {
        let mut tracks = tracks_with(TrackId(1));
        let token = begin(&mut tracks, TrackId(1));

        assert!(tracks.refused(
            TrackId(1),
            &refusal_failure("connection refused"),
            true,
            true
        ));

        assert_eq!(status(&tracks), TrackStatus::Loading);
        assert!(!token.is_cancelled(), "the wanted load was cut off");
    }

    #[kithara::test]
    fn a_fresh_load_cancels_the_one_it_replaces() {
        let mut tracks = tracks_with(TrackId(1));
        let first = begin(&mut tracks, TrackId(1));
        let second = begin(&mut tracks, TrackId(1));

        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
        assert_eq!(status(&tracks), TrackStatus::Loading);
    }

    #[kithara::test]
    fn a_loaded_track_is_not_failed_by_a_late_refusal() {
        let mut tracks = tracks_with(TrackId(1));
        begin(&mut tracks, TrackId(1));
        assert!(tracks.loaded(TrackId(1), &TrackMetadata::default()));

        tracks.refused(TrackId(1), &refusal_failure("HTTP 404"), false, true);

        assert!(matches!(tracks.records()[0].status, TrackStatus::Loaded));
    }

    #[kithara::test]
    fn an_opened_load_disarms_and_leaves_its_record_vacant() {
        let mut tracks = tracks_with(TrackId(1));
        let token = begin(&mut tracks, TrackId(1));

        assert!(tracks.loaded(TrackId(1), &TrackMetadata::default()));

        assert!(!token.is_cancelled(), "the resource's token was cancelled");
        assert!(tracks.records()[0].load.is_none());
    }

    #[kithara::test]
    fn an_opened_load_fills_only_the_unset_metadata() {
        let mut tracks = tracks_with(TrackId(1));
        tracks.records_mut()[0].metadata.title = Some("caller".to_owned());
        begin(&mut tracks, TrackId(1));

        let tags = TrackMetadata {
            title: Some("decoder".to_owned()),
            artist: Some("decoder".to_owned()),
            ..TrackMetadata::default()
        };
        tracks.loaded(TrackId(1), &tags);

        let metadata = &tracks.records()[0].metadata;
        assert_eq!(metadata.title.as_deref(), Some("caller"));
        assert_eq!(metadata.artist.as_deref(), Some("decoder"));
    }

    #[kithara::test]
    fn removing_a_record_cancels_its_load() {
        let mut tracks = tracks_with(TrackId(1));
        let token = begin(&mut tracks, TrackId(1));
        tracks.records_mut().clear();
        assert!(token.is_cancelled(), "dropping the record aborts the load");
    }

    #[kithara::test]
    fn begin_replaces_cancelled_unwinding_attempt() {
        let mut tracks = tracks_with(TrackId(1));
        let first = begin(&mut tracks, TrackId(1));
        let old_watch = tracks.records()[0]
            .load
            .as_ref()
            .expect("live load")
            .watch()
            .clone();
        tracks.set_status(TrackId(1), TrackStatus::Cancelled);
        assert!(first.is_cancelled(), "Cancelled must abort the load");
        let second = begin(&mut tracks, TrackId(1));
        tracks.apply_report(LoadReport::Slow {
            id: TrackId(1),
            watch: old_watch,
        });
        assert_eq!(
            status(&tracks),
            TrackStatus::Loading,
            "replaced ticket loses claim"
        );
        let new_watch = tracks.records()[0]
            .load
            .as_ref()
            .expect("replacement load")
            .watch()
            .clone();
        tracks.apply_report(LoadReport::Slow {
            id: TrackId(1),
            watch: new_watch,
        });
        assert_eq!(status(&tracks), TrackStatus::Slow);
        assert!(!second.is_cancelled());
    }

    #[kithara::test]
    fn an_unselected_attempt_is_not_asked_again() {
        let mut tracks = tracks_with(TrackId(1));
        begin(&mut tracks, TrackId(1));
        let refused = kithara_play::LoadRefusal::Open(kithara_decode::DecodeError::Io {
            source: std::io::Error::other(kithara_net::NetError::Network(
                "connection refused".to_string(),
            )),
        });
        let failure = SourceFailure::classify(&refused);
        assert_eq!(failure.kind, SourceFailureKind::TransientNetwork);
        assert!(!tracks.refused(
            TrackId(1),
            &failure,
            crate::loader::asks_again(&refused),
            false
        ));
    }

    #[kithara::test]
    fn a_load_ended_by_its_cancel_leaves_its_track_cancelled() {
        let mut tracks = tracks_with(TrackId(1));
        let token = begin(&mut tracks, TrackId(1));

        token.cancel();
        assert!(!tracks.refused(TrackId(1), &refusal_failure("cancelled"), true, true));

        assert_eq!(status(&tracks), TrackStatus::Cancelled);
    }

    #[kithara::test]
    fn a_track_whose_load_was_cancelled_is_not_admitted() {
        let mut tracks = tracks_with(TrackId(1));
        let token = begin(&mut tracks, TrackId(1));

        token.cancel();

        assert!(
            !tracks.loaded(TrackId(1), &TrackMetadata::default()),
            "a cancelled load's track was admitted"
        );
        assert_eq!(status(&tracks), TrackStatus::Cancelled);
    }

    #[kithara::test]
    fn a_second_loaded_call_leaves_ineligible_records_unchanged() {
        let mut tracks = tracks_with(TrackId(1));
        let token = begin(&mut tracks, TrackId(1));
        token.cancel();
        assert!(!tracks.loaded(TrackId(1), &TrackMetadata::default()));
        assert_eq!(status(&tracks), TrackStatus::Cancelled);
        let revision = tracks.revision();
        assert!(!tracks.loaded(TrackId(1), &TrackMetadata::default()));
        assert_eq!(status(&tracks), TrackStatus::Cancelled);
        assert_eq!(tracks.revision(), revision);

        let mut loaded = tracks_with(TrackId(1));
        begin(&mut loaded, TrackId(1));
        assert!(loaded.loaded(TrackId(1), &TrackMetadata::default()));
        let revision = loaded.revision();
        assert!(!loaded.loaded(TrackId(1), &TrackMetadata::default()));
        assert_eq!(status(&loaded), TrackStatus::Loaded);
        assert_eq!(loaded.revision(), revision);

        loaded.set_status(TrackId(1), TrackStatus::Consumed);
        let revision = loaded.revision();
        assert!(!loaded.loaded(TrackId(1), &TrackMetadata::default()));
        assert_eq!(status(&loaded), TrackStatus::Consumed);
        assert_eq!(loaded.revision(), revision);
    }

    #[kithara::test]
    fn a_failed_load_fails_its_track() {
        let mut tracks = tracks_with(TrackId(1));
        begin(&mut tracks, TrackId(1));
        tracks.refused(TrackId(1), &refusal_failure("boom"), false, true);
        assert_eq!(
            status(&tracks),
            TrackStatus::Failed(refusal_failure("boom"))
        );
    }

    #[kithara::test]
    fn a_track_status_is_announced_only_when_it_changes() {
        let mut tracks = tracks_with(TrackId(1));
        let _ = tracks.fail(TrackId(1), &refusal("boom"));
        let _ = tracks.fail(TrackId(1), &refusal("boom"));
        let _ = tracks.fail(TrackId(1), &refusal("bust"));
        let announced: Vec<_> = tracks.drain_events().collect();
        assert!(
            matches!(
                announced.as_slice(),
                [
                    QueueEvent::TrackStatusChanged { status: TrackStatus::Failed(first), .. },
                    QueueEvent::TrackStatusChanged { status: TrackStatus::Failed(second), .. },
                ] if *first == refusal_failure("boom") && *second == refusal_failure("bust")
            ),
            "{announced:?}"
        );
    }

    #[kithara::test]
    fn only_a_running_load_turns_its_track_slow() {
        let mut tracks = tracks_with(TrackId(1));
        begin(&mut tracks, TrackId(1));
        let watch = |tracks: &Tracks<TestPools>| {
            tracks.records()[0]
                .load
                .as_ref()
                .map(|load| load.watch().clone())
                .expect("the track loads")
        };
        let ended = watch(&tracks);
        tracks.set_status(TrackId(1), TrackStatus::Cancelled);
        begin(&mut tracks, TrackId(1));

        tracks.apply_report(LoadReport::Slow {
            id: TrackId(1),
            watch: ended,
        });
        assert_eq!(status(&tracks), TrackStatus::Loading);

        let running = watch(&tracks);
        tracks.apply_report(LoadReport::Slow {
            id: TrackId(1),
            watch: running,
        });
        assert_eq!(status(&tracks), TrackStatus::Slow);
    }

    #[kithara::test]
    #[case::accepted(true)]
    #[case::rejected(false)]
    fn protocol_follows_the_accepted_source(#[case] accepted: bool) {
        let id = TrackId(1);
        let mut tracks = tracks_with(id);
        begin(&mut tracks, id);
        let watch = tracks.records()[0]
            .load
            .as_ref()
            .expect("active load")
            .watch()
            .clone();
        tracks.apply_report(LoadReport::Protocol {
            id,
            watch,
            protocol: SourceProtocol::Hls,
        });
        tracks
            .stage_source(id, "https://x/b.mp3".into(), Position::ZERO)
            .expect("replacement");
        begin(&mut tracks, id);
        assert_eq!(
            tracks.records()[0].entry().protocol,
            Some(SourceProtocol::Hls)
        );
        if accepted {
            assert!(tracks.commit_source(id, None));
            assert_eq!(tracks.records()[0].entry().protocol, None);
        } else {
            assert!(tracks.restore_source(id));
            assert_eq!(
                tracks.records()[0].entry().protocol,
                Some(SourceProtocol::Hls)
            );
        }
    }

    #[kithara::test]
    fn only_a_running_load_updates_resolved_protocol() {
        let mut tracks = tracks_with(TrackId(1));
        begin(&mut tracks, TrackId(1));
        assert_eq!(tracks.records()[0].entry().protocol, None);
        let watch = |tracks: &Tracks<TestPools>| {
            tracks.records()[0]
                .load
                .as_ref()
                .map(|load| load.watch().clone())
                .expect("the track loads")
        };
        let ended = watch(&tracks);
        tracks.set_status(TrackId(1), TrackStatus::Cancelled);
        begin(&mut tracks, TrackId(1));
        drop(tracks.drain_events());

        tracks.apply_report(LoadReport::Protocol {
            id: TrackId(1),
            watch: ended,
            protocol: SourceProtocol::Hls,
        });
        assert_eq!(tracks.records()[0].entry().protocol, None);
        assert!(tracks.drain_events().next().is_none());

        let running = watch(&tracks);
        tracks.apply_report(LoadReport::Protocol {
            id: TrackId(1),
            watch: running,
            protocol: SourceProtocol::Hls,
        });
        assert_eq!(
            tracks.records()[0].entry().protocol,
            Some(SourceProtocol::Hls)
        );
        let events: Vec<_> = tracks.drain_events().collect();
        assert!(matches!(
            events.as_slice(),
            [QueueEvent::TrackProtocolChanged { id: TrackId(1) }]
        ));
    }

    #[kithara::test]
    fn cancelling_loads_cancels_every_live_load() {
        let mut tracks = two_tracks();
        let first = begin(&mut tracks, TrackId(1));
        let second = begin(&mut tracks, TrackId(2));

        tracks.cancel_loads();

        assert!(first.is_cancelled() && second.is_cancelled());
        assert!(
            tracks
                .records()
                .iter()
                .all(|record| record.status == TrackStatus::Cancelled)
        );
    }
}
