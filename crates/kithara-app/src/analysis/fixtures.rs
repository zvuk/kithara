use std::{
    convert::Infallible,
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
};

use ::kithara::{
    analysis::{
        AnalysisFingerprint, AnalysisProgress, AnalysisToken, BeatArtifact, BeatGridModel,
        BeatGridState, BeatSnapshot, BeatState, Bucket, RangeSet, RawBeatGrid, Waveform,
    },
    assets::StorageBackend,
    download::{Downloader, DownloaderConfig},
    events::TrackId,
    host::HostConfig,
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken,
        sync::Mutex,
        time::{Duration, sleep},
        tokio::{
            self,
            runtime::Handle,
            sync::{mpsc, oneshot, watch},
            task,
        },
    },
    play::{PlayWorkerConfig, ResourcePrep, policy::DomainKeyPolicy},
    queue::QueueConfig,
    worker::{DispatcherConfig, TaskConfig, Worker, WorkerConfig},
};
use kithara_config::Configure;
use kithara_test_fixtures::{asset::Asset, assets};
use kithara_test_utils::{kithara, off_thread::OffThread};
use num_traits::ToPrimitive;
use url::Url;

use super::{Entry, Request, TrackArtifacts};
use crate::{
    config::{AppConfig, AppDrm},
    pools::{
        self, AppHost, AppQueue, AppQueueControl, AppStore, AppTrackSource, AppWorker, Pools,
        PoolsSection,
    },
    sources::build_resource_config,
    state::{GridPost, UiState},
    wave_cache::{AnalysisPersistence, AnalysisTarget, persistence::AnalysisPersistenceConfig},
    waveform::TrackAnalysis,
};

mod consts {
    use super::*;

    /// Polls and cadence of [`wait_for_revision`]: two virtual seconds, which is
    /// a pipeline statement rather than a host budget.
    pub(super) const REVISION_POLLS: usize = 2_000;

    pub(super) const REVISION_POLL_INTERVAL: Duration = Duration::from_millis(1);
}

pub(crate) fn test_pools() -> Pools {
    pools::build(&PoolsSection::default()).expect("valid app pool policy")
}

pub(crate) fn axis() -> NonZeroU32 {
    NonZeroU32::new(44_100).expect("fixture rate is non-zero")
}

pub(crate) fn other_axis() -> NonZeroU32 {
    NonZeroU32::new(48_000).expect("fixture rate is non-zero")
}

pub(crate) fn fingerprint() -> AnalysisFingerprint {
    AnalysisFingerprint::builder()
        .waveform("wave:test:v1")
        .build()
}

pub(crate) fn progress(analysis: TrackAnalysis) -> AnalysisProgress {
    AnalysisProgress::try_from(analysis).expect("settled fixture is valid progress")
}

/// One bucket of 0.5 band heights on both sides.
pub(crate) fn one_bucket_wave() -> Waveform {
    Waveform::try_new(vec![Bucket::new([0.5; 4], [0.5; 4])], NonZeroU64::MIN)
        .expect("hand-built buckets are valid")
}

pub(crate) fn grid() -> BeatSnapshot {
    BeatSnapshot::new(
        BeatArtifact::new(
            128.0,
            vec![(0, Some(0.9)), (500, None)],
            vec![(0, Some(0.9))],
        ),
        BeatState::Final,
        Vec::new(),
    )
}

pub(crate) fn snapshot(
    token: AnalysisToken,
    revision: u64,
    covered: u64,
    fingerprint: AnalysisFingerprint,
    beat: Option<BeatSnapshot>,
) -> TrackAnalysis {
    let mut coverage = RangeSet::new();
    coverage.insert(0..covered);
    TrackAnalysis::builder()
        .media_origin(Duration::ZERO)
        .token(token)
        .revision(revision)
        .source_sample_rate(axis())
        .extent(1_000)
        .settled(true)
        .coverage(coverage)
        .fingerprint(fingerprint)
        .waveform(one_bucket_wave())
        .maybe_beat(beat)
        .build()
}

/// A settled pass that produced beats and no waveform: the cache entry of a
/// track whose waveform came from somewhere else.
pub(crate) fn beats_only(fingerprint: AnalysisFingerprint) -> TrackAnalysis {
    let mut coverage = RangeSet::new();
    coverage.insert(0..1_000);
    TrackAnalysis::builder()
        .media_origin(Duration::ZERO)
        .token("test-track".into())
        .revision(4)
        .source_sample_rate(axis())
        .extent(1_000)
        .settled(true)
        .coverage(coverage)
        .fingerprint(fingerprint)
        .beat(grid())
        .build()
}

pub(crate) fn analysis() -> TrackAnalysis {
    snapshot("test-track".into(), 1, 1_000, fingerprint(), None)
}

pub(crate) fn revision_of(revision: u64) -> TrackAnalysis {
    snapshot("test-track".into(), revision, 1_000, fingerprint(), None)
}

pub(crate) fn revision_held(rx: &watch::Receiver<Option<TrackArtifacts>>) -> Option<u64> {
    rx.borrow()
        .as_ref()
        .and_then(TrackArtifacts::analysis)
        .map(TrackAnalysis::revision)
}

pub(crate) fn queue() -> (AppHost, AppQueueControl) {
    let worker = AppWorker::new(PlayWorkerConfig::builder(test_pools()).build());
    let mut host =
        pools::host(HostConfig::offline(worker.pools().clone()).build()).expect("test host");
    let prep = ResourcePrep::builder().worker(worker).build();
    let queue = AppQueue::new(
        QueueConfig::with_factory(pools::factory(host.settings()))
            .prep(prep)
            .build(),
    );
    let queue = host.insert(queue).expect("host accepts queue");
    let control = queue.control().clone();
    (host, control)
}

/// Where a deck under test sends its grid answers: the host of `queue_off`.
pub(crate) async fn grid_post(host: &OffThread<(AppHost, AppQueueControl)>) -> GridPost {
    let poster = host.call(|(host, _)| host.poster()).await;
    let deck = host
        .call(|(host, _)| host.deck_id())
        .await
        .expect("the host allocates a deck id");
    GridPost::new(deck, poster)
}

pub(crate) async fn queue_off() -> (OffThread<(AppHost, AppQueueControl)>, AppQueueControl) {
    queue_off_named("app-host").await
}

pub(crate) async fn queue_off_named(
    name: &'static str,
) -> (OffThread<(AppHost, AppQueueControl)>, AppQueueControl) {
    let host = OffThread::spawn(name, || Ok::<_, Infallible>(queue()))
        .await
        .expect("app host fixture is infallible");
    let control = host.call(|(_, control)| control.clone()).await;
    (host, control)
}

/// Appends a track from the host owner thread, as the app would.
pub(crate) async fn track(
    host: &OffThread<(AppHost, AppQueueControl)>,
    id: u64,
    url: &str,
) -> (TrackId, AppTrackSource) {
    let track_id = TrackId::from(id);
    let url = url.to_owned();
    host.call(move |(_, queue)| {
        queue
            .append_with_id(track_id, url)
            .expect("append test track");
        let source = queue.track_source(track_id).expect("track has a source");
        (track_id, source)
    })
    .await
}

pub(crate) fn memory_store() -> AppStore {
    AppStore::builder(test_pools())
        .backend(StorageBackend::Memory)
        .build()
}

pub(crate) fn app_config(cancel: &CancelToken, store: AppStore) -> AppConfig {
    let pools = test_pools();
    let worker = AppWorker::new(PlayWorkerConfig::builder(pools.clone()).build());
    let net = HttpClient::new(NetOptions::builder().build(), pools, cancel.child());
    AppConfig::builder()
        .drm(AppDrm::new(DomainKeyPolicy::new(Vec::new())))
        .downloader(Downloader::new({
            let config = DownloaderConfig::for_client(net.clone());
            #[cfg(not(target_arch = "wasm32"))]
            let config = config.runtime(Handle::current());
            config.build()
        }))
        .net(net)
        .shutdown(cancel.child())
        .worker(worker)
        .store(store)
        .build()
}

pub(crate) fn persistence(
    cancel: &CancelToken,
    pools: Pools,
    chunk_seconds: NonZeroU32,
) -> AnalysisPersistence {
    let worker = Worker::new(
        WorkerConfig::new()
            .with_cancel(cancel.child())
            .with_runtime(Handle::current()),
    );
    AnalysisPersistence::new(
        AnalysisPersistenceConfig::builder()
            .worker(worker)
            .pools(pools)
            .queue_capacity(NonZeroUsize::MIN)
            .chunk_duration(Duration::from_secs(u64::from(chunk_seconds.get())))
            .dispatcher(
                DispatcherConfig::builder()
                    .name("analysis-service-test")
                    .build(),
            )
            .task(TaskConfig::new())
            .build(),
    )
    .expect("persistence fixture starts")
}

fn asset_url(asset: &Asset) -> String {
    let path = asset.path().expect("fixture is stored on disk");
    assert!(path.is_file(), "fixture file exists: {}", path.display());
    Url::from_file_path(path)
        .expect("fixture path is absolute")
        .into()
}

#[kithara::fixture]
pub(crate) fn tone_mp3() -> String {
    asset_url(&assets::sine_mp3_a440_2s())
}

#[kithara::fixture]
pub(crate) fn tone_short_mp3() -> String {
    asset_url(&assets::sine_mp3_a440_half_s())
}

#[kithara::fixture]
pub(crate) fn rhythm_a_mp3() -> String {
    asset_url(&assets::rhythm_mp3_deck_a_120bpm_48k())
}

#[kithara::fixture]
pub(crate) fn rhythm_a_short_mp3() -> String {
    asset_url(&assets::rhythm_mp3_deck_a_120bpm_48k_half_s())
}

#[kithara::fixture]
pub(crate) fn rhythm_b_mp3() -> String {
    asset_url(&assets::rhythm_mp3_deck_b_120bpm_48k())
}

#[kithara::fixture]
pub(crate) fn rhythm_a_wav() -> String {
    asset_url(&assets::rhythm_wav_deck_a_120bpm_48k())
}

#[kithara::fixture]
pub(crate) fn rhythm_b_wav() -> String {
    asset_url(&assets::rhythm_wav_deck_b_120bpm_48k())
}

#[kithara::fixture]
pub(crate) fn short_wav() -> String {
    asset_url(&assets::sine_wav_a440_2s())
}

#[kithara::fixture]
pub(crate) fn long_wav() -> String {
    asset_url(&assets::sine_wav_a440_12s())
}

#[kithara::fixture]
pub(crate) fn constant_fifth_wav() -> String {
    asset_url(&assets::fixed_constant_wav_cd_fifth_1323000())
}

#[kithara::fixture]
pub(crate) fn constant_tenth_wav() -> String {
    asset_url(&assets::fixed_constant_wav_cd_tenth_1323000())
}

#[kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
pub(crate) async fn next_subscribe(
    requests: &mut mpsc::Receiver<Request>,
) -> (
    TrackId,
    oneshot::Sender<watch::Receiver<Option<TrackArtifacts>>>,
) {
    loop {
        hang_tick!("analysis subscription awaits a deck request".to_owned());
        let request = tokio::select! {
            request = requests.recv() => request,
            () = sleep(Duration::from_millis(100).min(__hang_detector.remaining())) => continue,
        };
        hang_reset!();
        match request {
            Some(Request::Subscribe {
                track_id, reply, ..
            }) => return (track_id, reply),
            Some(Request::Warm { .. }) => {}
            None => panic!("the deck subscribes"),
        }
    }
}

pub(crate) async fn answer_subscribe(
    requests: &mut mpsc::Receiver<Request>,
    expected: TrackId,
) -> watch::Sender<Option<TrackArtifacts>> {
    let (track_id, reply) = next_subscribe(requests).await;
    assert_eq!(track_id, expected, "for the track its queue holds");
    let (tx, rx) = watch::channel(None);
    assert!(reply.send(rx).is_ok(), "the deck waits for the reply");
    tx
}

/// Answers every subscription for `expected` from one publication channel,
/// the way the analysis service answers them from a track's entry.
///
/// A deck keeps the channel it holds while its track and axis hold, but a
/// different track or axis still releases that receiver and asks again. A
/// fixture that answers once leaves the deck holding nothing from that ask
/// onwards: it mirrors no further revision, and the pass that publishes sees
/// no receiver left. Serving every ask keeps the deck subscribed for as long
/// as the caller holds the sender.
pub(crate) async fn serve_subscribe(
    mut requests: mpsc::Receiver<Request>,
    expected: TrackId,
) -> watch::Sender<Option<TrackArtifacts>> {
    let tx = answer_subscribe(&mut requests, expected).await;
    let sender = tx.clone();
    task::spawn(serve_requests(requests, sender));
    tx
}

/// Answers every subscription for `expected` with a publication of `grid`.
pub(crate) async fn serve_grid(
    requests: mpsc::Receiver<Request>,
    expected: TrackId,
    grid: BeatGridModel,
) -> watch::Sender<Option<TrackArtifacts>> {
    let tx = serve_subscribe(requests, expected).await;
    tx.send_replace(Some(settled_analysis(grid)));
    tx
}

/// The publication of a settled local pass whose grid is `grid`: its beats
/// and bar lines placed as source frames on the fixture axis.
pub(crate) fn settled_analysis(grid: BeatGridModel) -> TrackArtifacts {
    let rate = f64::from(axis().get());
    let frame = |at: f64| {
        (at * rate)
            .round()
            .to_u64()
            .expect("a fixture position is a source frame")
    };
    let beats: Vec<(u64, Option<f32>)> = grid
        .geometry()
        .beats()
        .iter()
        .map(|beat| (frame(beat.at), Some(1.0)))
        .collect();
    let downbeats = grid
        .geometry()
        .downbeats()
        .iter()
        .map(|downbeat| (frame(downbeat.at), Some(1.0)))
        .collect();
    let raw = RawBeatGrid::from(grid);
    let extent = raw.duration.map(frame);
    let mut coverage = RangeSet::new();
    let covered_end = extent.unwrap_or_else(|| {
        beats
            .last()
            .and_then(|&(pos, _)| pos.checked_add(1))
            .unwrap_or(0)
    });
    if covered_end > 0 {
        coverage.insert(0..covered_end);
    }
    let state = if matches!(raw.state, BeatGridState::Final) {
        BeatState::Final
    } else {
        BeatState::Provisional
    };
    let analysis = TrackAnalysis::builder()
        .media_origin(Duration::ZERO)
        .token(raw.model_id.into())
        .revision(raw.revision)
        .source_sample_rate(axis())
        .maybe_extent(extent)
        .coverage(coverage)
        .settled(true)
        .beat(BeatSnapshot::new(
            BeatArtifact::new(raw.bpm, beats, downbeats),
            state,
            Vec::new(),
        ))
        .build();
    TrackArtifacts::new(Some(analysis), false)
}

/// The publication of a track whose pass failed: its grid is refused.
pub(crate) fn refused() -> TrackArtifacts {
    TrackArtifacts::new(None, true)
}

#[kithara::hang_watchdog(ctx = String)]
async fn serve_requests(
    mut requests: mpsc::Receiver<Request>,
    sender: watch::Sender<Option<TrackArtifacts>>,
) {
    loop {
        hang_tick!("analysis fixture awaits a subscription or channel closure".to_owned());
        let request =
            ::kithara::platform::time::timeout(__hang_detector.remaining(), requests.recv())
                .await
                .unwrap_or_else(|_| {
                    hang_tick!(
                        "analysis fixture awaits a subscription or channel closure".to_owned()
                    );
                    panic!("analysis fixture did not close")
                });
        let Some(request) = request else { return };
        hang_reset!();
        if let Request::Subscribe { reply, .. } = request {
            let _ = reply.send(sender.subscribe());
        }
    }
}

/// Wait until the deck has taken a publication at or past `revision`.
///
/// The poll sleeps rather than yielding. A bare yield leaves this task ready
/// for ever, so the engine never sees every participant idle and never moves
/// the virtual clock; a deck parked on a timer then waits on a clock this loop
/// is holding still, and the budget expires on a publication that was only
/// ever one clock step away.
#[kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
pub(crate) async fn wait_for_revision(state: &Mutex<UiState>, revision: u64) {
    let _ = __hang_detector.remaining();
    for _ in 0..consts::REVISION_POLLS {
        let observed = state
            .lock()
            .analysis
            .as_ref()
            .and_then(TrackArtifacts::analysis)
            .map(TrackAnalysis::revision);
        let remaining = __hang_detector.remaining();
        hang_tick!(format!(
            "deck read analysis while awaiting revision {revision}"
        ));
        assert!(
            !remaining.is_zero(),
            "analysis revision poll exceeded its idle budget"
        );
        if observed == Some(revision) {
            return;
        }
        sleep(consts::REVISION_POLL_INTERVAL).await;
    }
    panic!("revision {revision} never reached the deck");
}

pub(crate) fn entry(
    config: &AppConfig,
    queue: AppQueueControl,
    track_id: TrackId,
    source: AppTrackSource,
) -> Entry {
    let AppTrackSource::Uri(url) = source else {
        panic!("fixture tracks are appended by URL");
    };
    let config = build_resource_config(&url, config).expect("source yields a resource");
    let target = AnalysisTarget::for_config(&config).expect("source has an analysis target");
    Entry::new(target, config, queue, track_id)
}
