#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

//! The queue contract under test: **superseding a still-loading selection
//! cancels it so it never plays.** When `select(slow)` is followed by
//! `select(fast)` while `slow` is still constructing, the supersede path marks
//! `slow` [`TrackStatus::Cancelled`]; its loader completion must then skip
//! `replace_item`, and auto-advance must skip the cancelled entry — so `slow`
//! never becomes `current()`, not even after `fast` plays out.
//!
//! Determinism: the supersede premise is gated, not timed. An **init gate**
//! (`EXT-X-MAP` body withhold) parks `slow`'s off-RT blocking construction read
//! (the initial-decoder build inside `Resource::new` reads the container header
//! from the init body), holding `slow`'s loader in `Loading` until the test
//! releases it — so the test drives `select(slow)`/`select(fast)` while `slow`
//! is provably still constructing. There is no reliance on wall-clock
//! construction speed: the older `select(slow)` → `sleep(50ms)` →
//! `select(fast)` window was a lottery, because the slow fixture's per-segment
//! delay only gates media-segment bodies fetched at *playback*, while
//! construction (playlists + size HEADs + the init/header read) is otherwise
//! undelayed — so `slow` routinely reached `Loaded` before the second select,
//! leaving the supersede path untaken.
use kithara::{
    abr::AbrMode,
    assets::AssetStore,
    download::{Downloader, DownloaderConfig},
    events::{EventBus, EventReceiver, TrackId},
    host::HostConfig,
    net::NetOptions,
    platform::{
        CancelToken,
        time::{self, Duration, sleep},
        tokio::sync::broadcast::error::RecvError,
    },
    play::{PlayWorker, PlayWorkerConfig, ResourceConfig, ResourceSrc},
    queue::{
        ActionAtItemEnd, Queue, QueueConfig, QueueControl, QueueEvent, TrackSource, TrackStatus,
        Transition,
    },
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, InitGateHandle, TestServerHelper,
    event::TestEvent,
    kithara,
    offline::{OfflineQueue, QueueTicker, RENDER_PACE},
};
use kithara_test_utils::{TestTempDir, temp_dir};
use url::Url;

#[kithara::test(tokio, timeout(Duration::from_secs(30)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
async fn a_press_before_f_on_one_slot_leaves_the_sounding_track_untouched() {
    use kithara::{
        play::{CrossfadeSettings, DeckMixerConfig, ResourcePrep},
        queue::QueueSettings,
    };
    use kithara_test_fixtures::{assets, signal::mean_abs};

    let config = HostConfig::offline(pools()).build();
    let queue = Queue::new(
        QueueConfig::builder()
            .prep(
                ResourcePrep::builder()
                    .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
                    .block_on_underrun(true)
                    .build(),
            )
            .store(AssetStore::builder(pools()).build())
            .mixer(
                DeckMixerConfig::builder()
                    .slots(std::num::NonZeroUsize::new(1).expect("one slot"))
                    .build(),
            )
            .settings(
                QueueSettings::builder()
                    .crossfade(CrossfadeSettings {
                        duration: 0.5,
                        ..Default::default()
                    })
                    .build(),
            )
            .build(),
    );
    let harness = OfflineQueue::new(config, queue)
        .await
        .expect("one-slot host");
    let mut events = harness.control().subscribe();
    let sources = [
        assets::constant_wav_loud_1_5s(),
        assets::constant_wav_quiet_1_5s(),
        assets::constant_wav_four_1_5s(),
    ];
    let mut ids = Vec::new();
    for source in sources.iter().take(1) {
        hang_tick!(String::from("append one-slot incumbent"));
        let source = kithara_integration_tests::offline::asset_source(source);
        ids.push({
            let _real_io = kithara::platform::flash::real_io();
            harness
                .run(move |queue| queue.append(source))
                .await
                .expect("append")
        });
        hang_reset!();
    }
    let first = ids[0];
    harness
        .run(move |queue| queue.select(first, Transition::None))
        .await
        .expect("select first");
    harness.run(QueueControl::play).await;
    {
        let _real_io = kithara::platform::flash::real_io();
        let mut position = harness.control().position_seconds();
        while position.is_none_or(|position| position <= 0.1) {
            hang_tick!(format!(
                "one-slot incumbent enters before its successors: {position:?}"
            ));
            harness.render(128).await;
            let next = harness.control().position_seconds();
            if next != position {
                position = next;
                hang_reset!();
            }
            sleep(Duration::from_millis(1)).await;
        }
    }
    for source in sources.into_iter().skip(1) {
        hang_tick!(String::from("append one-slot successor"));
        let source = kithara_integration_tests::offline::asset_source(&source);
        ids.push({
            let _real_io = kithara::platform::flash::real_io();
            harness
                .run(move |queue| queue.append(source))
                .await
                .expect("append")
        });
        hang_reset!();
    }
    let cancelled = ids[1];
    let selected = ids[2];
    let deadline = time::Instant::now() + Duration::from_secs(10);
    let prepared_at = harness.host().position();
    let control = harness.control();
    let mut loading_events: EventReceiver<TestEvent> = control.subscribe();
    hang_reset!();
    kithara_integration_tests::waits::wait_for_loader_done_event(
        &mut loading_events,
        &control,
        cancelled,
        deadline
            .saturating_duration_since(time::Instant::now())
            .min(__hang_detector.remaining()),
    )
    .await
    .expect("one-slot successor loads before F without consuming incumbent frames");
    assert!(
        time::Instant::now() < deadline,
        "replacement must arm before F"
    );
    hang_reset!();
    assert_eq!(
        harness.host().position(),
        prepared_at,
        "waiting for the one-slot loader must not consume the before-F audio window"
    );
    assert_eq!(
        control.track(cancelled).expect("one-slot successor").status,
        TrackStatus::Loaded
    );
    let pcm = harness.render(128).await;
    assert_eq!(control.current().map(|track| track.id), Some(first));
    assert!(
        control
            .position_seconds()
            .is_some_and(|position| position > 0.1)
    );
    let reference = mean_abs(&pcm);
    assert!(
        control
            .position_seconds()
            .is_some_and(|position| position < 0.9)
    );
    assert!(reference > 0.1, "first track is audible");
    let _ = harness.render(128).await;
    assert_eq!(
        harness.control().current().map(|track| track.id),
        Some(first)
    );
    assert!(
        harness
            .control()
            .position_seconds()
            .is_some_and(|position| position < 0.9)
    );
    while events.try_recv().is_ok() {
        hang_tick!("draining events before selecting the replacement".to_owned());
        hang_reset!();
    }
    harness
        .run(move |queue| queue.select(selected, Transition::Crossfade))
        .await
        .expect("press is accepted");
    let deadline = time::Instant::now() + Duration::from_secs(10);
    let mut changed = false;
    {
        let _real_io = kithara::platform::flash::real_io();
        hang_reset!();
        while !changed {
            hang_tick!(format!(
                "one-slot selection waits for its entry receipt: current={:?}, target={:?}",
                harness.control().current().map(|track| track.id),
                harness.control().track(selected).map(|track| track.status)
            ));
            assert!(
                time::Instant::now() < deadline,
                "selected track becomes current"
            );
            let pcm = harness.render(128).await;
            while let Ok(event) = events.try_recv() {
                hang_tick!("a_press_before_f_on_one_slot_leaves_the_sounding_track_untouched waits for playback progress".to_owned());
                hang_reset!();
                match event.event {
                    QueueEvent::CurrentTrackChanged { id: Some(id) } => {
                        assert_ne!(id, cancelled);
                        changed |= id == selected;
                    }
                    QueueEvent::CrossfadeStarted { .. } => {
                        assert!(changed, "only the selected track starts a crossfade");
                    }
                    _ => {}
                }
            }
            if !changed {
                assert!(
                    (mean_abs(&pcm) - reference).abs() < 0.02,
                    "the cancelled replacement never dips the incumbent"
                );
            }
            sleep(Duration::from_millis(1)).await;
        }
    }
    assert_eq!(
        harness.control().current().map(|track| track.id),
        Some(selected)
    );
    assert_eq!(
        harness
            .control()
            .track(cancelled)
            .expect("cancelled item")
            .status,
        TrackStatus::Cancelled
    );
    let pcm = harness.render(16_384).await;
    assert!(
        mean_abs(&pcm[pcm.len() - 256..]) > 0.005,
        "selected track is audible"
    );
    harness.close().await;
    hang_reset!();
}

use crate::bufpool_ext::{TestPools, pools};

mod consts {
    use super::Duration;

    /// Number of repetitions inside the concurrent-completion stress case.
    /// Pre-`select_apply`-lock this barged in; kept high for catch rate.
    pub(super) const STRESS_ITERATIONS: u32 = 30;
    /// `fast` fixture: 1 segment × 2 s = 2 s. Short enough that it plays to
    /// its natural end inside the observation window, opening the
    /// auto-advance gate so the test exercises the "after fast plays out"
    /// branch.
    pub(super) const FAST_SEGMENT_COUNT: usize = 1;
    pub(super) const FAST_SEGMENT_DURATION_S: f64 = 2.0;
    /// `slow` fixture: several segments so it cannot finish during the
    /// observation window once released.
    pub(super) const SLOW_SEGMENT_COUNT: usize = 4;
    pub(super) const SLOW_SEGMENT_DURATION_S: f64 = 4.0;
    /// The single variant of each fixture; its init segment is what the gate
    /// withholds.
    pub(super) const VARIANT: usize = 0;
    /// Loader settle deadline.
    pub(super) const LOAD_DEADLINE: Duration = Duration::from_secs(30);
    /// Deadline for an observable to reach an expected value (init GET
    /// arrival, status transition, current-id change). A real stall trips
    /// this rather than being masked.
    pub(super) const OBSERVE_DEADLINE: Duration = Duration::from_secs(10);
    /// Hard cap on the post-`fast` current-track event watch — the window in
    /// which an unauthorised flip to `slow` would surface as
    /// `CurrentTrackChanged { id: Some(slow_id) }`. Exceeds
    /// `FAST_SEGMENT_DURATION_S` so `fast`'s natural end (and the auto-advance
    /// that must skip the cancelled `slow`) fires inside it.
    pub(super) const POST_FAST_OBSERVE: Duration = Duration::from_secs(5);
    /// Polling interval for the init-gate counter observable
    /// (`wait_for_init_requested`).
    pub(super) const STATUS_POLL: Duration = Duration::from_millis(5);
    /// Gap between `select(slow)` and `select(fast)` in the completion-race
    /// test: long enough for slow's loader completion to fire around the
    /// superseding select (the contended window), short relative to
    /// `RACE_OBSERVE`. A deliberate race-widening pacing delay with no
    /// state-wait equivalent — synchronising on a settled state would dissolve
    /// the contended window (see the test's own note).
    pub(super) const RACE_GAP: Duration = Duration::from_millis(50);
    /// Window after `fast` becomes current during which the completion-race
    /// test watches for a barge-in (slow stomping current fast). Ample for the
    /// racing completion's `select_item` to land (~tens of ms when it does).
    /// How long `fast` takes to load is bounded separately by
    /// `OBSERVE_DEADLINE`.
    pub(super) const RACE_OBSERVE: Duration = Duration::from_secs(1);
}

/// Build a single-variant HLS fixture and return its [`CreatedHls`] handle so
/// the caller can register an init gate against its token. No per-segment
/// delay: the gate, not wall-clock timing, controls loader readiness.
async fn build_hls(
    helper: &TestServerHelper,
    segment_count: usize,
    segment_duration_s: f64,
) -> CreatedHls {
    helper
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(1)
                .segments_per_variant(segment_count)
                .segment_duration_secs(segment_duration_s)
                .packaged_audio_aac_lc(44_100, 2),
        )
        .await
        .expect("create local HLS fixture")
}

async fn build_queue(
    temp_dir: &TestTempDir,
) -> (OfflineQueue<TestPools>, Downloader, AssetStore<TestPools>) {
    let store = kithara_integration_tests::disk_asset_store(temp_dir.path());
    let pools = pools();
    let session = HostConfig::offline(pools.clone()).build();
    let player = kithara::play::ResourcePrep::builder()
        .worker(PlayWorker::new(
            PlayWorkerConfig::builder(pools.clone()).build(),
        ))
        .build();
    let queue = OfflineQueue::paced(
        session,
        Queue::new(
            QueueConfig::builder()
                .prep(player)
                .store(store.clone())
                .build(),
        ),
        RENDER_PACE,
    )
    .await
    .expect("create product offline queue");
    let downloader = Downloader::new(
        DownloaderConfig::for_client(TestServerHelper::shared_client(
            NetOptions::default(),
            CancelToken::never(),
        ))
        .runtime(kithara::platform::tokio::runtime::Handle::current())
        .build(),
    );
    (queue, downloader, store)
}

/// Await the next [`QueueEvent`] matching `pred` on `rx`, bounded by
/// `deadline` as a hard safety cap. Returns the matched event, or `None` on
/// timeout / bus closure. Lagged is non-fatal (the per-test bus has ample
/// capacity); we re-loop to keep draining, mirroring the sibling-test idiom.
#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn next_queue_event<F>(
    rx: &mut EventReceiver<TestEvent>,
    deadline: Duration,
    mut pred: F,
) -> Option<QueueEvent>
where
    F: FnMut(&QueueEvent) -> bool,
{
    let start = time::Instant::now();
    loop {
        hang_tick!("waiting for the next matching queue event".to_owned());
        let remaining = deadline.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return None;
        }
        match time::timeout(remaining.min(__hang_detector.remaining()), rx.recv())
            .await
            .map(|r| r.map(|env| env.event))
        {
            Ok(Ok(TestEvent::Queue(ev))) if pred(&ev) => {
                hang_reset!();
                return Some(ev);
            }
            Ok(Ok(_)) | Ok(Err(RecvError::Lagged(_))) => {
                hang_reset!();
            }
            Ok(Err(RecvError::Closed)) => return None,
            Err(_) => {
                if start.elapsed() < deadline {
                    hang_tick!("queue event producer made no progress".to_owned());
                }
                return None;
            }
        }
    }
}

/// Wait until `track_id` reaches a terminal loaded state, driven by
/// [`QueueEvent::TrackStatusChanged`]. Subscribes first, then snapshots the
/// current status (so an already-terminal track returns immediately), then
/// blocks on the event stream — no polling.
async fn wait_for_loader_done(
    queue: &QueueControl<TestPools>,
    track_id: TrackId,
    deadline: Duration,
) -> Result<(), String> {
    let mut rx = queue.subscribe();
    if let Some(entry) = queue.track(track_id) {
        match &entry.status {
            TrackStatus::Loaded | TrackStatus::Consumed | TrackStatus::Cancelled => {
                return Ok(());
            }
            TrackStatus::Failed(err) => return Err(format!("track entered Failed: {err}")),
            TrackStatus::Pending | TrackStatus::Loading | TrackStatus::Slow => {}
        }
    }
    let matched = next_queue_event(&mut rx, deadline, |ev| {
        matches!(
            ev,
            QueueEvent::TrackStatusChanged { id, status }
                if *id == track_id
                    && matches!(
                        status,
                        TrackStatus::Loaded
                            | TrackStatus::Consumed
                            | TrackStatus::Cancelled
                            | TrackStatus::Failed(_)
                    )
        )
    })
    .await;
    match matched {
        Some(QueueEvent::TrackStatusChanged {
            status: TrackStatus::Failed(err),
            ..
        }) => Err(format!("track entered Failed: {err}")),
        Some(_) => Ok(()),
        None => Err(format!(
            "timeout after {deadline:?} (last status: {:?})",
            queue.track(track_id).map(|e| e.status)
        )),
    }
}

async fn wait_for_queue_state<S, E>(
    queue: &QueueControl<TestPools>,
    deadline: Duration,
    snapshot: S,
    event: E,
) -> bool
where
    S: FnOnce(&QueueControl<TestPools>) -> bool,
    E: FnMut(&QueueEvent) -> bool,
{
    let mut rx = queue.subscribe();
    snapshot(queue) || next_queue_event(&mut rx, deadline, event).await.is_some()
}

/// Poll the gate's in-process `requested()` counter until the withheld init
/// GET has reached the server, under a hard deadline. This is the empirical
/// proof that the loader is parked on the gate (not merely slow), and
/// synchronizes on an observable rather than on wall-clock timing.
#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
async fn wait_for_init_requested(gate: &InitGateHandle, deadline: Duration) -> Result<(), String> {
    let start = time::Instant::now();
    loop {
        hang_tick!(format!(
            "waiting for gated init GET; requested={}",
            gate.requested()
        ));
        if gate.requested() >= 1 {
            hang_reset!();
            return Ok(());
        }
        if start.elapsed() >= deadline {
            return Err(format!(
                "init GET never reached the gate within {deadline:?} (requested={})",
                gate.requested()
            ));
        }
        sleep(consts::STATUS_POLL).await;
    }
}

/// Watch the queue's current-track event stream, asserting `current()` never
/// flips to `slow_id`. The success terminal (fast plays out, auto-advance
/// skips the cancelled slow, queue ends) is [`QueueEvent::QueueEnded`] or
/// [`QueueEvent::CurrentTrackChanged`] with `id: None`; the forbidden event is
/// `CurrentTrackChanged { id: Some(slow_id) }`. Bounded by
/// `consts::POST_FAST_OBSERVE` as a hard cap — exhausting it without a
/// barge-in is itself the absence-over-the-window success. Caller must have
/// already confirmed `fast` is current, so the only future current-change is
/// the end-of-`fast` auto-advance this races.
async fn assert_no_barge_in(
    queue: &QueueControl<TestPools>,
    slow_id: TrackId,
) -> Result<(), String> {
    let mut rx = queue.subscribe();
    let terminal = next_queue_event(&mut rx, consts::POST_FAST_OBSERVE, |ev| match ev {
        QueueEvent::QueueEnded | QueueEvent::CurrentTrackChanged { id: None } => true,
        QueueEvent::CurrentTrackChanged { id: Some(id) } => *id == slow_id,
        QueueEvent::TrackAdded { .. }
        | QueueEvent::TrackRemoved { .. }
        | QueueEvent::TrackStatusChanged { .. }
        | QueueEvent::TrackMetadataChanged { .. }
        | QueueEvent::TrackAnalysisChanged { .. }
        | QueueEvent::CurrentTrackAdvance { .. }
        | QueueEvent::TrackLoadFailed { .. }
        | QueueEvent::CrossfadeSettingsChanged { .. }
        | QueueEvent::PlaybackOrderChanged { .. }
        | QueueEvent::ActionAtItemEndChanged { .. }
        | QueueEvent::RepeatModeChanged { .. }
        | QueueEvent::NextTrackReady { .. }
        | QueueEvent::UpcomingChanged
        | QueueEvent::CrossfadeStarted { .. } => false,
    })
    .await;
    match terminal {
        Some(QueueEvent::CurrentTrackChanged { id: Some(id) }) if id == slow_id => Err(format!(
            "slow_id barged in (CurrentTrackChanged {{ id: Some({slow_id:?}) }})"
        )),
        // QueueEnded / CurrentTrackChanged{None} = success; a None timeout
        // (no current-change at all within the window) is also no barge-in.
        _ => Ok(()),
    }
}

fn mk_cfg(
    url: &Url,
    downloader: &Downloader,
    store: &AssetStore<TestPools>,
) -> ResourceConfig<TestPools> {
    ResourceConfig::for_src(ResourceSrc::parse(url.as_str()).expect("valid fixture URL"))
        .downloader(downloader.clone())
        .store(store.clone())
        .initial_abr_mode(AbrMode::Auto(None))
        .build()
}

/// Deterministic supersede-while-loading: gate `slow`'s init so it is provably
/// `Loading`, `select(slow)` then `select(fast)` (now deterministically taking
/// the supersede path → `slow` marked `Cancelled`), release `slow`'s init so
/// its loader completes and skips on the cancelled status, then assert `slow`
/// never becomes `current()` — including after `fast` plays out.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn supersede_while_loading_cancels_slow_track(
    #[future(awt)] race_tracks: (TestServerHelper, CreatedHls, CreatedHls),
) {
    let (helper, fast, slow) = race_tracks;
    // Withhold slow's active-variant init body: holds its loader in `Loading`.
    let slow_init = helper.register_init_gate(slow.token(), consts::VARIANT);
    let fast_url = fast.master_url();
    let slow_url = slow.master_url();

    let temp = temp_dir();
    let (queue, downloader, store) = build_queue(&temp).await;
    let mut tick_handle = QueueTicker::spawn(queue.control(), Duration::from_millis(50));

    let fast_id = queue
        .run({
            let source = TrackSource::Config(Box::new(mk_cfg(&fast_url, &downloader, &store)));
            move |q| q.append(source)
        })
        .await
        .expect("append fast track");
    let slow_id = queue
        .run({
            let source = TrackSource::Config(Box::new(mk_cfg(&slow_url, &downloader, &store)));
            move |q| q.append(source)
        })
        .await
        .expect("append slow track");

    // fast is undelayed and ungated → it reaches a terminal loaded state.
    wait_for_loader_done(&queue, fast_id, consts::LOAD_DEADLINE)
        .await
        .unwrap_or_else(|e| panic!("fast load: {e}"));

    // EMPIRICAL PROOF the gate holds slow in a loading state: the init GET
    // reached the gate, and slow is NOT `Loaded` (it is parked, not merely
    // slow). Without this, the supersede path below would not be taken.
    wait_for_init_requested(&slow_init, consts::OBSERVE_DEADLINE)
        .await
        .unwrap_or_else(|e| panic!("slow init gate: {e}"));
    let slow_status = queue.track(slow_id).map(|e| e.status);
    assert!(
        matches!(
            slow_status,
            Some(TrackStatus::Pending | TrackStatus::Loading | TrackStatus::Slow)
        ),
        "init gate must hold slow in a loading state, got {slow_status:?}"
    );

    // select(slow): slow is loading → stashed as the pending selection.
    queue
        .run(move |q| q.select(slow_id, Transition::None))
        .await
        .expect("select slow");
    // select(fast): supersedes the pending slow selection → slow Cancelled.
    queue
        .run(move |q| q.select(fast_id, Transition::None))
        .await
        .expect("select fast");

    // Deterministic: the supersede marked slow Cancelled synchronously.
    let cancelled = wait_for_queue_state(
        &queue,
        consts::OBSERVE_DEADLINE,
        |queue| queue.track(slow_id).map(|entry| entry.status) == Some(TrackStatus::Cancelled),
        |event| {
            matches!(
                event,
                QueueEvent::TrackStatusChanged { id, status }
                    if *id == slow_id && *status == TrackStatus::Cancelled
            )
        },
    )
    .await;
    assert!(
        cancelled,
        "supersede must cancel slow within {:?} (last={:?})",
        consts::OBSERVE_DEADLINE,
        queue.track(slow_id).map(|entry| entry.status),
    );

    // Release the init so slow's loader completes. Its `spawn_apply_after_load`
    // completion must observe the Cancelled status and skip `replace_item`, so
    // slow stays Cancelled (never Loaded → never plantable for handover).
    slow_init.release();
    wait_for_loader_done(&queue, slow_id, consts::LOAD_DEADLINE)
        .await
        .unwrap_or_else(|e| panic!("slow load after release: {e}"));
    assert_eq!(
        queue.track(slow_id).map(|e| e.status),
        Some(TrackStatus::Cancelled),
        "cancelled-then-completed slow load must remain Cancelled, not flip to Loaded",
    );

    let fast_current = wait_for_queue_state(
        &queue,
        consts::OBSERVE_DEADLINE,
        |queue| queue.current().map(|entry| entry.id) == Some(fast_id),
        |event| {
            matches!(
                event,
                QueueEvent::CurrentTrackChanged { id: Some(id) } if *id == fast_id
            )
        },
    )
    .await;
    assert!(
        fast_current,
        "fast never became current within {:?} (last={:?})",
        consts::OBSERVE_DEADLINE,
        queue.current().map(|entry| entry.id),
    );

    // Across the whole window — including after fast plays out and
    // auto-advance runs — slow must never become current.
    assert_no_barge_in(&queue, slow_id)
        .await
        .unwrap_or_else(|e| panic!("{e}"));

    tick_handle.stop().await;
    queue.close().await;
}

/// `play()` right after `select(target)` must keep that pending selection.
/// Both loads are gated so the head track is still loading when `play()`
/// runs; `play()` must not re-point the pending selection at the head and
/// cancel the user's pick.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn play_keeps_pending_select_of_loading_track(
    #[future(awt)] race_tracks: (TestServerHelper, CreatedHls, CreatedHls),
) {
    let (helper, head, target) = race_tracks;
    let head_init = helper.register_init_gate(head.token(), consts::VARIANT);
    let target_init = helper.register_init_gate(target.token(), consts::VARIANT);
    let head_url = head.master_url();
    let target_url = target.master_url();

    let temp = temp_dir();
    let (queue, downloader, store) = build_queue(&temp).await;
    let mut tick_handle = QueueTicker::spawn(queue.control(), Duration::from_millis(50));

    let head_id = queue
        .run({
            let source = TrackSource::Config(Box::new(mk_cfg(&head_url, &downloader, &store)));
            move |q| q.append(source)
        })
        .await
        .expect("append head track");
    let target_id = queue
        .run({
            let source = TrackSource::Config(Box::new(mk_cfg(&target_url, &downloader, &store)));
            move |q| q.append(source)
        })
        .await
        .expect("append target track");
    wait_for_init_requested(&head_init, consts::OBSERVE_DEADLINE)
        .await
        .unwrap_or_else(|e| panic!("head init gate: {e}"));
    wait_for_init_requested(&target_init, consts::OBSERVE_DEADLINE)
        .await
        .unwrap_or_else(|e| panic!("target init gate: {e}"));

    queue
        .run(move |q| q.select(target_id, Transition::None))
        .await
        .expect("select target");
    queue.run(QueueControl::play).await;

    assert_ne!(
        queue.track(target_id).map(|entry| entry.status),
        Some(TrackStatus::Cancelled),
        "play() cancelled the pending selection of the loading target",
    );

    head_init.release();
    target_init.release();
    let target_current = wait_for_queue_state(
        &queue,
        consts::LOAD_DEADLINE,
        |queue| queue.current().map(|entry| entry.id) == Some(target_id),
        |event| {
            matches!(
                event,
                QueueEvent::CurrentTrackChanged { id: Some(id) } if *id == target_id
            )
        },
    )
    .await;
    assert!(
        target_current,
        "target never became current (current={:?}, head={head_id:?})",
        queue.current().map(|entry| entry.id),
    );

    tick_handle.stop().await;
    queue.close().await;
}

/// Drain any backlog already buffered on `rx` so the completion-race watch
/// observes only events that follow the selects under test.
#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
fn drain_event_backlog(rx: &mut EventReceiver<TestEvent>) {
    use kithara::platform::tokio::sync::broadcast::error::TryRecvError;
    loop {
        hang_tick!("draining the queue event backlog".to_owned());
        match rx.try_recv().map(|env| env.event) {
            Ok(_) | Err(TryRecvError::Lagged(_)) => {
                hang_reset!();
            }
            Err(_) => break,
        }
    }
}

#[cfg(feature = "flash")]
#[kithara::test(tokio, timeout(Duration::from_secs(10)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn an_idle_queue_event_wait_uses_virtual_time() {
    let bus = EventBus::new(16);
    let mut events = bus.subscribe::<TestEvent>();
    let budget = Duration::from_secs(5);
    let virtual_start = time::Instant::now();
    let wall_start = time::WallInstant::now();
    let event = next_queue_event(&mut events, budget, |_| true).await;
    let wall_elapsed = wall_start.elapsed();
    assert!(event.is_none());
    assert!(virtual_start.elapsed() >= budget);
    assert!(
        wall_elapsed < Duration::from_secs(1),
        "an idle event bus pinned virtual time for {wall_elapsed:?}",
    );
    drop(bus);
}

#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn observe_completion_order(
    rx: &mut EventReceiver<TestEvent>,
    snapshot: Option<TrackId>,
    fast: TrackId,
    slow: TrackId,
    arrival: Duration,
    watch: Duration,
) -> Result<(), String> {
    let start = time::Instant::now();
    let mut history = Vec::new();
    let mut fast_at = None;
    loop {
        let remaining = fast_at.map_or_else(
            || arrival.saturating_sub(start.elapsed()),
            |at: time::Instant| watch.saturating_sub(at.elapsed()),
        );
        hang_tick!(format!("completion-race history={history:?}"));
        if remaining.is_zero() {
            break;
        }
        let Some(QueueEvent::CurrentTrackChanged { id: current }) =
            next_queue_event(rx, remaining, |event| {
                matches!(event, QueueEvent::CurrentTrackChanged { .. })
            })
            .await
        else {
            break;
        };
        hang_reset!();
        if current != history.last().copied().flatten() {
            history.push(current);
        }
        if current == Some(fast) && fast_at.is_none() {
            fast_at = Some(time::Instant::now());
        }
        if fast_at.is_some() && current == Some(slow) {
            return Err(format!(
                "slow became current after fast at {} ms (snapshot={snapshot:?}, history={history:?})",
                start.elapsed().as_millis(),
            ));
        }
    }
    if fast_at.is_none() {
        return Err(format!(
            "fast was not observed within {} ms (snapshot={snapshot:?}, history={history:?})",
            start.elapsed().as_millis(),
        ));
    }
    Ok(())
}

#[kithara::test(tokio, timeout(Duration::from_secs(5)))]
#[case::ordered_backlog(&[0, 1], Duration::ZERO, None; cfg(not(android)))]
#[case::late_slow(&[0, 1, 0], Duration::ZERO, Some("slow became current after fast"); cfg(not(android)))]
#[case::missing_fast(&[0], Duration::ZERO, Some("fast was not observed"); cfg(not(android)))]
#[case::no_events(&[], Duration::ZERO, Some("fast was not observed"); cfg(not(android)))]
#[case::fast_after_the_race_window(
    &[1],
    consts::RACE_OBSERVE + consts::RACE_GAP,
    None
; cfg(not(android)))]
#[case::late_fast_then_slow(
    &[1, 0],
    consts::RACE_OBSERVE + consts::RACE_GAP,
    Some("slow became current after fast")
; cfg(not(android)))]
#[case::android_ordered_backlog(platform = android, &[0, 1], Duration::ZERO, None)]
#[case::android_late_slow(platform = android, &[0, 1, 0], Duration::ZERO, Some("slow became current after fast"))]
#[case::android_missing_fast(platform = android, &[0], Duration::ZERO, Some("fast was not observed"))]
#[case::android_no_events(platform = android, &[], Duration::ZERO, Some("fast was not observed"))]
#[case::android_fast_after_the_race_window(platform = android,
    &[1],
    consts::RACE_OBSERVE + consts::RACE_GAP,
    None
)]
#[case::android_late_fast_then_slow(platform = android,
    &[1, 0],
    consts::RACE_OBSERVE + consts::RACE_GAP,
    Some("slow became current after fast")
)]
async fn completion_observer_keeps_current_changes_in_bus_order(
    #[case] changes: &[u64],
    #[case] delay: Duration,
    #[case] expected_error: Option<&str>,
) {
    let bus = EventBus::new(16);
    let mut events = bus.subscribe::<TestEvent>();
    let publish = async move {
        sleep(delay).await;
        for &id in changes {
            bus.publish(TestEvent::Queue(QueueEvent::CurrentTrackChanged {
                id: Some(TrackId(id)),
            }));
        }
        drop(bus);
    };
    let (result, ()) = kithara::platform::tokio::join!(
        observe_completion_order(
            &mut events,
            Some(TrackId(1)),
            TrackId(1),
            TrackId(0),
            consts::OBSERVE_DEADLINE,
            consts::RACE_OBSERVE,
        ),
        publish,
    );
    match expected_error {
        Some(expected) => assert!(
            result
                .as_ref()
                .is_err_and(|error| error.starts_with(expected)),
            "expected {expected:?}, got {result:?}",
        ),
        None => assert_eq!(result, Ok(())),
    }
}

/// Concurrent completion-vs-select race (the `select_apply` regression gate).
/// Both fixtures load near-simultaneously (construction is undelayed), so a
/// short window after `select(slow)` lands `slow`'s loader completion right
/// around `select(fast)`. The completion reads+consumes `pending_select` then
/// runs `select_item`; the superseding `select(fast)` runs concurrently. The
/// queue pauses at the end of an item, so a track can become `current` only
/// via `select` or a loader completion — never via end-of-`fast`
/// auto-advance — which isolates a genuine barge-in (slow stomping the
/// already-current fast) from the legitimate next-in-queue auto-advance.
///
/// A barge-in is `slow` becoming current *after* `fast` already became current.
/// `slow` becoming current *before* `fast` is the legitimate superseded-then-
/// switched ordering and is not a barge-in.
///
/// Pre-`select_apply`-lock this barged in (~5/8 runs measured: slow's
/// `select_item` landed after `select(fast)` committed fast, stomping it at
/// ~tens of ms). With the lock the apply and the select are mutually
/// exclusive, so it must not.
// The absence watch (slow must not stomp the already-current fast) follows
// `CurrentTrackChanged` on the bus rather than polling a virtual clock, so each
// step blocks on a real current-track change. `OBSERVE_DEADLINE` bounds fast's
// arrival (load + select) as a stall cap; `RACE_OBSERVE` then bounds the
// barge-in watch after `fast` becomes current. The one remaining timer is
// `RACE_GAP` between `select(slow)` and `select(fast)`: it is a deliberate race-WIDENING delay (it must land
// `select(fast)` mid-flight, around slow's loader-completion `select_item`), not
// a wait for a settled state — synchronising on slow reaching `Loaded` would
// order the completion before the select and dissolve the contended window this
// gate exists to probe. It therefore has no state-wait equivalent and is left
// as a timer on purpose.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(120)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn concurrent_completion_race_does_not_barge_in(
    #[future(awt)] race_tracks: (TestServerHelper, CreatedHls, CreatedHls),
) {
    let (_helper, fast, slow) = race_tracks;
    let fast_url = fast.master_url();
    let slow_url = slow.master_url();

    let mut failures: Vec<String> = Vec::new();

    for iter in 0..consts::STRESS_ITERATIONS {
        hang_tick!(format!("completion-race iteration {iter}"));
        let temp = temp_dir();
        let (queue, downloader, store) = build_queue(&temp).await;
        // The queue pauses where `fast` ends, so `slow` can only become
        // current via the loader-completion race we are probing.
        queue
            .run(|q| q.set_action_at_item_end(ActionAtItemEnd::Pause))
            .await;

        let slow_id = queue
            .run({
                let source = TrackSource::Config(Box::new(mk_cfg(&slow_url, &downloader, &store)));
                move |q| q.append(source)
            })
            .await
            .unwrap_or_else(|error| panic!("[iter {iter}] append slow: {error}"));

        let fast_id = queue
            .run({
                let source = TrackSource::Config(Box::new(mk_cfg(&fast_url, &downloader, &store)));
                move |q| q.append(source)
            })
            .await
            .unwrap_or_else(|error| panic!("[iter {iter}] append fast: {error}"));
        let mut rx = queue.subscribe();
        drain_event_backlog(&mut rx);

        // select(slow), then a short delay so slow's loader completion fires
        // around select(fast) — the contended window.
        queue
            .run(move |q| q.select(slow_id, Transition::None))
            .await
            .unwrap_or_else(|e| panic!("[iter {iter}] select slow: {e}"));
        sleep(consts::RACE_GAP).await;
        queue
            .run(move |q| q.select(fast_id, Transition::None))
            .await
            .unwrap_or_else(|e| panic!("[iter {iter}] select fast: {e}"));

        let snapshot = queue.current().map(|entry| entry.id);
        if let Err(error) = observe_completion_order(
            &mut rx,
            snapshot,
            fast_id,
            slow_id,
            consts::OBSERVE_DEADLINE,
            consts::RACE_OBSERVE,
        )
        .await
        {
            failures.push(format!(
                "[iter {iter}] {error}; current={:?}, fast_status={:?}, slow_status={:?}, playing={}",
                queue.current().map(|entry| (entry.id, entry.status)),
                queue.track(fast_id).map(|entry| entry.status),
                queue.track(slow_id).map(|entry| entry.status),
                queue.is_playing(),
            ));
        }
        queue.close().await;
        hang_reset!();
    }

    assert!(
        failures.is_empty(),
        "concurrent completion race: {n}/{iters} iteration(s) violated selection event ordering:\n{}",
        failures.join("\n"),
        n = failures.len(),
        iters = consts::STRESS_ITERATIONS,
    );
}

#[kithara::fixture]
async fn race_tracks() -> (TestServerHelper, CreatedHls, CreatedHls) {
    let helper = TestServerHelper::new().await;
    let fast = build_hls(
        &helper,
        consts::FAST_SEGMENT_COUNT,
        consts::FAST_SEGMENT_DURATION_S,
    )
    .await;
    let slow = build_hls(
        &helper,
        consts::SLOW_SEGMENT_COUNT,
        consts::SLOW_SEGMENT_DURATION_S,
    )
    .await;
    (helper, fast, slow)
}
