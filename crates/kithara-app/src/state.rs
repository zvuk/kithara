use std::{num::NonZeroU32, ops::Range};

use kithara::{
    abr::{AbrHandle, AbrMode, VariantInfo},
    analysis::{BeatGridModel, BeatSnapshot, RawBeatGrid, TrackAnalysis},
    audio::{AudioEvent, DecoderEvent},
    events::{Envelope, EventReceiver, SlotId, TrackId},
    host::{DeckId, HostPoster},
    link::{GridAnswer, LinkedHostCommand},
    platform::{
        CancelToken,
        sync::{Arc, Mutex},
        time::Duration,
        tokio::{
            self,
            sync::{broadcast::error::RecvError, watch},
            task,
        },
    },
    play::{
        BpmInfo, DjEvent, EngineEvent, EngineLoadSnapshot, MediaTime, PlayerEvent, SessionEvent,
    },
    queue::{QueueEvent, TrackEntry, TrackStatus},
    stream::AudioCodec,
};
use kithara_events::EventMeta;
use num_traits::{ToPrimitive, cast::AsPrimitive};
use tracing::{error, warn};

use crate::{
    analysis::{AnalysisEvent, AnalysisHandle, GridState, TrackArtifacts},
    pools::{AppPools, AppQueueControl, AppQueueSnapshot},
    signal::SignalObservation,
};

/// Snapshot of player state shared between the queue, the listener task,
/// and the UI thread. The struct is cloned cheaply each frame so the UI
/// can render without holding the lock. The only writers are the
/// listener task and direct setter calls from the UI controller.
#[derive(Debug, Clone)]
pub struct UiState {
    pub beat_marks: Arc<[f32]>,
    pub downbeat_marks: Arc<[f32]>,
    pub unready_ranges: Arc<[[f32; 2]]>,
    pub engine_load: EngineLoadSnapshot,
    pub current_track_index: Option<usize>,
    pub current_variant: Option<usize>,
    pub abr_mode: Option<AbrMode>,
    pub track_name: String,
    pub abr_variants: Vec<AbrVariant>,
    pub tracks: Vec<TrackEntry>,
    pub playing: bool,
    pub volume: f32,
    pub duration: f64,
    pub position: f64,
    pub(crate) speed: f32,
    pub(crate) analysis: Option<TrackArtifacts>,
    pub(crate) signal: SignalObservation,
    pub(crate) active_variant: Option<VariantInfo>,
}

#[derive(Clone)]
pub(crate) struct GridPost {
    deck: DeckId,
    host: HostPoster<LinkedHostCommand<AppPools>>,
}

impl GridPost {
    pub(crate) const fn new(deck: DeckId, host: HostPoster<LinkedHostCommand<AppPools>>) -> Self {
        Self { deck, host }
    }

    fn send(&self, answer: GridAnswer) {
        let deck = self.deck;
        let item = answer.item;
        if let Err(error) = self.host.send(LinkedHostCommand::Grid { deck, answer }) {
            error!(%deck, ?item, %error, "grid not sent");
        }
    }
}

impl UiState {
    pub(crate) fn new(queue: &AppQueueControl) -> Self {
        let tracks = queue.tracks();
        let current_track_index = tracks.first().map(|_| 0usize);
        let track_name = tracks.first().map_or_else(Default::default, caption);
        let beat_marks = empty_marks();
        let downbeat_marks = empty_marks();

        Self {
            tracks,
            current_track_index,
            track_name,
            beat_marks,
            downbeat_marks,
            abr_variants: Vec::new(),
            abr_mode: None,
            current_variant: None,
            playing: queue.is_playing(),
            position: queue.position_seconds().unwrap_or(0.0),
            duration: queue.duration_seconds().unwrap_or(0.0),
            volume: f32::from(queue.mix_settings().volume()),
            speed: queue.default_rate(),
            analysis: None,
            unready_ranges: Arc::default(),
            engine_load: EngineLoadSnapshot::default(),
            signal: SignalObservation::default(),
            active_variant: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        let beat_marks = empty_marks();
        let downbeat_marks = empty_marks();
        Self {
            beat_marks,
            downbeat_marks,
            current_track_index: None,
            current_variant: None,
            abr_mode: None,
            track_name: String::new(),
            abr_variants: Vec::new(),
            tracks: Vec::new(),
            analysis: None,
            unready_ranges: Arc::default(),
            playing: false,
            volume: 1.0,
            duration: 0.0,
            position: 0.0,
            speed: 1.0,
            engine_load: EngineLoadSnapshot::default(),
            signal: SignalObservation::default(),
            active_variant: None,
        }
    }

    /// Where the published grid puts its beats, as fractions of the track.
    ///
    /// The grid is read the way it states itself, in media seconds. A
    /// grid the track was opened with paints exactly like one this build
    /// analysed. Neither is read against the host's output rate. A
    /// publication that carries no grid at all falls back to the pass's own
    /// frame positions, which is all a pass mid-flight has stated yet.
    fn marks(&self, artifacts: &TrackArtifacts) -> Option<Marks> {
        if let Some(grid) = artifacts.grid() {
            let raw = grid.as_raw();
            let seconds = raw.duration.unwrap_or(self.duration);
            return Some(Marks {
                beats: seconds_to_fractions(raw.beats.iter().map(|beat| beat.at), seconds),
                downbeats: seconds_to_fractions(
                    grid.geometry().downbeats().iter().map(|beat| beat.at),
                    seconds,
                ),
            });
        }
        let analysis = artifacts.analysis()?;
        let frames = analysis.source_frames();
        analysis.beat().filter(|_| frames > 0).map(|grid| Marks {
            beats: frames_to_fractions(grid.artifact().beats(), frames),
            downbeats: frames_to_fractions(grid.artifact().downbeats(), frames),
        })
    }

    pub(crate) fn set_analysis(&mut self, analysis: Option<TrackArtifacts>) {
        let marks = analysis
            .as_ref()
            .and_then(|artifacts| self.marks(artifacts))
            .unwrap_or_default();
        self.beat_marks = marks.beats;
        self.downbeat_marks = marks.downbeats;
        self.unready_ranges = analysis
            .as_ref()
            .and_then(TrackArtifacts::analysis)
            .map_or_else(Arc::default, unready_ranges);
        self.analysis = analysis;
    }
}

fn fraction(frame: u64, total: f64) -> f32 {
    let frame_f: f64 = frame.as_();
    let frac: f32 = (frame_f / total).clamp(0.0, 1.0).as_();
    frac
}

fn frames_to_fractions(frames: &[u64], total: u64) -> Arc<[f32]> {
    if total == 0 {
        return empty_marks();
    }
    let total_f: f64 = total.as_();
    Arc::from_iter(frames.iter().map(|&frame| fraction(frame, total_f)))
}

#[derive(Default)]
struct Marks {
    beats: Arc<[f32]>,
    downbeats: Arc<[f32]>,
}

fn seconds_to_fractions<I: Iterator<Item = f64>>(seconds: I, total: f64) -> Arc<[f32]> {
    if !(total.is_finite() && total > 0.0) {
        return empty_marks();
    }
    Arc::from_iter(seconds.map(|at| {
        let fraction: f32 = (at / total).clamp(0.0, 1.0).as_();
        fraction
    }))
}

fn empty_marks() -> Arc<[f32]> {
    Arc::default()
}

fn ranges_to_fractions(ranges: &[Range<u64>], total: u64) -> Arc<[[f32; 2]]> {
    if ranges.is_empty() || total == 0 {
        return Arc::default();
    }
    let total_f: f64 = total.as_();
    Arc::from_iter(
        ranges
            .iter()
            .filter(|range| !range.is_empty())
            .map(|range| [fraction(range.start, total_f), fraction(range.end, total_f)]),
    )
}

#[cfg(test)]
use kithara::analysis::RangeSet;

mod consts {
    pub(super) const MEDIA_TIMESCALE: i32 = 600;
}

#[cfg(test)]
pub(crate) fn covered(runs: &[(u64, u64)], extent: Option<u64>) -> TrackAnalysis {
    let mut coverage = RangeSet::new();
    for &(start, end) in runs {
        coverage.insert(start..end);
    }
    TrackAnalysis::builder()
        .media_origin(Duration::ZERO)
        .token("track".into())
        .revision(1)
        .source_sample_rate(NonZeroU32::new(44_100).expect("a positive rate"))
        .maybe_extent(extent)
        .coverage(coverage)
        .build()
}

fn unready_ranges(analysis: &TrackAnalysis) -> Arc<[[f32; 2]]> {
    if analysis.extent().is_none() || analysis.is_complete() {
        return Arc::default();
    }
    ranges_to_fractions(&analysis.missing(), analysis.source_frames())
}

/// Owns the canonical [`UiState`] and bridges queue events to it. The
/// listener task is the only background writer; the UI thread commits
/// optimistic values through [`StateController::mutate`].
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct StateController {
    #[field(get, deref = false)]
    queue: AppQueueControl,
    state: Arc<Mutex<UiState>>,
    cancel: CancelToken,
    beat_clock: Mutex<BeatClockState>,
}

impl StateController {
    /// `cancel` must be a child of the deck master: the listener stops with its
    /// deck or with the app.
    pub(crate) fn new(
        queue: AppQueueControl,
        cancel: CancelToken,
        analysis: AnalysisHandle,
        grids: GridPost,
    ) -> Self {
        let state = Arc::new(Mutex::new(UiState::new(&queue)));

        let rx = queue.subscribe();
        task::spawn(listen(
            queue.clone(),
            Arc::clone(&state),
            cancel.clone(),
            rx,
            analysis,
            grids,
        ));

        Self {
            queue,
            state,
            cancel,
            beat_clock: Mutex::new(BeatClockState::default()),
        }
    }

    /// Apply a closure under the lock. Returns the closure's result.
    pub fn mutate<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut UiState) -> R,
    {
        let mut st = self.state.lock();
        f(&mut st)
    }

    /// Reads the state under the lock.
    pub fn read<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&UiState) -> R,
    {
        f(&self.state.lock())
    }

    /// Refreshes continuous values (position, duration, volume, current track,
    /// active variant) from the queue.
    pub fn refresh_continuous(&self) {
        let published = self.queue.snapshot();
        self.refresh_from(&published);
    }

    fn refresh_from(&self, published: &AppQueueSnapshot) {
        let consumed = published.track.as_ref().filter(|track| {
            track.consumed_epoch.is_some()
                && track
                    .mark
                    .is_some_and(|mark| mark.lane.segment == track.segment)
        });
        let position = published
            .confirmed_position
            .map_or(0.0, |pos| pos.as_secs_f64().max(0.0));
        let duration = published
            .track
            .as_ref()
            .and_then(|track| track.duration)
            .map_or(0.0, |duration| duration.as_secs_f64());
        let abr = published
            .track
            .as_ref()
            .and_then(|track| track.abr.as_ref());
        let current_variant = abr.and_then(AbrHandle::current_variant);
        let variants = abr.map_or_else(Default::default, AbrHandle::variants);
        let mode = abr.and_then(AbrHandle::mode);
        let mut st = self.state.lock();
        st.playing = published.is_playing();
        st.volume = f32::from(published.mix_settings().volume());
        st.speed = consumed.map_or_else(|| published.default_rate(), |track| track.speed);
        st.position = position;
        st.duration = duration;
        st.engine_load = published.engine_load();
        if let Some(current) = published.current
            && let Some(idx) = st.tracks.iter().position(|track| track.id == current)
        {
            st.current_track_index = Some(idx);
        }
        st.current_variant = current_variant
            .as_ref()
            .map(|info| info.variant_index.get());
        st.abr_variants = variants.iter().map(AbrVariant::from).collect();
        st.abr_mode = mode;
        st.active_variant = current_variant;
        drop(st);
        if consumed.is_some() {
            self.publish_dj_events();
        }
    }
}

#[cfg(test)]
pub(crate) mod test_fixture {
    use super::*;

    pub(crate) fn controller_on(
        queue: AppQueueControl,
        cancel: CancelToken,
        state: Arc<Mutex<UiState>>,
    ) -> StateController {
        StateController {
            queue,
            state,
            cancel,
            beat_clock: Mutex::new(BeatClockState::default()),
        }
    }
}

#[derive(Debug, Default)]
struct BeatClockState {
    last_beat_number: Option<i64>,
    published_track: Option<usize>,
}

impl StateController {
    /// The grid numbers each beat by its ordinal. A marker the pass could
    /// not place leaves a gap in the numbering rather than renumbering its
    /// neighbours.
    fn publish_dj_events(&self) {
        let (index, position, analysis) =
            self.read(|st| (st.current_track_index, st.position, st.analysis.clone()));
        let Some(current_index) = index else {
            self.beat_clock.lock().last_beat_number = None;
            return;
        };
        let Some(analysis) = analysis else {
            return;
        };
        let Some(grid) = analysis.grid().map(BeatGridModel::as_raw) else {
            return;
        };
        let slot = SlotId::new(1);
        let mut beat_clock = self.beat_clock.lock();
        if beat_clock.published_track != Some(current_index)
            && let Some(info) = bpm_info_from_grid(
                grid,
                analysis
                    .analysis()
                    .and_then(TrackAnalysis::beat)
                    .and_then(BeatSnapshot::confidence),
            )
        {
            self.queue
                .bus()
                .publish(DjEvent::BpmDetected { slot, info });
            beat_clock.published_track = Some(current_index);
            beat_clock.last_beat_number = None;
        }

        if grid.beats.is_empty() {
            return;
        }

        let crossed = grid.beats.partition_point(|beat| beat.at <= position);
        let last = beat_clock.last_beat_number;
        for beat in grid.beats[..crossed]
            .iter()
            .filter(|beat| last.is_none_or(|prev| beat.ordinal > prev))
        {
            let Some(beat_number) = beat.ordinal.to_u64() else {
                continue;
            };
            self.queue.bus().publish(DjEvent::BeatTick {
                slot,
                beat_number,
                timestamp: MediaTime::with_seconds(beat.at, consts::MEDIA_TIMESCALE),
            });
            beat_clock.last_beat_number = Some(beat.ordinal);
        }
    }
}

/// The tempo the deck announces comes from the published grid. Those times
/// are already media seconds on the source timeline. The announcement does
/// not depend on the track length the engine reports.
fn bpm_info_from_grid(grid: &RawBeatGrid, confidence: Option<f32>) -> Option<BpmInfo> {
    let first_beat = grid.beats.first()?;
    Some(BpmInfo::new(
        grid.bpm,
        confidence,
        Duration::from_secs_f64(first_beat.at),
    ))
}

impl Drop for StateController {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(crate) async fn listen(
    queue: AppQueueControl,
    state: Arc<Mutex<UiState>>,
    cancel: CancelToken,
    mut rx: EventReceiver<AnalysisEvent>,
    analysis: AnalysisHandle,
    grids: GridPost,
) {
    let mut held = HeldAnalysis {
        analysis,
        queue: queue.clone(),
        held: None,
        next: None,
        grids,
    };
    held.follow(&state).await;
    held.warm(&state).await;

    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            closed = held.changed() => held.mirror(&state, closed),
            event = rx.recv() => match event {
                Ok(Envelope { event, meta, .. }) => {
                    apply_event(&event, &meta, &queue, &state);
                    match event {
                        AnalysisEvent::Queue(
                            QueueEvent::NextTrackReady { .. }
                            | QueueEvent::CurrentTrackChanged { .. }
                            | QueueEvent::UpcomingChanged,
                        )
                        | AnalysisEvent::Engine(EngineEvent::Started)
                        | AnalysisEvent::Session(SessionEvent::RouteChanged { .. }) => {
                            held.follow(&state).await;
                        }
                        AnalysisEvent::Queue(QueueEvent::TrackAdded { .. } | QueueEvent::TrackRemoved { .. }) => {
                            held.follow(&state).await;
                            held.warm(&state).await;
                        }
                        _ => {}
                    }
                }
                Err(RecvError::Lagged(missed)) => {
                    warn!(missed, "queue events lagged; the deck resyncs from its queue");
                    resync_after_lag(&queue, &state);
                    held.follow(&state).await;
                    held.warm(&state).await;
                }
                Err(RecvError::Closed) => break,
            },
        }
    }
}

struct HeldAnalysis {
    analysis: AnalysisHandle,
    queue: AppQueueControl,
    held: Option<Held>,
    next: Option<Held>,
    grids: GridPost,
}

struct Held {
    track: TrackId,
    channel: Option<Channel>,
}

struct Channel {
    axis: NonZeroU32,
    rx: watch::Receiver<Option<TrackArtifacts>>,
}

impl Held {
    const fn new(track: TrackId) -> Self {
        Self {
            track,
            channel: None,
        }
    }

    fn grid(&self) -> Option<GridAnswer> {
        let publication = self.publication()?;
        let model = match publication.grid_state() {
            GridState::Pending => return None,
            GridState::Ready(model) => Ok(model.clone()),
            GridState::Refused(refusal) => Err(refusal),
        };
        Some(GridAnswer {
            model,
            item: self.track,
        })
    }

    fn publication(&self) -> Option<TrackArtifacts> {
        self.channel.as_ref()?.rx.borrow().clone()
    }
}

#[derive(Clone, Copy)]
enum Closed {
    Neither,
    Held,
    Next,
}

async fn changed(held: Option<&mut Held>) -> bool {
    match held.and_then(|held| held.channel.as_mut()) {
        Some(channel) => channel.rx.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

impl HeldAnalysis {
    async fn attach(&self, mut held: Held, axis: Option<NonZeroU32>) -> Held {
        if held.channel.as_ref().map(|channel| channel.axis) == axis {
            return held;
        }
        held.channel = None;
        if let Some(axis) = axis {
            held.channel = self.subscribe(held.track, axis).await;
        }
        held
    }

    fn axis(&self) -> Option<NonZeroU32> {
        let axis = NonZeroU32::new(self.queue.sample_rate());
        if axis.is_none() {
            warn!("analysis: the engine reports no sample rate; the deck observes nothing");
        }
        axis
    }

    async fn changed(&mut self) -> Closed {
        tokio::select! {
            open = changed(self.held.as_mut()) => if open { Closed::Neither } else { Closed::Held },
            open = changed(self.next.as_mut()) => if open { Closed::Neither } else { Closed::Next },
        }
    }

    /// Holds the current track and the loaded track the queue enters next,
    /// as the queue states them. An upcoming track that became current keeps
    /// its channel.
    async fn follow(&mut self, state: &Mutex<UiState>) {
        let shown = {
            let st = state.lock();
            st.current_track_index
                .and_then(|index| st.tracks.get(index).map(|track| track.id))
        };
        if self.held.as_ref().map(|held| held.track) != shown {
            self.held = None;
            self.held = match shown {
                Some(id) if self.next.as_ref().is_some_and(|next| next.track == id) => {
                    self.next.take()
                }
                Some(id) => Some(Held::new(id)),
                None => None,
            };
        }
        let upcoming = self.queue.upcoming().filter(|&id| {
            Some(id) != shown
                && self
                    .queue
                    .track(id)
                    .is_some_and(|track| track.status == TrackStatus::Loaded)
        });
        if self.next.as_ref().map(|next| next.track) != upcoming {
            self.next = None;
            self.next = upcoming.map(Held::new);
        }
        let axis = self.axis();
        if let Some(held) = self.held.take() {
            self.held = Some(self.attach(held, axis).await);
        }
        if let Some(next) = self.next.take() {
            self.next = Some(self.attach(next, axis).await);
        }
        self.mirror(state, Closed::Neither);
    }

    fn mirror(&mut self, state: &Mutex<UiState>, closed: Closed) {
        let shown = self.held.as_ref().and_then(Held::publication);
        for answer in self.held.iter().chain(&self.next).filter_map(Held::grid) {
            self.grids.send(answer);
        }
        let closed = match closed {
            Closed::Neither => None,
            Closed::Held => self.held.as_mut(),
            Closed::Next => self.next.as_mut(),
        };
        if let Some(held) = closed {
            held.channel = None;
        }
        let mut st = state.lock();
        if !same_revision(st.analysis.as_ref(), shown.as_ref()) {
            st.set_analysis(shown);
        }
    }

    async fn subscribe(&self, id: TrackId, axis: NonZeroU32) -> Option<Channel> {
        let source = self.queue.track_source(id)?;
        self.analysis
            .subscribe(self.queue.clone(), id, source, axis)
            .await
            .map(|rx| Channel { axis, rx })
    }

    async fn warm(&self, state: &Mutex<UiState>) {
        let ids: Vec<TrackId> = state.lock().tracks.iter().map(|track| track.id).collect();
        if let Some(axis) = self.axis() {
            self.analysis.warm(self.queue.clone(), ids, axis).await;
        }
    }
}

fn same_revision(shown: Option<&TrackArtifacts>, next: Option<&TrackArtifacts>) -> bool {
    match (shown, next) {
        (None, None) => true,
        (Some(shown), Some(next)) => {
            let identity = |artifacts: &TrackArtifacts| {
                artifacts
                    .analysis()
                    .map(|analysis| (analysis.token().clone(), analysis.revision()))
            };
            identity(shown) == identity(next)
        }
        _ => false,
    }
}

pub(crate) fn apply_event(
    event: &AnalysisEvent,
    meta: &EventMeta,
    q: &AppQueueControl,
    state: &Mutex<UiState>,
) {
    match *event {
        AnalysisEvent::Decoder(
            DecoderEvent::DecoderChanged { .. } | DecoderEvent::ResamplerConfigured { .. },
        )
        | AnalysisEvent::Audio(
            AudioEvent::FormatDetected { .. }
            | AudioEvent::FormatChanged { .. }
            | AudioEvent::PlaybackResamplerConfigured { .. },
        ) => {
            let current = q.current_signal_origin();
            let mut st = state.lock();
            if meta
                .track
                .is_some_and(|id| st.tracks.iter().any(|track| track.id == id))
            {
                st.signal.observe_media(event, meta, current);
            }
        }
        AnalysisEvent::Session(SessionEvent::RouteChanged { .. }) => {
            state.lock().signal.clear_route_facts(meta.seq);
        }
        AnalysisEvent::Queue(QueueEvent::TrackRemoved { id }) => {
            state.lock().signal.remove(id);
            apply_list(q, state);
        }
        AnalysisEvent::Queue(QueueEvent::CurrentTrackChanged { id }) => {
            let mut st = state.lock();
            let current_index = id.and_then(|id| st.tracks.iter().position(|track| track.id == id));
            st.current_track_index = current_index;
            st.track_name = current_index
                .and_then(|idx| st.tracks.get(idx).map(caption))
                .unwrap_or_default();
        }
        AnalysisEvent::Player(PlayerEvent::RateChanged { rate }) => {
            state.lock().playing = rate > 0.0;
        }
        AnalysisEvent::Player(PlayerEvent::VolumeChanged { volume }) => {
            let mut st = state.lock();
            st.volume = volume;
        }
        AnalysisEvent::Queue(
            QueueEvent::TrackAdded { .. }
            | QueueEvent::TrackMetadataChanged { .. }
            | QueueEvent::TrackProtocolChanged { .. }
            | QueueEvent::TrackStatusChanged { .. },
        ) => apply_list(q, state),
        _ => {}
    }
}

pub(crate) fn resync_after_lag(queue: &AppQueueControl, state: &Mutex<UiState>) {
    state.lock().signal = SignalObservation::default();
    apply_list(queue, state);
}

fn apply_list(queue: &AppQueueControl, state: &Mutex<UiState>) {
    let tracks = queue.tracks();
    let current = queue.current_index();
    let mut st = state.lock();
    st.tracks = tracks;
    st.current_track_index = shown_index(current, st.current_track_index, st.tracks.len());
    st.track_name = st
        .current_track_index
        .and_then(|idx| st.tracks.get(idx).map(caption))
        .unwrap_or_default();
}

fn caption(track: &TrackEntry) -> String {
    track.metadata().title.clone().unwrap_or_else(|| {
        std::path::Path::new(&track.name)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(&track.name)
            .to_owned()
    })
}

fn shown_index(current: Option<usize>, shown: Option<usize>, len: usize) -> Option<usize> {
    current
        .or(shown)
        .filter(|&index| index < len)
        .or_else(|| (len > 0).then_some(0))
}

/// One rung of the ABR ladder as the UI names it. It is the short label a
/// control shows and the fuller one it explains the rung with.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct AbrVariant {
    pub detail: String,
    pub label: String,
    pub index: usize,
}

impl From<&VariantInfo> for AbrVariant {
    fn from(info: &VariantInfo) -> Self {
        Self {
            index: info.variant_index.get(),
            label: variant_short_label(info),
            detail: variant_display_label_from_info(info),
        }
    }
}

fn variant_display_label_from_info(v: &VariantInfo) -> String {
    let bitrate = v.bandwidth_bps.map(|b| format!("{} kbps", b / 1000));
    let codec = v.codecs.as_deref().and_then(codec_label);
    match (bitrate, codec) {
        (Some(b), Some(c)) => format!("{b} \u{00b7} {c}"),
        (Some(b), None) => b,
        (None, Some(c)) => c.to_string(),
        (None, None) => v
            .name
            .clone()
            .unwrap_or_else(|| format!("variant {}", v.variant_index)),
    }
}

fn codec_label(codecs: &str) -> Option<&'static str> {
    Some(match AudioCodec::parse_hls_codec(codecs)? {
        AudioCodec::AacLc | AudioCodec::AacHe | AudioCodec::AacHeV2 => "AAC",
        AudioCodec::Mp3 => "MP3",
        AudioCodec::Flac => "FLAC",
        AudioCodec::Vorbis => "Vorbis",
        AudioCodec::Opus => "Opus",
        AudioCodec::Alac => "ALAC",
        _ => return None,
    })
}

fn variant_short_label(v: &VariantInfo) -> String {
    v.name.clone().unwrap_or_else(|| {
        v.bandwidth_bps.map_or_else(
            || format!("v{}", v.variant_index),
            |b| format!("{}k", b / 1000),
        )
    })
}

#[cfg(test)]
mod tests {
    use ::kithara::{
        abr::AbrMode,
        analysis::{BeatArtifact, BeatGridState, BeatSnapshot, BeatState},
        platform::{
            CancelToken,
            sync::{Arc, Mutex},
            time::{self, Duration},
            tokio::{
                self,
                sync::{mpsc, watch},
                task,
            },
        },
        play::{DjEvent, PlayerEvent},
        queue::{QueueEvent, TrackStatus},
    };
    use kithara_test_utils::kithara;

    use super::{
        BpmInfo, EngineEvent, EventReceiver, MediaTime, NonZeroU32, RangeSet, UiState,
        bpm_info_from_grid, codec_label, consts::MEDIA_TIMESCALE, covered, frames_to_fractions,
        listen, unready_ranges,
    };
    use crate::{
        analysis::{
            AnalysisHandle, Request, TrackArtifacts,
            fixtures::{
                answer_subscribe, grid_post, next_subscribe, queue_off, serve_subscribe, tone_mp3,
                track, wait_for_revision,
            },
        },
        pools::{AppHost, AppQueueControl},
        state::test_fixture::controller_on,
        waveform::TrackAnalysis,
    };

    fn progress(revision: u64) -> TrackArtifacts {
        let mut analysis = covered(&[(0, 1_000)], Some(1_000));
        analysis = TrackAnalysis::builder()
            .media_origin(Duration::ZERO)
            .token(analysis.token().clone())
            .revision(revision)
            .source_sample_rate(analysis.source_sample_rate())
            .maybe_extent(analysis.extent())
            .settled(true)
            .coverage(analysis.coverage().clone())
            .build();
        analysis.into()
    }

    async fn deck(
        host: &kithara_test_utils::off_thread::OffThread<(AppHost, AppQueueControl)>,
        queue: &AppQueueControl,
    ) -> (Arc<Mutex<UiState>>, mpsc::Receiver<Request>, CancelToken) {
        let state = Arc::new(Mutex::new(UiState::new(queue)));
        let (analysis, requests) = AnalysisHandle::channel(watch::channel(Arc::default()).1);
        let cancel = CancelToken::root();
        let grids = grid_post(host).await;
        task::spawn(listen(
            queue.clone(),
            Arc::clone(&state),
            cancel.clone(),
            queue.subscribe(),
            analysis,
            grids,
        ));
        (state, requests, cancel)
    }

    #[kithara::test(native, tokio)]
    async fn a_deck_observes_a_track_added_to_its_empty_queue() {
        let (host, queue) = queue_off().await;
        let (state, mut requests, cancel) = deck(&host, &queue).await;
        assert_eq!(state.lock().current_track_index, None);

        let (track_id, _) = track(&host, 1, "file:///tmp/track-1.mp3").await;
        let tx = time::timeout(
            Duration::from_secs(2),
            answer_subscribe(&mut requests, track_id),
        )
        .await
        .expect("the deck subscribes for the track its queue gained");

        assert_eq!(state.lock().current_track_index, Some(0));
        assert!(!queue.is_playing());
        tx.send_replace(Some(progress(1)));
        wait_for_revision(&state, 1).await;
        cancel.cancel();
        host.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn a_deck_lets_go_of_a_removed_track() {
        let (host, queue) = queue_off().await;
        let (track_id, _) = track(&host, 1, "file:///tmp/track-1.mp3").await;
        let (state, mut requests, cancel) = deck(&host, &queue).await;
        let tx = answer_subscribe(&mut requests, track_id).await;
        tx.send_replace(Some(progress(1)));
        wait_for_revision(&state, 1).await;

        host.call(move |(_, queue)| queue.remove(track_id).expect("remove test track"))
            .await;

        for _ in 0..2_000 {
            if tx.receiver_count() == 0 && state.lock().analysis.is_none() {
                break;
            }
            task::yield_now().await;
        }
        assert_eq!(
            tx.receiver_count(),
            0,
            "the deck drops the receiver of a track its queue lost"
        );
        let st = state.lock();
        assert_eq!(st.current_track_index, None);
        assert!(st.analysis.is_none(), "nothing is shown for no track");
        drop(st);
        cancel.cancel();
        host.close().await;
    }

    #[kithara::test(native, tokio)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(2))]
    async fn a_repeated_follow_for_the_same_track_keeps_the_publication_channel() {
        let (host, queue) = queue_off().await;
        let (track_id, _) = track(&host, 1, "file:///tmp/track-1.mp3").await;
        let (state, mut requests, cancel) = deck(&host, &queue).await;

        let tx = answer_subscribe(&mut requests, track_id).await;
        let Some(Request::Warm { track_ids, .. }) = requests.recv().await else {
            panic!("the deck warms its library");
        };
        assert_eq!(track_ids, vec![track_id]);
        tx.send_replace(Some(progress(1)));
        wait_for_revision(&state, 1).await;

        let render_cancel = cancel.child();
        {
            let _real_io = ::kithara::platform::flash::real_io();
            host.call(move |(host, queue)| {
                queue.set_eq_gain(0, -6.0).expect("set the deck EQ");
                crate::mock::render_host(host, 0..128, &render_cancel)
                    .expect("the deck EQ reaches the offline render");
            })
            .await;
        }
        hang_reset!();
        state.lock().abr_mode = Some(AbrMode::manual(1));
        queue
            .bus()
            .publish(QueueEvent::CurrentTrackChanged { id: Some(track_id) });
        queue.bus().publish(EngineEvent::Started);
        // Last on the same bus: once the deck shows the rate, it has followed
        // both events before it.
        queue.bus().publish(PlayerEvent::RateChanged { rate: 1.0 });
        let playing = async {
            for _ in 0..2_000 {
                hang_tick!();
                if state.lock().playing {
                    hang_reset!();
                    return true;
                }
                time::sleep(Duration::from_millis(1)).await;
            }
            false
        };
        tokio::select! {
            biased;
            _ = requests.recv() => panic!("the deck asked again for the track it observes"),
            playing = playing => assert!(playing, "the rate event reaches the UI"),
        }

        assert_eq!(
            tx.receiver_count(),
            1,
            "the deck still holds the channel it was answered on"
        );
        tx.send(Some(progress(2)))
            .expect("the pass publishes on the channel the deck holds");
        wait_for_revision(&state, 2).await;
        assert_eq!(
            queue.eq_gain(0),
            Some(-6.0),
            "event mirrors preserve the deck EQ"
        );

        controller_on(queue.clone(), cancel.child(), Arc::clone(&state)).refresh_continuous();
        assert_eq!(
            state.lock().abr_mode,
            None,
            "the deck shows the mode of its track's own ladder"
        );
        cancel.cancel();
        host.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn a_deck_lets_go_of_its_track_before_asking_for_the_next() {
        let (host, queue) = queue_off().await;
        let (first_id, _) = track(&host, 1, "file:///tmp/track-1.mp3").await;
        let (second_id, _) = track(&host, 2, "file:///tmp/track-2.mp3").await;
        let (_state, mut requests, cancel) = deck(&host, &queue).await;
        let first = answer_subscribe(&mut requests, first_id).await;

        host.call(move |(_, queue)| queue.remove(first_id).expect("remove test track"))
            .await;
        let (asked, reply) = time::timeout(Duration::from_secs(2), next_subscribe(&mut requests))
            .await
            .expect("the deck asks for the track it moved to");
        assert_eq!(asked, second_id, "the deck asks for the track it moved to");
        assert_eq!(
            first.receiver_count(),
            0,
            "and holds no receiver for the one it left while it waits"
        );
        drop(reply);
        cancel.cancel();
        host.close().await;
    }

    #[kithara::test(native, tokio)]
    async fn a_lagged_deck_resyncs_from_its_queue(tone_mp3: String) {
        let (host, queue) = queue_off().await;
        let (first_id, _) = track(&host, 1, &tone_mp3).await;
        let (state, mut requests, cancel) = deck(&host, &queue).await;
        let (asked, reply) = next_subscribe(&mut requests).await;
        assert_eq!(
            asked, first_id,
            "the deck asks for the track its queue holds"
        );
        let (second_id, _) = track(&host, 2, &tone_mp3).await;

        let render_cancel = cancel.child();
        time::timeout(Duration::from_secs(2), async {
            let mut frame = 0;
            while queue.current_index() != Some(0)
                || queue
                    .track(second_id)
                    .is_none_or(|entry| entry.status != TrackStatus::Loaded)
            {
                let frames = frame..frame + 128;
                frame += 128;
                let render_cancel = render_cancel.clone();
                host.call(move |(host, _)| {
                    crate::mock::render_host(host, frames, &render_cancel)
                        .expect("the host renders while the queue loads");
                })
                .await;
                task::yield_now().await;
            }
        })
        .await
        .expect("the queue enters its first track and loads its second");
        for _ in 0..=::kithara::events::DEFAULT_EVENT_BUS_CAPACITY {
            queue
                .bus()
                .publish(QueueEvent::CurrentTrackChanged { id: Some(first_id) });
        }
        let (first, first_rx) = ::kithara::platform::tokio::sync::watch::channel(None);
        assert!(reply.send(first_rx).is_ok(), "the deck waits for the reply");

        let (asked, reply) = next_subscribe(&mut requests).await;
        assert_eq!(
            asked, second_id,
            "the deck asks for the upcoming track whose announcement the lag dropped"
        );
        let (_second, second_rx) = ::kithara::platform::tokio::sync::watch::channel(None);
        assert!(
            reply.send(second_rx).is_ok(),
            "the deck waits for the reply"
        );
        time::timeout(Duration::from_secs(2), async {
            while !matches!(
                requests.recv().await,
                Some(Request::Warm { track_ids, .. }) if track_ids.len() == 2
            ) {}
        })
        .await
        .expect("the deck warms the library it read back after the lag");
        let st = state.lock();
        assert_eq!(st.tracks.len(), 2, "the list is read from the queue");
        assert_eq!(st.current_track_index, Some(0));
        drop(st);
        assert_eq!(
            first.receiver_count(),
            1,
            "the deck keeps observing the track it held through the lag"
        );
        cancel.cancel();
        host.close().await;
    }

    fn analysed(beats: Vec<(u64, Option<f32>)>) -> TrackAnalysis {
        TrackAnalysis::builder()
            .media_origin(Duration::ZERO)
            .token("track".into())
            .revision(1)
            .source_sample_rate(NonZeroU32::new(44_100).expect("a positive rate"))
            .extent(44_100)
            .beat(BeatSnapshot::new(
                BeatArtifact::new(120.0, beats, Vec::new()),
                BeatState::Provisional,
                Vec::new(),
            ))
            .build()
    }

    fn announcement(analysis: &TrackAnalysis) -> Option<BpmInfo> {
        let grid = analysis.grid().expect("the publication states a grid");
        bpm_info_from_grid(
            grid.as_raw(),
            analysis.beat().and_then(BeatSnapshot::confidence),
        )
    }

    fn published(analysis: &TrackAnalysis) -> BpmInfo {
        announcement(analysis).expect("a grid names a tempo")
    }

    #[kithara::test(native)]
    fn a_published_tempo_carries_the_confidence_its_grid_reports() {
        let info = published(&analysed(vec![(0, Some(0.4)), (22_050, Some(0.8))]));

        assert!((info.bpm - 120.0).abs() < f64::EPSILON);
        let confidence = info.confidence.expect("detected markers name a confidence");
        assert!(
            (confidence - 0.6).abs() < 1e-6,
            "the published confidence is the grid's own: {confidence}"
        );
    }

    #[kithara::test(native)]
    fn a_tempo_with_nothing_detected_publishes_no_confidence() {
        let info = announcement(&analysed(vec![(0, None), (22_050, None)]));

        assert!(
            info.is_none(),
            "a grid with no measured marker names no tempo, so nothing claims a confidence"
        );
    }

    #[kithara::test(native)]
    fn a_published_tempo_names_the_first_beat_in_media_seconds() {
        let info = published(&analysed(vec![(22_050, Some(0.9)), (44_100, Some(0.9))]));

        assert!(
            (info.first_beat_offset.as_secs_f64() - 0.5).abs() < 1e-9,
            "the first beat sits half a second in: {:?}",
            info.first_beat_offset
        );
    }

    fn publication(revision: u64, state: BeatState, beats: &[u64]) -> TrackAnalysis {
        let mut coverage = RangeSet::new();
        coverage.insert(0..220_500);
        TrackAnalysis::builder()
            .media_origin(Duration::ZERO)
            .token("deck-track".into())
            .revision(revision)
            .source_sample_rate(NonZeroU32::new(44_100).expect("a positive rate"))
            .extent(220_500)
            .settled(true)
            .coverage(coverage)
            .beat(BeatSnapshot::new(
                BeatArtifact::new(
                    120.0,
                    beats.iter().map(|&frame| (frame, Some(0.9))).collect(),
                    Vec::new(),
                ),
                state,
                Vec::new(),
            ))
            .build()
    }

    fn ticks(events: &mut EventReceiver<DjEvent>) -> Vec<MediaTime> {
        std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|envelope| match envelope.event {
                DjEvent::BeatTick { timestamp, .. } => Some(timestamp),
                _ => None,
            })
            .collect()
    }

    fn stamps(beats: &[u64]) -> Vec<MediaTime> {
        beats
            .iter()
            .map(|&frame| {
                MediaTime::with_seconds(
                    f64::from(u32::try_from(frame).unwrap_or(0)) / 44_100.0,
                    MEDIA_TIMESCALE,
                )
            })
            .collect()
    }

    #[kithara::test(native, tokio)]
    async fn the_deck_follows_the_grid_each_publication_states(tone_mp3: String) {
        let (host, queue) = queue_off().await;
        let (state, requests, cancel) = deck(&host, &queue).await;
        let (track_id, _source) = track(&host, 1, &tone_mp3).await;
        let tx = serve_subscribe(requests, track_id).await;
        let controller = controller_on(queue.clone(), cancel.child(), Arc::clone(&state));
        let mut events = queue.bus().subscribe::<DjEvent>();

        let first = [0, 22_050, 44_100];
        tx.send(Some(publication(1, BeatState::Provisional, &first).into()))
            .expect("the pass publishes");
        wait_for_revision(&state, 1).await;
        controller.mutate(|st| st.position = 1.0);
        controller.publish_dj_events();

        let announced = match events.try_recv().expect("the deck announces a tempo").event {
            DjEvent::BpmDetected { info, .. } => info,
            other => panic!("the deck announces the tempo first, not {other:?}"),
        };
        let grid_bpm = state
            .lock()
            .analysis
            .as_ref()
            .and_then(TrackArtifacts::grid)
            .expect("the publication states a grid")
            .as_raw()
            .bpm;
        assert!(
            (announced.bpm - grid_bpm).abs() < f64::EPSILON,
            "the announced tempo is the published grid's own: {announced:?}"
        );
        assert_eq!(
            ticks(&mut events),
            stamps(&first),
            "every tick stands where the grid puts its beat, in media seconds"
        );

        let then = [0, 22_050, 44_100, 66_150, 88_200];
        tx.send(Some(publication(2, BeatState::Final, &then).into()))
            .expect("the pass publishes again");
        wait_for_revision(&state, 2).await;
        controller.mutate(|st| st.position = 2.0);
        controller.publish_dj_events();

        assert_eq!(
            ticks(&mut events),
            stamps(&then[3..]),
            "the deck follows the later revision's grid without repeating itself"
        );
        assert_eq!(
            state
                .lock()
                .analysis
                .as_ref()
                .and_then(TrackArtifacts::grid)
                .expect("the later publication states a grid")
                .as_raw()
                .state,
            BeatGridState::Final,
            "the settled publication states a grid nothing will revise"
        );
        cancel.cancel();
        host.close().await;
    }

    #[kithara::test(native)]
    fn frames_to_fractions_maps_and_clamps() {
        assert!(frames_to_fractions(&[], 100).is_empty(), "empty input");
        assert!(
            frames_to_fractions(&[0, 50, 100], 0).is_empty(),
            "zero total yields empty"
        );

        let got = frames_to_fractions(&[0, 5_000, 10_000], 10_000);
        assert_eq!(got.len(), 3);
        assert!((got[0] - 0.0).abs() < 1e-6, "start at 0.0: {got:?}");
        assert!((got[1] - 0.5).abs() < 1e-6, "midpoint 0.5: {got:?}");
        assert!((got[2] - 1.0).abs() < 1e-6, "end at 1.0: {got:?}");

        let clamped = frames_to_fractions(&[2_000, 50_000], 10_000);
        assert!((clamped[0] - 0.2).abs() < 1e-6, "{clamped:?}");
        assert!(
            (clamped[1] - 1.0).abs() < 1e-6,
            "over-range clamps: {clamped:?}"
        );
        assert!(clamped[0] < clamped[1], "ascending preserved");
    }

    #[kithara::test(native)]
    fn a_fully_covered_track_has_no_unready_ranges() {
        let full = covered(&[(0, 1_000)], Some(1_000));

        assert!(unready_ranges(&full).is_empty());
    }

    #[kithara::test(native)]
    fn a_partly_covered_track_names_the_holes_it_left() {
        let partial = covered(&[(0, 200), (400, 600), (800, 900)], Some(1_000));

        let ranges = unready_ranges(&partial);

        assert_eq!(
            ranges.len(),
            3,
            "a hole sits between each pair of runs and after the last one: {ranges:?}"
        );
        assert_eq!(ranges[0], [0.2, 0.4], "{ranges:?}");
        assert_eq!(ranges[1], [0.6, 0.8], "{ranges:?}");
        assert_eq!(ranges[2], [0.9, 1.0], "{ranges:?}");
    }

    #[kithara::test(native)]
    fn a_track_of_unknown_length_claims_nothing_unready() {
        let live = covered(&[(0, 200), (400, 600)], None);

        assert!(
            unready_ranges(&live).is_empty(),
            "with no extent there is no rest of the track to be missing"
        );
    }

    #[kithara::test(native)]
    fn growing_coverage_only_shrinks_the_unready_set() {
        let revisions = [
            &[(0, 200)][..],
            &[(0, 200), (600, 800)][..],
            &[(0, 400), (600, 800)][..],
            &[(0, 1_000)][..],
        ];
        let mut ui = UiState::empty();
        let mut previous: Option<Vec<[f32; 2]>> = None;

        for runs in revisions {
            ui.set_analysis(Some(covered(runs, Some(1_000)).into()));
            let unready = ui.unready_ranges.to_vec();
            if let Some(previous) = previous {
                for range in &unready {
                    assert!(
                        previous
                            .iter()
                            .any(|was| was[0] <= range[0] && range[1] <= was[1]),
                        "a revision only takes ranges out: {range:?} was ready in {previous:?}"
                    );
                }
            }
            previous = Some(unready);
        }

        assert!(ui.unready_ranges.is_empty(), "the last revision covers all");
    }

    #[kithara::test(native)]
    fn codec_label_maps_known_hls_codecs() {
        assert_eq!(codec_label("mp4a.40.2"), Some("AAC"));
        assert_eq!(codec_label("mp4a.40.5"), Some("AAC"));
        assert_eq!(codec_label("mp4a.40.34"), Some("MP3"));
        assert_eq!(codec_label("flac"), Some("FLAC"));
        assert_eq!(codec_label("opus"), Some("Opus"));
        assert_eq!(codec_label("av01.0"), None);
    }
}
