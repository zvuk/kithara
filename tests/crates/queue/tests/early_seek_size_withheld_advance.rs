#![cfg(not(target_arch = "wasm32"))]

//! Deterministic repro for the production "immediate-seek → silent
//! auto-advance" bug: start an HLS track and seek into a non-final segment
//! that is not yet fully known/delivered (the genuinely-immediate-seek
//! condition), before the next playlist track is ever requested. The queue
//! must NOT advance to the next track, and no terminal
//! (`ItemDidPlayToEnd` / `ItemDidFail`) may fire for the seeked track while it
//! is mid-seek into an in-range region.
//!
//! Determinism: no `sleep`, no real-time pacing. The
//! A packaged-ladder withhold gate controls the seek-target segment's
//! **body** (GET parked); segment-aware fMP4 deliberately does not use startup
//! HEAD size probes. The audio graph is pulled one block at a time via the
//! product offline Host and the queue is ticked synchronously between
//! blocks.
//! Auto-advance is observed as a `Queue::current_index()` change against a
//! multi-track queue.
use std::num::NonZeroU32;

use kithara::{
    abr::AbrMode,
    assets::{AssetStore, StorageBackend},
    decode::DecoderBackend,
    download::{Downloader, DownloaderConfig},
    host::{HostConfig, HostSettings},
    net::NetOptions,
    platform::{CancelToken, time::Duration},
    play::{PlayWorker, PlayWorkerConfig, PlayerEvent, ResourceConfig, ResourcePrep, ResourceSrc},
    queue::{Queue, QueueConfig, QueueControl, TrackSource, Transition},
};
use kithara_integration_tests::{
    CreatedHls, SegmentGateHandle, TestServerHelper, event::TestEvent, hls_server::packaged_ladder,
    kithara, offline::OfflineHostHarness, waits::wait_for_loader_done_event,
};
use kithara_test_utils::TestTempDir;

use crate::bufpool_ext::{Pools, TestPools, pools};

const SAMPLE_RATE: u32 = 44_100;
const BLOCK_FRAMES: usize = 512;

/// Packaged plain fixture: 3 variants × 3 segments × 4s = 12s.
const GATED_VARIANT: usize = 0;
/// Middle (non-final) segment, time region [4s, 8s).
const GATED_SEGMENT: usize = 1;
/// Seek target inside the gated segment's time region.
const SEEK_TARGET_SECS: f64 = 5.5;

/// Blocks rendered before the seek so segment 0 starts producing PCM and the
/// track is genuinely "playing" when the seek arrives (~0.46s at 512 frames).
const WARMUP_BLOCKS: usize = 40;
/// Blocks rendered while observing the post-seek outcome. Each block is pulled
/// synchronously (no sleep). A buggy run flips `current_index` within a few
/// blocks; a healthy run holds on track 0 (or stalls — the 1s hang budget
/// catches a stall first).
///
/// MUST stay strictly below the genuine post-seek remainder. The packaged
/// track is 537600 frames (12.19s); seeking to 5.5s leaves ~576 blocks of
/// real audio. In the body-open mode the gated segment is still delivered and
/// a producer that keeps pace can legitimately reach the track's genuine end.
/// That correct `ItemDidPlayToEnd` + advance must not be misread as the
/// premature-terminal cascade. 500 blocks (5.8s, max position 11.3s) keeps the
/// genuine end unreachable in-window under any scheduling while still being
/// orders of magnitude above the few blocks a premature byte-EOF needs to
/// surface.
const OBSERVE_BLOCKS: usize = 500;

#[derive(Clone, Copy, Debug)]
struct GateMode {
    withhold_head: bool,
    withhold_body: bool,
}

struct Harness {
    prep: ResourcePrep<TestPools>,
    worker: PlayWorker<TestPools>,
    host: OfflineHostHarness<TestPools>,
}

impl Harness {
    async fn new(pools: Pools) -> Self {
        let session = HostConfig::offline(pools.clone())
            .settings(
                HostSettings::builder()
                    .sample_rate(
                        NonZeroU32::new(SAMPLE_RATE).expect("sample rate must be non-zero"),
                    )
                    .build(),
            )
            .build();
        let host = OfflineHostHarness::new(session)
            .await
            .expect("create product offline Host");
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
        let prep = ResourcePrep::builder().worker(worker.clone()).build();
        Self { prep, worker, host }
    }

    async fn render(&self, frames: usize) -> Vec<f32> {
        self.host.render(frames).await
    }

    /// Issues a queue control call from the host owner thread, as the app would.
    async fn run<R>(
        &self,
        queue: &QueueControl<TestPools>,
        f: impl FnOnce(&QueueControl<TestPools>) -> R + Send + 'static,
    ) -> R
    where
        R: Send + 'static,
    {
        let queue = queue.clone();
        self.host.run(move || f(&queue)).await
    }

    async fn close(self) {
        let Self { prep, worker, host } = self;
        drop(prep);
        drop(worker);
        host.close().await;
    }
}

fn build_hls_source(
    master: &url::Url,
    downloader: &Downloader,
    store: &AssetStore<TestPools>,
) -> TrackSource<TestPools> {
    let cfg: ResourceConfig<TestPools> =
        ResourceConfig::for_src(ResourceSrc::parse(master.as_str()).expect("valid master URL"))
            .downloader(downloader.clone())
            .store(store.clone())
            .decoder(
                kithara::audio::AudioDecoderConfig::builder()
                    .backend(DecoderBackend::default())
                    .build(),
            )
            .initial_abr_mode(AbrMode::manual(GATED_VARIANT))
            .build();
    TrackSource::Config(Box::new(cfg))
}

/// What the queue did during the post-seek observation window.
#[derive(Debug)]
enum Outcome {
    HeldOnTrack,
    AutoAdvanced { new_index: usize, trigger: Trigger },
}

#[derive(Debug, Clone, Copy)]
enum Trigger {
    DidPlayToEnd,
    DidFail,
    NoTerminal,
}

// NOTE: the body-withheld / size-known case (seek into a sized-but-undelivered
// segment) is intentionally NOT covered here. It exercises a *separate*,
// load-sensitive audio-worker seek-anchor stall (`apply_seek_from_timeline ->
// seek_time_anchor`) — a distinct root from the byte-EOF under-count this file
// pins — and is owned by the seek-stall workstream. Mixing it in would make
// this otherwise-deterministic guard flaky.

/// Size withheld: the seek lands while only placeholder geometry is
/// available. Body withheld too: it lands on an undelivered segment, the
/// closest model of the genuinely-immediate user seek.
#[kithara::test(
    tokio,
    multi_thread,
    serial,
    timeout(Duration::from_secs(60)),
    hang_timeout_secs(1),
    tracing("kithara_hls=debug,kithara_stream=debug,kithara_audio=debug,kithara_queue=debug")
)]
#[case::size_withheld(GateMode { withhold_head: true, withhold_body: false }; cfg(not(android)))]
#[case::size_and_body_withheld(GateMode { withhold_head: true, withhold_body: true }; cfg(not(android)))]
#[case::android_size_withheld(platform = android, GateMode { withhold_head: true, withhold_body: false })]
#[case::android_size_and_body_withheld(platform = android, GateMode { withhold_head: true, withhold_body: true })]
async fn immediate_seek(
    #[future(awt)] gated_source: (CreatedHls, SegmentGateHandle),
    #[case] mode: GateMode,
) {
    run_case(gated_source, mode).await;
}

#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn warm_up(
    harness: &Harness,
    queue: &QueueControl<TestPools>,
    gate: &SegmentGateHandle,
    mode: GateMode,
) {
    for _ in 0..WARMUP_BLOCKS {
        hang_tick!(format!("warm-up waits for offline block, mode={mode:?}"));
        let _ = harness.run(queue, QueueControl::tick).await;
        let _ = harness.render(BLOCK_FRAMES).await;
        hang_reset!();
    }
    assert_eq!(
        gate.head_requested(),
        0,
        "segment-aware fMP4 must not HEAD-probe the gated segment at startup \
         (mode={mode:?})"
    );
}

#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn run_case(gated_source: (CreatedHls, SegmentGateHandle), mode: GateMode) {
    let (hls, gate) = gated_source;
    // A registered gate parks the body by default. Apply the requested mode.
    if mode.withhold_head {
        gate.withhold_head();
    }
    if !mode.withhold_body {
        gate.release();
    }

    let master = hls.master_url();
    let temp = TestTempDir::new();
    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: temp.path().to_path_buf(),
        })
        .build();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(TestServerHelper::shared_client(
            NetOptions::default(),
            CancelToken::never(),
        ))
        .runtime(kithara::platform::tokio::runtime::Handle::current())
        .build(),
    );

    let harness = Harness::new(pools).await;

    // Track 0 = the gated HLS track. Track 1 = a second HLS track so a forward
    // auto-advance has somewhere to land (observable as current_index 0 -> 1).
    let target = build_hls_source(&master, &downloader, &store);
    let target_src = kithara::platform::sync::Arc::from(master.as_str());
    let next = build_hls_source(&master, &downloader, &store);
    let queue = harness
        .host
        .insert_control(Queue::new(
            QueueConfig::builder()
                .prep(harness.prep.clone())
                .settings(
                    kithara::queue::QueueSettings::builder()
                        .crossfade(kithara::play::CrossfadeSettings {
                            duration: 0.0,
                            ..kithara::play::CrossfadeSettings::default()
                        })
                        .build(),
                )
                .build(),
        ))
        .await
        .expect("insert queue into product offline Host");
    let mut rx = queue.subscribe();
    let mut queue_events = queue.subscribe::<TestEvent>();
    let id0 = harness
        .run(&queue, move |q| q.append(target))
        .await
        .expect("append gated HLS track");
    wait_for_loader_done_event(&mut queue_events, &queue, id0, Duration::from_secs(20))
        .await
        .expect("first track must load through Queue loader");
    let _id1 = harness
        .run(&queue, move |q| q.append(next))
        .await
        .expect("append successor HLS track");
    wait_for_loader_done_event(&mut queue_events, &queue, _id1, Duration::from_secs(20))
        .await
        .expect("successor track must load through Queue loader");

    harness
        .run(&queue, move |q| q.select(id0, Transition::None))
        .await
        .expect("select track 0");
    harness.run(&queue, QueueControl::play).await;
    assert_eq!(queue.current_index(), None, "Start has not rendered yet");

    // Warm up: render some blocks so segment 0 decodes and the track is
    // genuinely playing before the seek arrives.
    warm_up(&harness, &queue, &gate, mode).await;
    assert_eq!(queue.current_index(), Some(0), "starts on track 0");
    assert_eq!(queue.current().map(|entry| entry.id), Some(id0));
    assert!(
        queue.is_playing(),
        "native Start must apply before the seek"
    );

    // The user taps the slider immediately: seek into the gated segment's time
    // region while exact size is unavailable and the body may still be withheld.
    harness
        .run(&queue, |q| q.seek(SEEK_TARGET_SECS))
        .await
        .expect("seek accepted by player");

    let mut trigger = Trigger::NoTerminal;
    let mut outcome = Outcome::HeldOnTrack;
    for _ in 0..OBSERVE_BLOCKS {
        hang_tick!(format!("withheld seek awaits offline block, mode={mode:?}"));
        let _ = harness.run(&queue, QueueControl::tick).await;
        let _ = harness.render(BLOCK_FRAMES).await;
        hang_reset!();
        while let Ok(ev) = rx.try_recv().map(|env| env.event) {
            hang_tick!("withheld seek drains terminal events".to_owned());
            if let TestEvent::Player(pe) = ev {
                match pe {
                    PlayerEvent::ItemDidFail { ref item, .. } if item.track().src == target_src => {
                        trigger = Trigger::DidFail;
                    }
                    PlayerEvent::ItemDidPlayToEnd { ref item }
                        if item.track().src == target_src =>
                    {
                        trigger = Trigger::DidPlayToEnd;
                    }
                    PlayerEvent::ItemDidFail { .. }
                    | PlayerEvent::ItemDidPlayToEnd { .. }
                    | PlayerEvent::StatusChanged { .. }
                    | PlayerEvent::TimeControlStatusChanged { .. }
                    | PlayerEvent::RateChanged { .. }
                    | PlayerEvent::PlaybackStarted { .. }
                    | PlayerEvent::VolumeChanged { .. }
                    | PlayerEvent::MuteChanged { .. }
                    | PlayerEvent::CurrentItemChanged { .. }
                    | PlayerEvent::PrerollCompleted { .. } => {}
                }
            }
            hang_reset!();
        }
        let idx = queue.current_index();
        if idx != Some(0) {
            outcome = Outcome::AutoAdvanced {
                new_index: idx.unwrap_or(usize::MAX),
                trigger,
            };
            break;
        }
    }

    // Release gates so a healthy pipeline can resume (after observation, so a
    // bug — if present — is already captured).
    gate.release_head();
    gate.release();

    match outcome {
        Outcome::HeldOnTrack => {
            assert_eq!(
                queue.current_index(),
                Some(0),
                "queue must stay on track 0 while the seek target segment is \
                 placeholder-sized/undelivered (mode={mode:?})"
            );
            // (Post-release behaviour — eventually advancing at the track's
            // genuine end once needed segments are delivered — is correct and
            // intentionally NOT asserted here: this guard pins the
            // *in-withheld-window* contract only.)
        }
        Outcome::AutoAdvanced { new_index, trigger } => {
            harness
                .run(&queue, |queue| queue.clear().expect("the queue clears"))
                .await;
            drop(queue);
            drop(hls);
            panic!(
                "PRODUCTION CASCADE REPRODUCED (mode={mode:?}): an immediate seek to \
                 {SEEK_TARGET_SECS}s into a non-final segment that was not yet \
                 ready/delivered caused the queue to advance 0 -> {new_index} (triggered by \
                 {trigger:?}). The user never asked for a track switch. The audio source \
                 minted a premature terminal for an in-range segment instead of holding \
                 Pending."
            );
        }
    }

    harness
        .run(&queue, |queue| queue.clear().expect("the queue clears"))
        .await;
    drop(queue);
    drop(hls);
    harness.close().await;
}

#[kithara::fixture]
async fn gated_source() -> (CreatedHls, SegmentGateHandle) {
    let helper = TestServerHelper::new().await;
    let hls = helper
        .create_hls(packaged_ladder())
        .await
        .expect("create packaged ladder");
    let gate = helper.register_segment_gate(hls.token(), GATED_VARIANT, GATED_SEGMENT);
    (hls, gate)
}
