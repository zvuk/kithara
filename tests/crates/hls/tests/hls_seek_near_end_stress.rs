#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::cell::Cell;

use kithara::{
    abr::AbrMode,
    audio::AudioEvent,
    decode::DecoderBackend,
    events::{EventReceiver, TrackId},
    platform::{
        time::{Duration, timeout},
        tokio::sync::broadcast::error::RecvError,
    },
    play::{ResourceConfig, ResourceSrc},
    queue::{QueueControl, QueueEvent, TrackSource, TrackStatus, Transition},
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper,
    event::TestEvent,
    kithara,
    offline::{DiskQueue, RenderPacing},
    waits::{wait_for_loader_done_event, wait_for_position_event},
};
use kithara_test_utils::{bufpool::TestPools, temp_dir};
use url::Url;

mod consts {
    use super::Duration;

    /// Number of fresh-player iterations. User reports the bug at
    /// roughly 1/19; 30 fresh runs gives >80 % catch probability if
    /// the production rate is comparable. Each iteration is capped by
    /// [`ITER_DEADLINE`], so a stalled one costs that much of the
    /// test's own timeout rather than the whole run.
    pub(super) const FRESH_ITERATIONS: u32 = 30;
    /// HLS fixture shape: 8 segments × 4 s = 32 s total. Big enough
    /// that "near end" is well past the warmup window and any byte-range
    /// cache the loader populated for early segments.
    pub(super) const SEGMENT_COUNT: usize = 8;
    pub(super) const SEGMENT_DURATION_S: f64 = 4.0;
    /// Distance from the natural end at which the seek targets land.
    /// Rotated across iterations so we hit boundary-aligned and
    /// mid-segment ends.
    pub(super) const NEAR_END_OFFSETS_S: [f64; 3] = [0.5, 1.5, 3.5];
    /// Each individual seek must land or fail within this budget.
    /// A hang is anything > this (the user reports >10 s freezes).
    pub(super) const SEEK_BUDGET: Duration = Duration::from_secs(6);
    /// Minimum post-seek position advance we require to declare a
    /// landed seek as "playing again".
    ///
    /// Decision log: the AAC decoder strips its algorithmic delay
    /// (`outputDelay`, ~40 ms for AAC-LC @ 44.1 kHz) at the head of the
    /// PCM stream — the visible track length is correspondingly
    /// shorter than the container duration. The closest seek offset
    /// in [`NEAR_END_OFFSETS_S`] is 0.5 s; with the strip eating
    /// ~0.04 s of that residual budget, the largest reliable post-seek
    /// advance for that offset is ~0.45 s. Using 0.4 leaves ~0.05 s of
    /// margin so the iter does not spuriously hang at the EOF.
    pub(super) const MIN_POST_SEEK_ADVANCE_S: f64 = 0.4;
    /// Time given to the player to consume some PCM after the seek
    /// before we sample position.
    pub(super) const POST_SEEK_RENDER_WALL: Duration = Duration::from_millis(1_500);
    /// Loader settle deadline. Measured settle is under 200 ms; the
    /// margin is wide because a loaded runner parks on real sockets
    /// while short timers keep the virtual clock moving. It stays under
    /// [`ITER_DEADLINE`] so a stalled load reports itself instead
    /// of being preempted by the backstop.
    pub(super) const LOAD_DEADLINE: Duration = Duration::from_secs(8);
    /// Warmup settle deadline, on the same footing as
    /// [`LOAD_DEADLINE`]: measured warmup is under 350 ms.
    pub(super) const WARMUP_DEADLINE: Duration = Duration::from_secs(8);
    /// Pre-seek warmup. Mirrors "just opened, briefly listened, then
    /// dragged the playhead". Short enough that the player is still
    /// inside segment 0 when seek fires — prod scenario from the user.
    pub(super) const PRE_SEEK_PLAY_S: f64 = 0.5;
    /// Backstop for the steps that own no budget of their own — queue
    /// construction, append and select. Every other step is bounded by
    /// the phase budgets above, all of which stay below this value so
    /// they fire first and name themselves. The attempt reports the
    /// phase it was in, because this deadline cannot know which wait it
    /// interrupted.
    pub(super) const ITER_DEADLINE: Duration = Duration::from_secs(10);
}

#[derive(Debug)]
enum IterOutcome {
    Ok,
    Hung {
        iter: u32,
        target: f64,
        pos_before: f64,
        pos_after: f64,
        budget_ms: u128,
    },
    Errored {
        iter: u32,
        target: f64,
        error: String,
    },
}

impl IterOutcome {
    /// An attempt that failed with no seek target to report.
    const fn errored_without_target(iter: u32, error: String) -> Self {
        Self::Errored {
            iter,
            target: f64::NAN,
            error,
        }
    }
}

/// Every per-phase budget must be reachable. The iteration deadline backstops
/// the steps that own no budget; a phase budget at or above it can never fire,
/// so the phase would be reported by the backstop, which does not know which
/// wait it interrupted.
#[kithara::test]
fn every_phase_budget_is_reachable_under_the_iteration_deadline() {
    for (name, budget) in [
        ("LOAD_DEADLINE", consts::LOAD_DEADLINE),
        ("WARMUP_DEADLINE", consts::WARMUP_DEADLINE),
        ("SEEK_BUDGET", consts::SEEK_BUDGET),
        ("POST_SEEK_RENDER_WALL", consts::POST_SEEK_RENDER_WALL),
    ] {
        assert!(
            budget < consts::ITER_DEADLINE,
            "{name} ({budget:?}) cannot fire under ITER_DEADLINE ({:?})",
            consts::ITER_DEADLINE,
        );
    }
}

/// The step an attempt is executing, published so the iteration backstop can
/// name the wait it interrupted instead of guessing one.
#[derive(Debug, Clone, Copy)]
enum AttemptPhase {
    Setup,
    Append,
    Select,
    Load,
    Warmup,
    Seek,
    PostSeek,
}

impl AttemptPhase {
    fn label(self) -> &'static str {
        match self {
            Self::Setup => "queue construction",
            Self::Append => "queue.append",
            Self::Select => "queue.select",
            Self::Load => "loader settle",
            Self::Warmup => "pre-seek warmup",
            Self::Seek => "seek landing",
            Self::PostSeek => "post-seek advance",
        }
    }
}

async fn build_hls(helper: &TestServerHelper, include_sidx: bool) -> Url {
    let builder = HlsFixtureBuilder::new()
        .variant_count(1)
        .segments_per_variant(consts::SEGMENT_COUNT)
        .segment_duration_secs(consts::SEGMENT_DURATION_S)
        .packaged_audio_aac_lc(44_100, 2)
        .include_sidx(include_sidx);
    helper
        .create_hls(builder)
        .await
        .expect("create HLS fixture")
        .master_url()
}

/// Run one fresh-player attempt: spin up Queue + Player, append the HLS
/// track, wait for loader, briefly play, seek to `target`, observe.
///
/// Returns `IterOutcome::Ok` if the seek landed within tolerance and
/// playback advanced afterwards; otherwise `Hung` or `Errored`.
async fn run_one_attempt(
    iter: u32,
    url: &Url,
    target_offset: f64,
    backend: DecoderBackend,
    phase: &Cell<AttemptPhase>,
) -> IterOutcome {
    let temp = temp_dir();
    phase.set(AttemptPhase::Setup);
    let DiskQueue {
        queue,
        downloader,
        store,
        ticker: mut tick_handle,
        ..
    } = DiskQueue::builder(temp.path())
        .pacing(RenderPacing::AudioClock)
        .open()
        .await;

    let outcome = async {
        let src = match ResourceSrc::parse(url.as_str()) {
            Ok(src) => src,
            Err(e) => {
                return IterOutcome::errored_without_target(
                    iter,
                    format!("ResourceSrc::parse failed: {e}"),
                );
            }
        };
        let builder = ResourceConfig::for_src(src);
        let cfg = builder
            .downloader(downloader.clone())
            .store(store)
            .initial_abr_mode(AbrMode::Auto(None))
            .decoder(
                kithara::audio::AudioDecoderConfig::builder()
                    .backend(backend)
                    .build(),
            )
            .build();
        phase.set(AttemptPhase::Append);
        let track_id = match queue
            .run(move |q| q.append(TrackSource::Config(Box::new(cfg))))
            .await
        {
            Ok(track_id) => track_id,
            Err(error) => {
                return IterOutcome::errored_without_target(
                    iter,
                    format!("queue.append failed: {error}"),
                );
            }
        };

        // Subscribe before the action that drives loading/playback so no
        // status or progress event can slip between `select` and the first
        // `recv`. The queue bus is the player bus (`Queue::new` clones
        // `player.bus()`), so audio sink-truth events arrive here too.
        let mut rx = queue.subscribe();

        phase.set(AttemptPhase::Select);
        if let Err(e) = queue
            .run(move |q| q.select(track_id, Transition::None))
            .await
        {
            return IterOutcome::errored_without_target(iter, format!("queue.select failed: {e}"));
        }
        queue.run(QueueControl::play).await;

        phase.set(AttemptPhase::Load);
        if let Err(e) =
            wait_for_loader_done_event(&mut rx, &queue, track_id, consts::LOAD_DEADLINE).await
        {
            return IterOutcome::errored_without_target(iter, format!("loader: {e}"));
        }

        phase.set(AttemptPhase::Warmup);
        if let Err(e) = wait_for_position_event(
            &mut rx,
            &queue,
            consts::PRE_SEEK_PLAY_S,
            consts::WARMUP_DEADLINE,
        )
        .await
        {
            return IterOutcome::errored_without_target(iter, format!("warmup: {e}"));
        }

        phase.set(AttemptPhase::Seek);
        let Some(duration) = queue.duration_seconds() else {
            return IterOutcome::errored_without_target(
                iter,
                "duration unknown after Loaded".into(),
            );
        };

        let target = (duration - target_offset).max(0.0);
        let pos_before = queue.position_seconds().unwrap_or(0.0);

        if let Err(e) = queue.run(move |q| q.seek(target)).await {
            return IterOutcome::Errored {
                iter,
                target,
                error: format!("queue.seek returned Err: {e}"),
            };
        }

        // Seek-landed: wait on the sink-truth events the worker emits after
        // applying the seek — `SeekComplete` (post-seek output committed) or a
        // `PlaybackProgress` whose position is within tolerance of `target` —
        // rather than polling the tick-cached position. A `Failed` transition is
        // the failure branch. The budget is a virtual hang ceiling under flash.
        match wait_for_seek_landed(&mut rx, &queue, track_id, target, consts::SEEK_BUDGET).await {
            SeekLanded::Landed => {}
            SeekLanded::Failed(err) => {
                return IterOutcome::Errored {
                    iter,
                    target,
                    error: err,
                };
            }
            SeekLanded::Timeout => {
                let pos_after = queue.position_seconds().unwrap_or(0.0);
                return IterOutcome::Hung {
                    iter,
                    target,
                    pos_before,
                    pos_after,
                    budget_ms: consts::SEEK_BUDGET.as_millis(),
                };
            }
        }

        // Post-seek "playing again": wait for real PCM-commit progress past the
        // seek target by `MIN_POST_SEEK_ADVANCE_S`, observed via
        // `PlaybackProgress`, rather than a fixed render wall.
        phase.set(AttemptPhase::PostSeek);
        match wait_for_post_seek_advance(
            &mut rx,
            &queue,
            track_id,
            target,
            consts::MIN_POST_SEEK_ADVANCE_S,
            consts::POST_SEEK_RENDER_WALL,
        )
        .await
        {
            PostSeekAdvance::Advanced => IterOutcome::Ok,
            PostSeekAdvance::Failed(err) => IterOutcome::Errored {
                iter,
                target,
                error: err,
            },
            PostSeekAdvance::Timeout(pos_after) => IterOutcome::Hung {
                iter,
                target,
                pos_before,
                pos_after,
                budget_ms: consts::POST_SEEK_RENDER_WALL.as_millis(),
            },
        }
    }
    .await;

    tick_handle.stop().await;
    queue.close().await;
    outcome
}

enum SeekLanded {
    Landed,
    Failed(String),
    Timeout,
}

/// Wait until the seek lands: a `SeekComplete` whose committed position is
/// within tolerance of `target`, or a `PlaybackProgress` position within
/// tolerance. `Failed` is surfaced; the budget caps the wait.
async fn wait_for_seek_landed(
    rx: &mut EventReceiver<TestEvent>,
    queue: &QueueControl<TestPools>,
    track_id: TrackId,
    target: f64,
    budget: Duration,
) -> SeekLanded {
    if let Some(entry) = queue.track(track_id)
        && let TrackStatus::Failed(err) = &entry.status
    {
        return SeekLanded::Failed(format!("track entered Failed: {err}"));
    }
    let landed = timeout(budget, async {
        loop {
            match rx.recv().await.map(|env| env.event) {
                Ok(TestEvent::Audio(AudioEvent::PlaybackProgress { position_ms, .. })) => {
                    if (Duration::from_millis(position_ms).as_secs_f64() - target).abs() < 1.0 {
                        return Ok(());
                    }
                }
                Ok(TestEvent::Audio(AudioEvent::SeekComplete { position, .. })) => {
                    if (position.as_secs_f64() - target).abs() < 1.0 {
                        return Ok(());
                    }
                }
                Ok(TestEvent::Queue(QueueEvent::TrackStatusChanged {
                    id,
                    status: TrackStatus::Failed(err),
                })) if id == track_id => {
                    return Err(format!("track entered Failed: {err}"));
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {
                    if let Some(entry) = queue.track(track_id)
                        && let TrackStatus::Failed(err) = &entry.status
                    {
                        return Err(format!("track entered Failed: {err}"));
                    }
                    if let Some(p) = queue.position_seconds()
                        && (p - target).abs() < 1.0
                    {
                        return Ok(());
                    }
                }
                Err(RecvError::Closed) => return Err("event stream closed".to_string()),
            }
        }
    })
    .await;
    match landed {
        Ok(Ok(())) => SeekLanded::Landed,
        Ok(Err(err)) => SeekLanded::Failed(err),
        Err(_) => SeekLanded::Timeout,
    }
}

enum PostSeekAdvance {
    Advanced,
    Failed(String),
    Timeout(f64),
}

/// Wait until playback advances at least `min_advance` seconds past
/// `target`, observed via `PlaybackProgress`. Proves "playing again after
/// seek" on real PCM-commit progress. `Failed` is surfaced; the budget caps
/// the wait and the timeout carries the last observed position.
async fn wait_for_post_seek_advance(
    rx: &mut EventReceiver<TestEvent>,
    queue: &QueueControl<TestPools>,
    track_id: TrackId,
    target: f64,
    min_advance: f64,
    budget: Duration,
) -> PostSeekAdvance {
    if let Some(entry) = queue.track(track_id)
        && let TrackStatus::Failed(err) = &entry.status
    {
        return PostSeekAdvance::Failed(format!("track entered Failed (post-seek): {err}"));
    }
    if let Some(p) = queue.position_seconds()
        && (p - target) >= min_advance
    {
        return PostSeekAdvance::Advanced;
    }
    let advanced = timeout(budget, async {
        loop {
            match rx.recv().await.map(|env| env.event) {
                Ok(TestEvent::Audio(AudioEvent::PlaybackProgress { position_ms, .. })) => {
                    let p = Duration::from_millis(position_ms).as_secs_f64();
                    if (p - target) >= min_advance {
                        return Ok(());
                    }
                }
                Ok(TestEvent::Queue(QueueEvent::TrackStatusChanged {
                    id,
                    status: TrackStatus::Failed(err),
                })) if id == track_id => {
                    return Err(format!("track entered Failed (post-seek): {err}"));
                }
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => {
                    if let Some(entry) = queue.track(track_id)
                        && let TrackStatus::Failed(err) = &entry.status
                    {
                        return Err(format!("track entered Failed (post-seek): {err}"));
                    }
                    if let Some(p) = queue.position_seconds()
                        && (p - target) >= min_advance
                    {
                        return Ok(());
                    }
                }
                Err(RecvError::Closed) => return Err("event stream closed".to_string()),
            }
        }
    })
    .await;
    match advanced {
        Ok(Ok(())) => PostSeekAdvance::Advanced,
        Ok(Err(err)) => PostSeekAdvance::Failed(err),
        Err(_) => PostSeekAdvance::Timeout(queue.position_seconds().unwrap_or(0.0)),
    }
}

#[kithara::test(tokio, multi_thread, timeout(Long))]
#[case::symphonia_no_sidx_00_09(platform = not(android), DecoderBackend::Symphonia, plain_hls().await, 0..10)]
#[case::symphonia_no_sidx_10_19(platform = not(android), DecoderBackend::Symphonia, plain_hls().await, 10..20)]
#[case::symphonia_no_sidx_20_29(platform = not(android), DecoderBackend::Symphonia, plain_hls().await, 20..30)]
#[case::symphonia_with_sidx_00_09(platform = not(android), DecoderBackend::Symphonia, sidx_hls().await, 0..10)]
#[case::symphonia_with_sidx_10_19(platform = not(android), DecoderBackend::Symphonia, sidx_hls().await, 10..20)]
#[case::symphonia_with_sidx_20_29(platform = not(android), DecoderBackend::Symphonia, sidx_hls().await, 20..30)]
#[case::apple_no_sidx_00_02(platform = apple, DecoderBackend::Apple, plain_hls().await, 0..3)]
#[case::apple_no_sidx_03_05(platform = apple, DecoderBackend::Apple, plain_hls().await, 3..6)]
#[case::apple_no_sidx_06_08(platform = apple, DecoderBackend::Apple, plain_hls().await, 6..9)]
#[case::apple_no_sidx_09_11(platform = apple, DecoderBackend::Apple, plain_hls().await, 9..12)]
#[case::apple_no_sidx_12_14(platform = apple, DecoderBackend::Apple, plain_hls().await, 12..15)]
#[case::apple_no_sidx_15_17(platform = apple, DecoderBackend::Apple, plain_hls().await, 15..18)]
#[case::apple_no_sidx_18_20(platform = apple, DecoderBackend::Apple, plain_hls().await, 18..21)]
#[case::apple_no_sidx_21_23(platform = apple, DecoderBackend::Apple, plain_hls().await, 21..24)]
#[case::apple_no_sidx_24_26(platform = apple, DecoderBackend::Apple, plain_hls().await, 24..27)]
#[case::apple_no_sidx_27_29(platform = apple, DecoderBackend::Apple, plain_hls().await, 27..30)]
#[case::apple_with_sidx_00_02(platform = apple, DecoderBackend::Apple, sidx_hls().await, 0..3)]
#[case::apple_with_sidx_03_05(platform = apple, DecoderBackend::Apple, sidx_hls().await, 3..6)]
#[case::apple_with_sidx_06_08(platform = apple, DecoderBackend::Apple, sidx_hls().await, 6..9)]
#[case::apple_with_sidx_09_11(platform = apple, DecoderBackend::Apple, sidx_hls().await, 9..12)]
#[case::apple_with_sidx_12_14(platform = apple, DecoderBackend::Apple, sidx_hls().await, 12..15)]
#[case::apple_with_sidx_15_17(platform = apple, DecoderBackend::Apple, sidx_hls().await, 15..18)]
#[case::apple_with_sidx_18_20(platform = apple, DecoderBackend::Apple, sidx_hls().await, 18..21)]
#[case::apple_with_sidx_21_23(platform = apple, DecoderBackend::Apple, sidx_hls().await, 21..24)]
#[case::apple_with_sidx_24_26(platform = apple, DecoderBackend::Apple, sidx_hls().await, 24..27)]
#[case::apple_with_sidx_27_29(platform = apple, DecoderBackend::Apple, sidx_hls().await, 27..30)]
#[case::android_no_sidx_00_09(platform = android, DecoderBackend::Android, plain_hls().await, 0..10)]
#[case::android_no_sidx_10_19(platform = android, DecoderBackend::Android, plain_hls().await, 10..20)]
#[case::android_no_sidx_20_29(platform = android, DecoderBackend::Android, plain_hls().await, 20..30)]
#[case::android_with_sidx_00_09(platform = android, DecoderBackend::Android, sidx_hls().await, 0..10)]
#[case::android_with_sidx_10_19(platform = android, DecoderBackend::Android, sidx_hls().await, 10..20)]
#[case::android_with_sidx_20_29(platform = android, DecoderBackend::Android, sidx_hls().await, 20..30)]
async fn hls_seek_near_end_fresh_player_stress(
    #[case] backend: DecoderBackend,
    #[case] source: (TestServerHelper, Url),
    #[case] iterations: std::ops::Range<u32>,
) {
    run_fresh_player_stress(backend, source, iterations).await;
}

#[kithara::test(tokio, multi_thread, flash(false), timeout(Long))]
#[case::symphonia(DecoderBackend::Symphonia, plain_hls().await; cfg(not(android)))]
#[case::android(DecoderBackend::Android, plain_hls().await; cfg(android))]
async fn hls_seek_near_end_fresh_player_stress_full(
    #[case] backend: DecoderBackend,
    #[case] source: (TestServerHelper, Url),
) {
    run_fresh_player_stress(backend, source, 0..consts::FRESH_ITERATIONS).await;
}

async fn run_fresh_player_stress(
    backend: DecoderBackend,
    source: (TestServerHelper, Url),
    iterations: std::ops::Range<u32>,
) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend);

    let (_helper, url) = source;

    let expected_iterations = iterations.len();
    let mut outcomes: Vec<IterOutcome> = Vec::with_capacity(expected_iterations);
    for iter in iterations {
        let offset = consts::NEAR_END_OFFSETS_S[(iter as usize) % consts::NEAR_END_OFFSETS_S.len()];
        let phase = Cell::new(AttemptPhase::Setup);
        let outcome = timeout(
            consts::ITER_DEADLINE,
            run_one_attempt(iter, &url, offset, backend, &phase),
        )
        .await
        .unwrap_or_else(|_| {
            IterOutcome::errored_without_target(
                iter,
                format!(
                    "iteration exceeded ITER_DEADLINE ({:?}) while in {}",
                    consts::ITER_DEADLINE,
                    phase.get().label(),
                ),
            )
        });
        outcomes.push(outcome);
    }

    let mut hangs: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for o in &outcomes {
        match o {
            IterOutcome::Ok => {}
            IterOutcome::Hung {
                iter,
                target,
                pos_before,
                pos_after,
                budget_ms,
            } => hangs.push(format!(
                "[iter {iter}] hang: target={target:.2}s pos_before={pos_before:.2}s \
                 pos_after={pos_after:.2}s budget={budget_ms}ms"
            )),
            IterOutcome::Errored {
                iter,
                target,
                error,
            } => errors.push(format!("[iter {iter}] error: target={target:.2}s {error}")),
        }
    }

    if !hangs.is_empty() || !errors.is_empty() {
        panic!(
            "hls_seek_near_end_fresh_player_stress: {n_hung} hang(s), {n_err} error(s) over \
             {n} fresh-player iterations (full scenario={total}):\nHangs:\n{hangs}\nErrors:\n{errors}",
            n_hung = hangs.len(),
            n_err = errors.len(),
            n = expected_iterations,
            total = consts::FRESH_ITERATIONS,
            hangs = hangs.join("\n"),
            errors = errors.join("\n"),
        );
    }
}

#[kithara::fixture]
async fn sidx_hls() -> (TestServerHelper, Url) {
    let helper = TestServerHelper::new().await;
    let url = build_hls(&helper, true).await;
    (helper, url)
}

#[kithara::fixture]
async fn plain_hls() -> (TestServerHelper, Url) {
    let helper = TestServerHelper::new().await;
    let url = build_hls(&helper, false).await;
    (helper, url)
}
