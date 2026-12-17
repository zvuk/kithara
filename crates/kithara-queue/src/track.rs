use std::{collections::BTreeMap, vec};

use kithara_analysis::TrackAnalysis;
use kithara_audio::{AudioObserver, AudioObserverSlot};
use kithara_beat::BeatGridModel;
use kithara_bufpool::HasPool;
use kithara_decode::TrackMetadata;
use kithara_events::TrackId;
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_play::{
    ArtifactRequest, ArtifactState, BeatGridSource, Position, ResourceConfig, ResourceSrc,
    SourceFailure, SourceProtocol,
};
use tracing::debug;

use crate::{
    error::QueueError,
    event::{QueueEvent, TrackStatus},
    loading::{AnalysisRead, ArtifactClaim, BeatGridRead, LoadReport, TrackLoad},
};

/// Snapshot of a track entry in the queue.
#[derive(Debug, Clone, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct TrackEntry {
    /// Canonical source location: a normalized URL or a file path.
    /// `None` only for a non-UTF-8 file path.
    pub url: Option<String>,
    /// Display name derived from the URL or caller-supplied. May be empty.
    pub name: String,
    /// Lowercase search terms prepared when tags or the source change.
    pub search_text: String,
    /// The source's metadata, with its unset fields filled from the decoder's
    /// tags once the track's resource is admitted; the cover read from the
    /// source's artwork becomes its artwork.
    #[field(get)]
    metadata: TrackMetadata,
    /// What the queue knows of the analysis document the source requests.
    #[field(get)]
    analysis: ArtifactState<TrackAnalysis>,
    /// The prepared geometry or its refusal; absent until the read answers.
    #[field(get)]
    beat_grid: Option<Result<Arc<BeatGridModel>, String>>,
    /// Whether this occurrence requests prepared geometry.
    pub beat_grid_requested: bool,
    /// Stable identifier.
    pub id: TrackId,
    /// Current loading status.
    pub status: TrackStatus,
    /// A replacement source has not yet entered playback.
    pub source_changing: bool,
    /// The most recent replacement source failed to load.
    pub source_failed: bool,
    /// Resolved transport protocol of the active or most recent load.
    pub protocol: Option<SourceProtocol>,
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

/// Cloneable input to [`QueueControl::append`](crate::QueueControl::append) and [`QueueControl::insert`](crate::QueueControl::insert).
/// Uri builds from queue templates; Config preserves caller fields such as DRM, headers and format hints.
/// Cloning lets the queue load a track again each time it plays, without caller reconstruction.
#[derive(derive_more::From)]
#[non_exhaustive]
#[derive_where::derive_where(Clone; S: HasPool<u8> + Send + Sync + 'static)]
pub enum TrackSource<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Load from URL / path. Queue fills in defaults from `QueueConfig`.
    #[from]
    Uri(String),
    /// Caller-assembled resource config (DRM, headers, etc.). Boxed because
    /// [`ResourceConfig`] is ~100 bytes larger than the `Uri` variant.
    #[from]
    Config(Box<ResourceConfig<S>>),
}

impl<S> TrackSource<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// The analysis document this source's settings request, if any.
    pub(crate) fn analysis(&self) -> Option<&ArtifactRequest> {
        match self {
            Self::Config(config) => config.analysis(),
            Self::Uri(_) => None,
        }
    }

    pub(crate) fn beat_grid(&self) -> Option<&BeatGridSource> {
        match self {
            Self::Config(config) => config.beat_grid(),
            Self::Uri(_) => None,
        }
    }

    pub(crate) fn metadata(&self) -> Option<&TrackMetadata> {
        match self {
            Self::Config(config) => config.metadata(),
            Self::Uri(_) => None,
        }
    }

    /// Canonical source location: the string for [`TrackSource::Uri`], the
    /// config's URL or file path for [`TrackSource::Config`]. `None` only
    /// for a non-UTF-8 file path.
    #[must_use]
    pub fn uri(&self) -> Option<&str> {
        match self {
            Self::Uri(s) => Some(s),
            Self::Config(cfg) => match cfg.source() {
                ResourceSrc::Url(url) => Some(url.as_str()),
                ResourceSrc::Path(path) => path.to_str(),
            },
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

/// Single owner of everything the queue knows about one track. Dropping the
/// record aborts its load via [`TrackLoad`].
pub(crate) struct TrackRecord<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) load: Option<TrackLoad>,
    pub(crate) url: Option<String>,
    pub(crate) name: String,
    search_text: String,
    /// Taken from the source at append; a load fills its unset fields.
    pub(crate) metadata: TrackMetadata,
    analysis: ArtifactState<TrackAnalysis>,
    /// The analysis read the track holds now; answers for any other are dropped.
    analysis_read: Option<ArtifactClaim>,
    beat_grid: Option<Result<Arc<BeatGridModel>, String>>,
    beat_grid_read: Option<ArtifactClaim>,
    pub(crate) id: TrackId,
    pub(crate) source: TrackSource<S>,
    source_change: Option<SourceChange<S>>,
    source_failed: bool,
    protocol: Option<SourceProtocol>,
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
            analysis: ArtifactState::NotRequested,
            analysis_read: None,
            beat_grid: None,
            beat_grid_read: None,
            url: source.uri().map(str::to_string),
            status: TrackStatus::Pending,
            source,
            source_change: None,
            source_failed: false,
            protocol: None,
            logical_duration: None,
            initial_position,
            load: None,
            observer: AudioObserverSlot::default(),
        }
    }

    pub(crate) fn entry(&self) -> TrackEntry {
        TrackEntry {
            id: self.id,
            name: self.name.clone(),
            search_text: self.search_text.clone(),
            metadata: self.metadata.clone(),
            analysis: self.analysis.clone(),
            beat_grid: self.beat_grid.clone(),
            beat_grid_requested: self.source.beat_grid().is_some(),
            url: self.url.clone(),
            status: self.status.clone(),
            source_changing: self.source_change.is_some(),
            source_failed: self.source_failed,
            protocol: self.protocol,
        }
    }

    /// Whether the track's load was cancelled since it began.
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
}

/// One track as the queue's handles read it: what [`TrackEntry`] shows, the
/// source to rebuild it from, and the slot that reaches its decoder.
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
/// alone; what becomes of a track's load reaches it through the deck track
/// that opened it. Every status transition MUST go through
/// [`Tracks::set_status`] (or the load ops below), which records its
/// [`QueueEvent::TrackStatusChanged`] for the queue to announce, so the
/// published rows and the event stream never drift. Every edit moves
/// [`Tracks::revision`], which tells the queue the rows it published are out
/// of date.
#[derive_where::derive_where(Default)]
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Tracks<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Moves with every edit; equal revisions mean equal rows.
    #[field(get, vis = "pub(crate)", copy)]
    revision: u64,
    /// Artifact reads started so far; each read is numbered by it.
    artifact_reads: u64,
    total_nanos: u128,
    durations: BTreeMap<Duration, usize>,
    /// The changes made since the queue last took them, in order.
    events: Vec<QueueEvent>,
    /// The records, in queue order.
    #[field(get, vis = "pub(crate)")]
    records: Vec<TrackRecord<S>>,
}

impl<S> Tracks<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Sum of the durations known to this store.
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

    /// Apply what a task beside a track's load reported.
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
                    && record.protocol != Some(protocol)
                {
                    record.protocol = Some(protocol);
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
        drop(record.analysis_read.take());
        let read = match &record.source {
            TrackSource::Config(config) => config.analysis().map(|request| AnalysisRead {
                id,
                number,
                token: master.child(),
                config: (**config).clone(),
                request: request.clone(),
            }),
            TrackSource::Uri(_) => None,
        };
        let state = match &read {
            Some(read) => {
                record.analysis_read = Some(ArtifactClaim::new(read.token.clone(), number));
                ArtifactState::Loading
            }
            None => ArtifactState::NotRequested,
        };
        let changed = !matches!(
            (&record.analysis, &state),
            (ArtifactState::Loading, ArtifactState::Loading)
                | (ArtifactState::NotRequested, ArtifactState::NotRequested)
        );
        record.analysis = state;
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
        let previous = record.beat_grid_read.take();
        let requested_before = previous.is_some() || record.beat_grid.is_some();
        drop(previous);
        record.beat_grid = None;
        let read = match &record.source {
            TrackSource::Config(config) => config.beat_grid().map(|source| BeatGridRead {
                id,
                number,
                token: master.child(),
                config: (**config).clone(),
                source: source.clone(),
            }),
            TrackSource::Uri(_) => None,
        };
        if let Some(read) = &read {
            record.beat_grid_read = Some(ArtifactClaim::new(read.token.clone(), number));
        }
        if requested_before || read.is_some() {
            self.events.push(QueueEvent::TrackBeatGridChanged { id });
        }
        read
    }

    /// Place what `id`'s analysis read `read` answered and record
    /// [`QueueEvent::TrackAnalysisChanged`], unless the track no longer holds
    /// that read: a removed track or a replaced request drops its answer.
    pub(crate) fn place_analysis(
        &mut self,
        id: TrackId,
        read: u64,
        analysis: Option<Arc<TrackAnalysis>>,
    ) {
        let Some(record) = self.record_mut(id) else {
            return;
        };
        if !record
            .analysis_read
            .as_ref()
            .is_some_and(|claim| claim.holds(read))
        {
            return;
        }
        record.analysis = analysis.map_or(ArtifactState::Failed, ArtifactState::Ready);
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
            .beat_grid_read
            .as_ref()
            .is_some_and(|claim| claim.holds(read))
        {
            return;
        }
        record.beat_grid = Some(grid);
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
            /// The analysis document `id`'s source requests now.
            #[expr($.and_then(|record| record.source.analysis().cloned()))]
            #[call(find)]
            pub(crate) fn analysis_request(&self, id: TrackId) -> Option<ArtifactRequest>;
            #[expr($?.source.beat_grid().cloned())]
            #[call(find)]
            pub(crate) fn beat_grid_request(&self, id: TrackId) -> Option<BeatGridSource>;
        }
    }
}

impl<S> Tracks<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Attach decoded-audio observation to this track's decoder, or retain it
    /// for the next load when loading has not started yet.
    #[cfg(test)]
    pub(crate) fn attach_observer(&self, id: TrackId, observer: Box<dyn AudioObserver>) {
        if let Some(record) = self.find(id) {
            record.observer.attach(observer);
        }
    }

    /// `id` loads under `load`: a load it replaces is cancelled.
    pub(crate) fn begin_load(&mut self, id: TrackId, load: TrackLoad) {
        let Some(record) = self.record_mut(id) else {
            return;
        };
        record.protocol = load.protocol();
        record.load = Some(load);
        if !matches!(record.status, TrackStatus::Loading | TrackStatus::Slow) {
            self.set_status(id, TrackStatus::Loading);
        }
    }

    /// Cancel every live load and analysis read: the queue closed, and
    /// nothing it loads or reads is wanted any more. A track whose read was
    /// still loading ends failed for its analysis, and that is recorded.
    pub(crate) fn cancel_loads(&mut self) {
        let mut grids_changed = false;
        for record in &mut self.records {
            if let Some(read) = record.beat_grid_read.take() {
                drop(read);
                if record.beat_grid.is_none() {
                    record.beat_grid = Some(Err(
                        "the queue closed before the beat grid arrived".to_owned()
                    ));
                    self.events
                        .push(QueueEvent::TrackBeatGridChanged { id: record.id });
                    grids_changed = true;
                }
            }
        }
        if grids_changed {
            self.revision += 1;
        }
        let loading: Vec<TrackId> = self
            .records
            .iter()
            .filter(|record| record.load.is_some())
            .map(|record| record.id)
            .collect();
        for id in loading {
            self.set_status(id, TrackStatus::Cancelled);
        }
        let reading: Vec<TrackId> = self
            .records
            .iter()
            .filter(|record| matches!(record.analysis, ArtifactState::Loading))
            .map(|record| record.id)
            .collect();
        for id in reading {
            if let Some(record) = self.record_mut(id) {
                drop(record.analysis_read.take());
                record.analysis = ArtifactState::Failed;
            }
            self.events.push(QueueEvent::TrackAnalysisChanged { id });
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

    /// Take the changes recorded since the last take, in order, for the
    /// queue to announce.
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

    /// Fail `id` with a failure its caller already classified.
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

    /// The end `id` shows: its source's own end once known, which then
    /// replaces any end carried over from a previous source.
    pub(crate) fn known_duration(
        &mut self,
        id: TrackId,
        own: Option<Duration>,
    ) -> Option<Duration> {
        let record = self.record_mut(id)?;
        let previous = record.logical_duration;
        let next = own.or(previous);
        record.logical_duration = next;
        self.change_duration(previous, next);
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

    /// `id`'s track opened on the deck or in the background: the token passes to its
    /// resource, the metadata the caller left unset fills from the decoder's
    /// tags, and the track is `Loaded`. `false` when the load was cancelled
    /// meanwhile: the cancel is the last word on it, and the track is left
    /// `Cancelled` for the queue to let go. An already `Loaded` or `Consumed` record also
    /// returns `false` without announcing another status change.
    pub(crate) fn loaded(&mut self, id: TrackId, metadata: &TrackMetadata) -> bool {
        let Some(record) = self.record_mut(id) else {
            return false;
        };
        if matches!(record.status, TrackStatus::Loaded | TrackStatus::Consumed) {
            return false;
        }
        if record.load_cancelled() {
            self.set_status(id, TrackStatus::Cancelled);
            return false;
        }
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

    /// The records for a direct edit. Callers that only need to flip status
    /// should prefer [`Self::set_status`].
    pub(crate) fn records_mut(&mut self) -> &mut Vec<TrackRecord<S>> {
        self.revision += 1;
        &mut self.records
    }

    /// `id`'s open was refused with `failure`. Returns whether to ask again.
    ///
    /// A cancel is the last word on a load, whatever its open ended with. A
    /// refusal a later ask can answer keeps a `wanted` track loading, so a
    /// track chosen during an outage plays once the network answers; a load
    /// nobody waits for fails. A track no longer loading has nothing to fail.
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
        self.set_status(id, change.previous_status);
        true
    }

    /// The rows the queue publishes for its handles, in queue order.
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
        });
        record.source_failed = false;
        Ok(())
    }

    delegate::delegate! {
        to self {
            /// What reaches `id`'s decoder from the observers attached to it.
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

/// The failure a queue error describes. [`QueueError::Play`] is transparent and
/// reports the play error's own source in place of the play error, so the play
/// error is what the classifier gets; a failure the engine already classified
/// inside it is kept as it is.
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
    use kithara_platform::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use kithara_play::{PlayError, SourceFailureKind};
    use kithara_signal::{AudioChunk, AudioChunkInfo};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        loading::tests::config,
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

    /// The first track's status.
    fn status(tracks: &Tracks<TestPools>) -> TrackStatus {
        tracks.records()[0].status.clone()
    }

    fn refusal(reason: &str) -> QueueError {
        QueueError::Resource(reason.to_owned())
    }

    fn refusal_failure(reason: &str) -> SourceFailure {
        failure_of(&refusal(reason))
    }

    /// A failure the engine already classified keeps its kind and detail
    /// through the queue error that carries it; a queue error that is only
    /// text classifies as unclassified.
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

    /// Begin a load for `id` and return the track's token.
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

    /// Two queued tracks, each carrying its own source, so a lookup that
    /// reaches the wrong record is visible rather than indistinguishable.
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

    /// The slot a load of `id` hands its decoder.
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

    /// Nobody waits for the load the network refused for now: its track fails
    /// with the refusal, and the load is not asked again.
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

    /// The queue still wants the track the network refused for now, so the
    /// track keeps loading and the queue asks again.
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

    /// A fresh load replaces the one in flight, which is cancelled.
    #[kithara::test]
    fn a_fresh_load_cancels_the_one_it_replaces() {
        let mut tracks = tracks_with(TrackId(1));
        let first = begin(&mut tracks, TrackId(1));
        let second = begin(&mut tracks, TrackId(1));

        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
        assert_eq!(status(&tracks), TrackStatus::Loading);
    }

    /// A track already standing in its slot has nothing left to load: a
    /// refusal that arrives for it changes nothing.
    #[kithara::test]
    fn a_loaded_track_is_not_failed_by_a_late_refusal() {
        let mut tracks = tracks_with(TrackId(1));
        begin(&mut tracks, TrackId(1));
        assert!(tracks.loaded(TrackId(1), &TrackMetadata::default()));

        tracks.refused(TrackId(1), &refusal_failure("HTTP 404"), false, true);

        assert!(matches!(tracks.records()[0].status, TrackStatus::Loaded));
    }

    /// A load that opened hands its token to the resource and leaves the
    /// record free for the next load.
    #[kithara::test]
    fn an_opened_load_disarms_and_leaves_its_record_vacant() {
        let mut tracks = tracks_with(TrackId(1));
        let token = begin(&mut tracks, TrackId(1));

        assert!(tracks.loaded(TrackId(1), &TrackMetadata::default()));

        assert!(!token.is_cancelled(), "the resource's token was cancelled");
        assert!(tracks.records()[0].load.is_none());
    }

    /// A load fills the metadata its caller left unset from the decoder's
    /// tags, and keeps what the caller set.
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

    /// The caller's cancel reached the load's token while its open's answer
    /// was on its way to the queue. The load is over, and its track says so
    /// instead of loading forever.
    #[kithara::test]
    fn a_load_ended_by_its_cancel_leaves_its_track_cancelled() {
        let mut tracks = tracks_with(TrackId(1));
        let token = begin(&mut tracks, TrackId(1));

        token.cancel();
        assert!(!tracks.refused(TrackId(1), &refusal_failure("cancelled"), true, true));

        assert_eq!(status(&tracks), TrackStatus::Cancelled);
    }

    /// A track the load opened before the caller cancelled it, and that the
    /// queue settles only afterwards, is not admitted: the cancel is the last
    /// word on that load.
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

    /// A slow transfer is news only while its load runs: a report from a
    /// load that ended since changes nothing.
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
