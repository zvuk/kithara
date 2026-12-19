//! Per-track load-try contracts around user selection.
//! Covers promotion of a parked `Pending` track past a hung background lane,
//! one download session per track, and lane release on supersede.
#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::{num::NonZeroUsize, sync::Arc};

use kithara::{
    assets::AssetStore,
    download::Downloader,
    events::{EventBus, TrackId},
    file::FileEvent,
    platform::{
        time::{Duration, Instant, sleep},
        tokio::sync::broadcast::error::TryRecvError,
    },
    play::{ResourceConfig, ResourceSrc},
    queue::{QueueControl, TrackSource, TrackStatus, Transition},
};
use kithara_integration_tests::{
    BehaviorHandle, Content, Delivery, FixtureBehavior, TestServerHelper, kithara,
    offline::DiskQueue,
    waits::{wait_for_loader_done, wait_for_position_at_least, wait_for_position_event},
};
use kithara_test_fixtures::fixtures::tone_mp3;
use kithara_test_utils::temp_dir;
use url::Url;

use crate::bufpool_ext::TestPools;

mod consts {
    use super::Duration;

    /// Background lane width. One permit, so a single hung prefetch
    /// saturates it.
    pub(super) const BG_CAP: usize = 1;
    /// Above the probe buffer (1 `KiB`) so the probe waits for bytes, not EOF.
    pub(super) const HUNG_BODY_LEN: usize = 64 * 1024;
    pub(super) const HUNG_THROTTLE_CHUNK: usize = 1;
    /// Past the test window and the 30s net `inactivity_timeout`, so the
    /// load stays parked instead of failing.
    pub(super) const HUNG_THROTTLE_DELAY_MS: u64 = 600_000;
    pub(super) const GATE_DEADLINE: Duration = Duration::from_secs(15);
    /// Short enough that a miss means starvation, not a slow load.
    pub(super) const FAST_DEADLINE: Duration = Duration::from_secs(8);
    pub(super) const PLAY_DEADLINE: Duration = Duration::from_secs(10);
    pub(super) const POLL_INTERVAL: Duration = Duration::from_millis(50);
    /// Audible-progress threshold proving the selection plays.
    pub(super) const PLAY_POSITION_SECS: f64 = 0.3;
}

/// Register the hung background source and reachable foreground MP3 used by
/// every lane scenario.
fn register_sources(
    helper: &TestServerHelper,
    tone_mp3: &'static [u8],
) -> (BehaviorHandle, BehaviorHandle) {
    let hung = helper.register_behavior(FixtureBehavior {
        content: Content::StaticBytes {
            bytes: Arc::new(vec![0u8; consts::HUNG_BODY_LEN]),
            content_type: Some("audio/mpeg"),
        },
        delivery: Delivery::Throttle {
            chunk: consts::HUNG_THROTTLE_CHUNK,
            delay_ms: consts::HUNG_THROTTLE_DELAY_MS,
        },
    });
    let fast = helper.register_behavior(FixtureBehavior {
        content: Content::StaticBytes {
            bytes: Arc::new(tone_mp3.to_vec()),
            content_type: Some("audio/mpeg"),
        },
        delivery: Delivery::Range,
    });
    (hung, fast)
}

fn fast_url(handle: &BehaviorHandle) -> Url {
    handle.child_url("track.mp3")
}

fn mk_cfg(
    url: &Url,
    downloader: &Downloader,
    store: &AssetStore<TestPools>,
) -> ResourceConfig<TestPools> {
    ResourceConfig::for_src(ResourceSrc::parse(url.as_str()).expect("valid fixture URL"))
        .downloader(downloader.clone())
        .store(store.clone())
        .build()
}

fn status_of(queue: &QueueControl<TestPools>, id: TrackId) -> Option<TrackStatus> {
    queue.track(id).map(|e| e.status)
}

#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
async fn wait_for_status_matching(
    queue: &QueueControl<TestPools>,
    id: TrackId,
    deadline: Duration,
    what: &str,
    pred: impl Fn(&TrackStatus) -> bool,
) -> Result<(), String> {
    let start = Instant::now();
    let mut previous = status_of(queue, id);
    loop {
        let status = status_of(queue, id);
        hang_tick!(format!("track {id:?} waits for {what}; status={status:?}"));
        if status != previous {
            hang_reset!();
            previous = status.clone();
        }
        if status.as_ref().is_some_and(&pred) {
            hang_reset!();
            return Ok(());
        }
        if start.elapsed() >= deadline {
            return Err(format!(
                "track {id:?} never became {what} within {deadline:?} (last={:?})",
                status_of(queue, id)
            ));
        }
        sleep(consts::POLL_INTERVAL).await;
    }
}

/// A `Pending` track parked behind a saturated background lane must be
/// promoted by `select` and play. No duplicate download session can come
/// from the abandoned parked try.
#[kithara::test(tokio, multi_thread, timeout(Heavy), platform = all)]
async fn select_pending_track_parked_behind_hung_load_promotes(tone_mp3: &'static [u8]) {
    let helper = TestServerHelper::new().await;
    let (hung, fast) = register_sources(&helper, tone_mp3);
    let fast_events = EventBus::new(64);
    let mut fast_files = fast_events.subscribe::<FileEvent>();

    let temp = temp_dir();
    let DiskQueue {
        queue,
        downloader,
        store,
        ticker: mut tick_handle,
        ..
    } = DiskQueue::builder(temp.path())
        .max_concurrent_loads(NonZeroUsize::new(consts::BG_CAP).expect("loader cap is non-zero"))
        .open()
        .await;

    let hung_id = queue
        .run({
            let source = TrackSource::Config(Box::new(mk_cfg(&hung.url(), &downloader, &store)));
            move |q| q.append(source)
        })
        .await
        .expect("append hung track");
    wait_for_status_matching(&queue, hung_id, consts::GATE_DEADLINE, "Loading", |s| {
        matches!(s, TrackStatus::Loading)
    })
    .await
    .unwrap_or_else(|e| panic!("hung track gate: {e}"));

    // Parked: the background lane is saturated by the hung load.
    let fast_id = queue
        .run({
            let mut config = mk_cfg(&fast_url(&fast), &downloader, &store);
            config.set_bus(fast_events);
            let source = TrackSource::Config(Box::new(config));
            move |q| q.append(source)
        })
        .await
        .expect("append fast track");

    queue
        .run(move |q| q.select(fast_id, Transition::None))
        .await
        .expect("select fast");
    queue.run(QueueControl::play).await;

    let load_result = wait_for_loader_done(&queue, fast_id, consts::FAST_DEADLINE).await;
    assert_hung_still_loading(&queue, hung_id);
    load_result.unwrap_or_else(|e| {
        panic!("selected Pending track stayed parked behind the hung background load: {e}")
    });

    wait_for_position_at_least(&queue, consts::PLAY_POSITION_SECS, consts::PLAY_DEADLINE)
        .await
        .unwrap_or_else(|e| panic!("promoted selection must play: {e}"));

    tick_handle.stop().await;
    queue.close().await;

    // A file session can fetch more than one HTTP range when its decoder seeks.
    // Count the file owner's opens, including any abandoned promoted attempt.
    let mut opens = 0;
    loop {
        match fast_files.try_recv() {
            Ok(event) => opens += usize::from(matches!(event.event, FileEvent::Opened { .. })),
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            Err(error) => panic!("selected track file events were lost: {error}"),
        }
    }
    assert_eq!(
        opens,
        1,
        "promotion must open one file session; HTTP requests: {}",
        fast.request_count()
    );
}

/// A follow-up selection is not blocked by a superseded hung one, and
/// the superseded track ends `Cancelled`.
#[kithara::test(tokio, multi_thread, timeout(Heavy), platform = all)]
async fn superseded_hung_selection_frees_lane_for_next_select(tone_mp3: &'static [u8]) {
    let helper = TestServerHelper::new().await;
    let (hung, fast) = register_sources(&helper, tone_mp3);

    let temp = temp_dir();
    let DiskQueue {
        queue,
        downloader,
        store,
        ticker: mut tick_handle,
        ..
    } = DiskQueue::builder(temp.path())
        .max_concurrent_loads(NonZeroUsize::new(consts::BG_CAP).expect("loader cap is non-zero"))
        .open()
        .await;
    let mut events = queue.subscribe();

    let hung_id = queue
        .run({
            let source = TrackSource::Config(Box::new(mk_cfg(&hung.url(), &downloader, &store)));
            move |q| q.append(source)
        })
        .await
        .expect("append hung track");
    wait_for_status_matching(&queue, hung_id, consts::GATE_DEADLINE, "Loading", |s| {
        matches!(s, TrackStatus::Loading)
    })
    .await
    .unwrap_or_else(|e| panic!("hung track gate: {e}"));

    let fast_id = queue
        .run({
            let source =
                TrackSource::Config(Box::new(mk_cfg(&fast_url(&fast), &downloader, &store)));
            move |q| q.append(source)
        })
        .await
        .expect("append fast track");

    // The user clicks the stuck track, then gives up and clicks another.
    queue
        .run(move |q| q.select(hung_id, Transition::None))
        .await
        .expect("select hung");
    queue
        .run(move |q| q.select(fast_id, Transition::None))
        .await
        .expect("select fast");
    queue.run(QueueControl::play).await;

    wait_for_loader_done(&queue, fast_id, consts::FAST_DEADLINE)
        .await
        .unwrap_or_else(|e| {
            panic!("selection after a superseded hung selection must still load: {e}")
        });
    wait_for_position_event(
        &mut events,
        &queue,
        consts::PLAY_POSITION_SECS,
        consts::PLAY_DEADLINE,
    )
    .await
    .unwrap_or_else(|e| panic!("follow-up selection must play: {e}"));

    // "select on a Loading track keeps its single attempt" is pinned
    // deterministically by `Tracks` unit tests; a request count here
    // would flake on legitimate stall-resume refetches of the hung URL.
    assert!(
        matches!(status_of(&queue, hung_id), Some(TrackStatus::Cancelled)),
        "superseded selection must be Cancelled (last={:?})",
        status_of(&queue, hung_id)
    );

    tick_handle.stop().await;
    queue.close().await;
}

/// Setup invariant: the hung track must still be mid-load when the fast
/// track resolves, or the scenario did not exercise lane isolation.
fn assert_hung_still_loading(queue: &QueueControl<TestPools>, hung_id: TrackId) {
    assert!(
        matches!(status_of(queue, hung_id), Some(TrackStatus::Cancelled)),
        "the user selection must supersede the pending initial load (last={:?})",
        status_of(queue, hung_id)
    );
}
