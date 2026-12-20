use kithara::{
    audio::AudioEvent,
    bufpool::HasPool,
    events::{EventReceiver, TrackId},
    platform::{
        thread::active_named_thread_count,
        time::{Duration, Instant, sleep, timeout},
        tokio::sync::broadcast::error::RecvError,
    },
    queue::{QueueControl, QueueEvent, TrackStatus},
};
use kithara_test_utils::{wait::POLL_TICK, wait_until};

use crate::{event::TestEvent, offline::OfflinePlayer};

/// Settle window for [`wait_thread_count_quiesced`]: the named-thread counter
/// must hold steady across this many consecutive virtual ticks before it is
/// treated as quiesced.
const QUIESCE_TICKS: usize = 3;

async fn wait_for_queue_position<S>(
    queue: &QueueControl<S>,
    deadline: Duration,
    label: &str,
    mut matches: impl FnMut(f64) -> bool,
) -> Result<f64, ()>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let mut observed = None;
    wait_until(deadline, label, || {
        observed = queue
            .position_seconds()
            .filter(|&position| matches(position));
        observed.is_some()
    })
    .await
    .map_err(|_| ())?;
    observed.ok_or(())
}

/// Wait until `queue.position_seconds()` reports at least `min_secs`, then
/// return the observed position (seconds).
///
/// Use this when only `&Queue` is in hand. Prefer [`wait_for_position_event`]
/// with [`EventReceiver<TestEvent>`]. It reads `AudioEvent::PlaybackProgress`
/// sink truth, avoiding stale values after flash collapses time. The returned
/// position is the tick-cached value at predicate-pass and is only meant for
/// coarse "advanced past X" comparisons.
pub async fn wait_for_position_at_least<S>(
    queue: &QueueControl<S>,
    min_secs: f64,
    deadline: Duration,
) -> Result<f64, String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    wait_for_queue_position(queue, deadline, "position_at_least", |position| {
        position >= min_secs
    })
    .await
    .map_err(|()| {
        format!(
            "position stayed below {min_secs:.2}s for {deadline:?} (last: {:?})",
            queue.position_seconds()
        )
    })
}

/// Wait until playback reaches `min_secs`, observed on sink-truth
/// `AudioEvent::PlaybackProgress` (the offline render worker emits one on every
/// committed PCM chunk). `recv()` parks on the virtual clock, so the engine
/// advances and position grows.
///
/// Returns the sink-truth position (seconds) observed at the moment the bound is
/// met. The bus event is the primary signal. `position_seconds()` is
/// re-checked each virtual poll so dropped broadcasts do not time out.
pub async fn wait_for_position_event<S>(
    rx: &mut EventReceiver<TestEvent>,
    queue: &QueueControl<S>,
    min_secs: f64,
    deadline: Duration,
) -> Result<f64, String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    if let Some(pos) = queue.position_seconds()
        && pos >= min_secs
    {
        return Ok(pos);
    }
    timeout(deadline, async {
        loop {
            if let Some(pos) = queue.position_seconds()
                && pos >= min_secs
            {
                return Ok(pos);
            }
            match timeout(POLL_TICK, rx.recv())
                .await
                .map(|r| r.map(|env| env.event))
            {
                Ok(Ok(TestEvent::Audio(AudioEvent::PlaybackProgress { position_ms, .. }))) => {
                    let pos = position_ms as f64 / 1000.0;
                    if pos >= min_secs {
                        return Ok(pos);
                    }
                }
                Ok(Ok(_)) | Ok(Err(RecvError::Lagged(_))) | Err(_) => {}
                Ok(Err(RecvError::Closed)) => return Err("event stream closed".to_string()),
            }
        }
    })
    .await
    .map_err(|_| {
        format!(
            "position never reached {min_secs:.2}s in {deadline:?} (last={:?})",
            queue.position_seconds()
        )
    })?
}

/// Wait until `queue.position_seconds()` is within `tolerance` of `target`, then
/// return the observed position. Queue-poll variant; prefer
/// [`wait_for_position_near_event`] when an [`EventReceiver<TestEvent>`] is available.
pub async fn wait_for_position_near<S>(
    queue: &QueueControl<S>,
    target: f64,
    tolerance: f64,
    deadline: Duration,
) -> Result<f64, String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    wait_for_queue_position(queue, deadline, "position_near", |position| {
        (position - target).abs() < tolerance
    })
    .await
    .map_err(|()| {
        format!(
            "position never reached {target:.2}s (±{tolerance:.2}) in {deadline:?} (last: {:?})",
            queue.position_seconds()
        )
    })
}

/// TestEvent-driven [`wait_for_position_near`]: resolves the moment sink-truth
/// `PlaybackProgress` or `SeekComplete` lands within `tolerance` of `target`,
/// returning that position.
///
/// Only an event resolves it. `Queue::seek` updates the cache before the
/// render thread drains the command. Reading it right after seek returns the
/// target, having consumed nothing. The next event then holds the pre-seek
/// block. The cache cannot tell if the seek landed, so no fallback exists.
pub async fn wait_for_position_near_event<S>(
    rx: &mut EventReceiver<TestEvent>,
    queue: &QueueControl<S>,
    target: f64,
    tolerance: f64,
    deadline: Duration,
) -> Result<f64, String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    timeout(deadline, async {
        loop {
            match timeout(POLL_TICK, rx.recv())
                .await
                .map(|r| r.map(|env| env.event))
            {
                Ok(Ok(TestEvent::Audio(AudioEvent::PlaybackProgress { position_ms, .. }))) => {
                    let pos = position_ms as f64 / 1000.0;
                    let distance = (pos - target).abs();
                    if distance < tolerance {
                        return Ok(pos);
                    }
                }
                Ok(Ok(TestEvent::Audio(AudioEvent::SeekComplete { position, .. }))) => {
                    let pos = position.as_secs_f64();
                    if (pos - target).abs() < tolerance {
                        return Ok(pos);
                    }
                }
                Ok(Ok(_)) | Ok(Err(RecvError::Lagged(_))) | Err(_) => {}
                Ok(Err(RecvError::Closed)) => return Err("event stream closed".to_string()),
            }
        }
    })
    .await
    .map_err(|_| {
        format!(
            "position never reached {target:.2}s (±{tolerance:.2}) in {deadline:?} (last: {:?})",
            queue.position_seconds()
        )
    })?
}

/// Wait for a matching event within `deadline`; a lagged receiver or a closed
/// bus returns an error, since a skipped event could be the one awaited or
/// forbidden.
#[kithara::flash(true)]
pub async fn wait_for_event(
    rx: &mut EventReceiver<TestEvent>,
    what: &str,
    mut pred: impl FnMut(&TestEvent) -> bool,
    deadline: Duration,
) -> Result<(), String> {
    timeout(deadline, async {
        loop {
            let received = rx.recv().await;
            match received {
                Ok(ev) if pred(&ev.event) => {
                    return Ok(());
                }
                Ok(_) => {}
                Err(RecvError::Lagged(skipped)) => {
                    return Err(format!("event receiver lagged by {skipped} before {what}"));
                }
                Err(RecvError::Closed) => return Err(format!("event bus closed before {what}")),
            }
        }
    })
    .await
    .map_err(|_| format!("{what} never observed within {deadline:?}"))?
}

/// Classify a `TrackStatus` as loader-terminal.
fn loader_outcome(status: &TrackStatus) -> Option<Result<(), String>> {
    match status {
        TrackStatus::Loaded | TrackStatus::Consumed => Some(Ok(())),
        TrackStatus::Failed(err) => Some(Err(format!("track entered Failed: {err}"))),
        TrackStatus::Pending
        | TrackStatus::Loading
        | TrackStatus::Slow
        | TrackStatus::Cancelled => None,
    }
}

/// Wait until `track_id`'s loader finishes (`Loaded`/`Consumed`) by polling the
/// queue's track status. `Failed` resolves to `Err`. Use the event variant
/// [`wait_for_loader_done_event`] when a receiver is available.
pub async fn wait_for_loader_done<S>(
    queue: &QueueControl<S>,
    track_id: TrackId,
    deadline: Duration,
) -> Result<(), String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let mut outcome: Result<(), String> = Ok(());
    let reached = wait_until(deadline, "loader_done", || {
        if let Some(entry) = queue.track(track_id)
            && let Some(res) = loader_outcome(&entry.status)
        {
            outcome = res;
            return true;
        }
        false
    })
    .await;
    match reached {
        Ok(()) => outcome,
        Err(_) => Err(format!(
            "loader timeout after {deadline:?} (last: {:?})",
            queue.track(track_id).map(|e| e.status)
        )),
    }
}

/// Wait for the requested loader's terminal status within `deadline`.
/// External transports own I/O pacing; loading can use modeled sources too.
/// Buffered events wake checks; only the current queue state completes the wait.
pub async fn wait_for_loader_done_event<S>(
    rx: &mut EventReceiver<TestEvent>,
    queue: &QueueControl<S>,
    track_id: TrackId,
    deadline: Duration,
) -> Result<(), String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    if let Some(entry) = queue.track(track_id)
        && let Some(res) = loader_outcome(&entry.status)
    {
        return res;
    }
    timeout(deadline, async {
        loop {
            if let Some(entry) = queue.track(track_id)
                && let Some(res) = loader_outcome(&entry.status)
            {
                return res;
            }
            let Ok(received) = timeout(POLL_TICK, rx.recv()).await else {
                continue;
            };
            match received {
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return Err("event stream closed".to_string()),
            }
        }
    })
    .await
    .map_err(|_| {
        format!(
            "loader timeout after {deadline:?} (last status: {:?})",
            queue.track(track_id).map(|e| e.status)
        )
    })?
}

/// Wait for an initial Loaded snapshot or the requested track's Loaded event.
/// Consumed does not complete this wait; Failed events return an error.
/// Closed or lagged receivers keep waiting until the deadline.
pub async fn wait_for_loaded_event<S>(
    rx: &mut EventReceiver<TestEvent>,
    queue: &QueueControl<S>,
    track_id: TrackId,
    deadline: Duration,
    receive_slice: Duration,
) -> Result<(), String>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let mut last_status = queue.track(track_id).map(|entry| entry.status);
    if last_status == Some(TrackStatus::Loaded) {
        return Ok(());
    }
    let start = Instant::now();
    let mut last_lag = None;
    while start.elapsed() < deadline {
        match timeout(receive_slice, rx.recv())
            .await
            .map(|r| r.map(|env| env.event))
        {
            Ok(Ok(TestEvent::Queue(QueueEvent::TrackStatusChanged { id: tid, status })))
                if tid == track_id =>
            {
                last_status = Some(status.clone());
                if status == TrackStatus::Loaded {
                    return Ok(());
                }
                if let TrackStatus::Failed(err) = status {
                    return Err(format!(
                        "track {track_id:?} failed while waiting for Loaded: {err}"
                    ));
                }
            }
            Ok(Err(RecvError::Lagged(n))) => last_lag = Some(n),
            Ok(Err(RecvError::Closed)) => {
                sleep(deadline.saturating_sub(start.elapsed())).await;
            }
            _ => {}
        }
    }
    Err(format!(
        "timeout waiting for Loaded on {track_id:?} after {deadline:?} \
         (elapsed={:?}, last_status={last_status:?}, last_lag={last_lag:?})",
        start.elapsed()
    ))
}

/// Wait until the named-thread counter goes quiescent - that is
/// `active_named_thread_count()` holds steady across [`QUIESCE_TICKS`]
/// consecutive polls - then return the settled value.
///
/// Waits on the real teardown counter read by leak assertions. It decrements
/// when spawned closures return after cancel, observable on the wall clock. A leak
/// keeps the count high - it still stabilizes high, so the assertion still
/// catches the growth. The watchdog PANICS on genuine non-quiescence rather than
/// returning a mid-teardown reading that an assertion could pass against.
#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
pub async fn wait_thread_count_quiesced(deadline: Duration) -> usize {
    let watchdog = Instant::now() + deadline;
    let mut last = active_named_thread_count();
    let mut stable = 0usize;
    loop {
        hang_tick!(format!(
            "waiting for named threads to quiesce: last={last}, stable={stable}"
        ));
        sleep(POLL_TICK).await;
        let now = active_named_thread_count();
        if now == last {
            stable += 1;
            hang_reset!();
            if stable >= QUIESCE_TICKS {
                return now;
            }
        } else {
            stable = 0;
            last = now;
        }
        assert!(
            Instant::now() < watchdog,
            "named-thread count never quiesced: last={now} \
             (active_named_thread_count kept changing for {deadline:?})"
        );
    }
}

/// Render `player` in batches until `player.position()` reaches
/// `until_position` AND at least `max_blocks` blocks have been rendered, then
/// return.
///
/// State-driven: the success gate is the produced position, not elapsed time.
/// `min_wall_ms` only sizes a non-progress watchdog that PANICS - it is never an
/// early-return path that lets a later assert pass on timeout. Callers pass
/// `until_position = pre_pos + target_advance` for warmup and
/// `until_position = seek_target + min_advance` for post-seek to discriminate a
/// seek jump from render-driven progress.
#[kithara::flash(true)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
pub async fn render_until_position(
    player: &mut OfflinePlayer,
    max_blocks: u32,
    until_position: f64,
    block_frames: usize,
    min_wall_ms: u64,
) {
    const BATCH: u32 = 16;
    const TICK_MS: u64 = 25;
    // Safety net only: bound consecutive no-progress ticks so a genuinely wedged
    // pipeline panics with a clear message instead of spinning to the outer test
    // timeout. A healthy run reaches `until_position` and returns long before
    // this trips. Derived from the caller's intended budget so it scales with
    // the per-segment fetch window, never shorter than a floor.
    let max_stall_ticks = (min_wall_ms / TICK_MS).max(40) + 40;
    let mut rendered = 0u32;
    let mut last_position = player.position();
    let mut stall_ticks: u64 = 0;
    loop {
        let this = max_blocks.saturating_sub(rendered).clamp(1, BATCH);
        for _ in 0..this {
            drop(player.render(block_frames).await);
        }
        rendered = rendered.saturating_add(this);
        let position = player.position();
        if position >= until_position && rendered >= max_blocks {
            return;
        }
        if position > last_position {
            hang_reset!();
            last_position = position;
            stall_ticks = 0;
        } else {
            hang_tick!(format!(
                "rendered {rendered}/{max_blocks} blocks; position={last_position}, target={until_position}"
            ));
            stall_ticks = stall_ticks.saturating_add(1);
            assert!(
                stall_ticks <= max_stall_ticks,
                "render_until_position stalled: position {position:.3}s did not \
                 reach {until_position:.3}s after {max_stall_ticks} no-progress \
                 ticks (rendered {rendered}/{max_blocks} blocks)"
            );
        }
        sleep(Duration::from_millis(TICK_MS)).await;
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara::{events::EventBus, platform::time::WallInstant};

    use super::*;
    use crate::{HlsFixtureBuilder, TestServerHelper, offline::OfflinePlayerOptions};

    const LOADED_SLICE: Duration = Duration::from_millis(50);

    #[kithara::test(tokio)]
    async fn matching_event_after_lag_is_not_accepted() {
        let bus = EventBus::new(1);
        let mut receiver = bus.subscribe::<TestEvent>();
        let id = kithara::events::TrackId::allocate();
        for status in [TrackStatus::Loading, TrackStatus::Loaded] {
            bus.publish(QueueEvent::TrackStatusChanged { id, status });
        }
        let result = wait_for_event(
            &mut receiver,
            "loader status after lag",
            |_| true,
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(
            result,
            Err("event receiver lagged by 1 before loader status after lag".to_string())
        );
    }

    #[kithara::test(tokio)]
    async fn loaded_event_accepts_initial_loaded_snapshot() {
        let server = TestServerHelper::new().await;
        let fixture = server
            .create_hls(
                HlsFixtureBuilder::new()
                    .variant_count(1)
                    .segments_per_variant(4)
                    .segment_duration_secs(1.0)
                    .packaged_audio_aac_lc(44_100, 2),
            )
            .await
            .expect("HLS fixture");
        let harness = OfflinePlayer::with_sample_rate(
            OfflinePlayerOptions::builder()
                .downloader(crate::hls_fixture::create_test_downloader())
                .build(),
            44_100,
        )
        .await;
        let url = fixture.master_url().to_string();
        let (first, reserve) = harness
            .with_queue(move |queue| {
                let first = queue.append(url.clone()).expect("append current track");
                let reserve = queue.append(url).expect("append reserve track");
                queue
                    .select(first, kithara::queue::Transition::None)
                    .expect("select current track");
                queue.play();
                (first, reserve)
            })
            .await;
        harness
            .render_until_current(first, 512, WallInstant::now() + Duration::from_secs(2))
            .await;
        for _ in 0..100 {
            harness.render(512).await;
        }
        harness.with_queue(QueueControl::pause).await;
        timeout(Duration::from_secs(10), async {
            loop {
                harness.render(512).await;
                if harness
                    .player()
                    .track(reserve)
                    .is_some_and(|entry| entry.status == TrackStatus::Loaded)
                {
                    break;
                }
                sleep(POLL_TICK).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "reserve track remains Loaded before selection: {:?}",
                harness.player().track(reserve).map(|entry| entry.status)
            )
        });
        let bus = EventBus::new(4);
        let mut rx = bus.subscribe();
        wait_for_loaded_event(
            &mut rx,
            harness.player(),
            reserve,
            Duration::ZERO,
            LOADED_SLICE,
        )
        .await
        .expect("initial Loaded succeeds without waiting for an event");
        harness
            .with_queue(move |queue| {
                queue
                    .select(reserve, kithara::queue::Transition::None)
                    .expect("select reserve");
            })
            .await;
        harness
            .render_until_current(reserve, 512, WallInstant::now() + Duration::from_secs(2))
            .await;
        assert_eq!(
            harness.player().track(reserve).expect("reserve").status,
            TrackStatus::Consumed
        );
        assert!(
            wait_for_loaded_event(
                &mut rx,
                harness.player(),
                reserve,
                Duration::ZERO,
                LOADED_SLICE
            )
            .await
            .is_err(),
            "Consumed snapshot alone cannot complete an exact Loaded wait"
        );
        harness.close().await;
    }

    #[kithara::test(tokio)]
    async fn loaded_event_accepts_transient_loaded_before_consumed() {
        let (harness, queue) = crate::offline::offline_queue_fixture(44_100).await;
        let id = TrackId::allocate();
        let bus = EventBus::new(8);
        let mut rx = bus.subscribe();
        {
            let mut waiting = std::pin::pin!(wait_for_loaded_event(
                &mut rx,
                &queue,
                id,
                Duration::from_secs(2),
                LOADED_SLICE
            ));
            assert!(futures::poll!(waiting.as_mut()).is_pending());
            bus.publish(QueueEvent::TrackStatusChanged {
                id,
                status: TrackStatus::Loaded,
            });
            bus.publish(QueueEvent::TrackStatusChanged {
                id,
                status: TrackStatus::Consumed,
            });
            waiting.await.expect("transient Loaded completes the wait");
        }
        assert!(
            matches!(rx.try_recv().expect("Consumed remains unread").event, TestEvent::Queue(QueueEvent::TrackStatusChanged { id: found, status: TrackStatus::Consumed }) if found == id)
        );
        harness.close().await;
    }

    #[kithara::test(tokio)]
    async fn loaded_event_rejects_wrong_id_and_consumed_only() {
        let (harness, queue) = crate::offline::offline_queue_fixture(44_100).await;
        let id = TrackId::allocate();
        let bus = EventBus::new(8);
        let mut rx = bus.subscribe();
        bus.publish(QueueEvent::TrackStatusChanged {
            id: TrackId::allocate(),
            status: TrackStatus::Loaded,
        });
        bus.publish(QueueEvent::TrackStatusChanged {
            id,
            status: TrackStatus::Consumed,
        });
        let start = Instant::now();
        let deadline = Duration::from_millis(75);
        let err = wait_for_loaded_event(&mut rx, &queue, id, deadline, LOADED_SLICE)
            .await
            .expect_err("unrelated Loaded and Consumed cannot complete the wait");
        assert!(err.contains("timeout waiting for Loaded"), "{err}");
        assert!(start.elapsed() >= deadline);
        assert!(start.elapsed() <= deadline + LOADED_SLICE);
        harness.close().await;
    }

    #[kithara::test(tokio)]
    async fn loaded_event_surfaces_failed() {
        use kithara::play::{SourceFailure, SourceFailureKind};

        let (harness, queue) = crate::offline::offline_queue_fixture(44_100).await;
        let id = TrackId::allocate();
        let bus = EventBus::new(4);
        let mut rx = bus.subscribe();
        bus.publish(QueueEvent::TrackStatusChanged {
            id: TrackId::allocate(),
            status: TrackStatus::Failed(SourceFailure::new(SourceFailureKind::Other, "unrelated")),
        });
        bus.publish(QueueEvent::TrackStatusChanged {
            id,
            status: TrackStatus::Failed(SourceFailure::new(SourceFailureKind::Other, "synthetic")),
        });
        let err = wait_for_loaded_event(&mut rx, &queue, id, Duration::from_secs(1), LOADED_SLICE)
            .await
            .expect_err("matching Failed must surface");
        assert!(err.contains(&format!("{id:?}")), "{err}");
        assert!(err.contains("synthetic"), "{err}");
        assert!(!err.contains("unrelated"), "{err}");
        harness.close().await;
    }

    #[kithara::test(tokio)]
    async fn loaded_event_recovers_from_lagged_receiver() {
        let (harness, queue) = crate::offline::offline_queue_fixture(44_100).await;
        let id = TrackId::allocate();
        let bus = EventBus::new(1);
        let mut rx = bus.subscribe();
        for _ in 0..8 {
            bus.publish(QueueEvent::TrackStatusChanged {
                id,
                status: TrackStatus::Loading,
            });
        }
        bus.publish(QueueEvent::TrackStatusChanged {
            id,
            status: TrackStatus::Loaded,
        });
        wait_for_loaded_event(&mut rx, &queue, id, Duration::from_secs(1), LOADED_SLICE)
            .await
            .expect("Loaded survives receiver lag");
        harness.close().await;
    }

    #[kithara::test(tokio, timeout(Long))]
    async fn loaded_event_closed_receiver_waits_until_deadline() {
        let (harness, queue) = crate::offline::offline_queue_fixture(44_100).await;
        let id = TrackId::allocate();
        let bus = EventBus::new(1);
        let mut rx = bus.subscribe();
        drop(bus);
        let start = Instant::now();
        let deadline = Duration::from_millis(75);
        let err = wait_for_loaded_event(&mut rx, &queue, id, deadline, LOADED_SLICE)
            .await
            .expect_err("closed stream waits for the deadline");
        assert!(err.contains("timeout waiting for Loaded"), "{err}");
        assert!(start.elapsed() >= deadline);
        harness.close().await;
    }

    #[kithara::test(tokio, multi_thread, feature = "flash", timeout(Long))]
    async fn modeled_render_progress_does_not_turn_fixture_delay_into_wall_time() {
        use std::num::{NonZeroU32, NonZeroUsize};

        use kithara::{
            assets::{AssetStore, StorageBackend},
            host::{HostConfig, HostSettings},
            platform::time::Instant,
            play::{ResourceConfig, ResourceSrc},
        };
        use kithara_test_utils::bufpool::pools;

        use crate::fixture_protocol::DelayRule;

        const RATE: u32 = 44_100;
        const BLOCK: usize = 512;
        let server = TestServerHelper::new().await;
        let fixture = server
            .create_hls(
                HlsFixtureBuilder::new()
                    .variant_count(1)
                    .segments_per_variant(4)
                    .segment_duration_secs(1.0)
                    .packaged_audio_aac_lc(RATE, 2)
                    .push_delay_rule(DelayRule {
                        variant: Some(0),
                        segment_eq: Some(1),
                        delay_ms: 2_000,
                        ..DelayRule::default()
                    }),
            )
            .await
            .expect("modeled render fixture");
        let gate = server.register_segment_gate(fixture.token(), 0, 1);
        let region = pools();
        let resource = ResourceConfig::for_src(ResourceSrc::Url(fixture.master_url()))
            .store(
                AssetStore::builder(region.clone())
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .downloader(server.modeled_downloader())
            .preload_chunks(NonZeroUsize::MIN)
            .build();
        let mut player = OfflinePlayer::with_options(
            OfflinePlayerOptions::builder()
                .block_on_underrun(true)
                .build(),
            HostConfig::offline(region)
                .settings(
                    HostSettings::builder()
                        .sample_rate(NonZeroU32::new(RATE).expect("fixture rate"))
                        .build(),
                )
                .build(),
        )
        .await;
        player.load_config(resource).await;
        let start = Instant::now();
        let wall = WallInstant::now();
        {
            let mut waiting =
                std::pin::pin!(render_until_position(&mut player, 20, 1.25, BLOCK, 5_000));
            assert!(futures::poll!(waiting.as_mut()).is_pending());
            gate.release();
            waiting.await;
        }
        assert!(gate.requested() > 0);
        assert!(player.position() >= 1.25);
        assert!(start.elapsed() >= Duration::from_secs(2));
        assert!(wall.elapsed() < Duration::from_secs(1));
        player.close().await;
    }

    #[kithara::test(tokio, multi_thread, timeout(Long), feature = "flash")]
    async fn modeled_event_wait_does_not_turn_fixture_delay_into_wall_time() {
        use kithara::{
            net::NetOptions,
            platform::{CancelToken, time::Instant, tokio::task::spawn},
        };

        use crate::fixture_protocol::DelayRule;

        let helper = TestServerHelper::new().await;
        let fixture = helper
            .create_hls(
                HlsFixtureBuilder::new()
                    .segment_size(2_048)
                    .push_delay_rule(DelayRule {
                        delay_ms: 2_000,
                        ..DelayRule::default()
                    }),
            )
            .await
            .expect("modeled event fixture");
        let client = helper.modeled_client(NetOptions::default(), CancelToken::never());
        let url = fixture.segment_url(0, 0);
        let bus = EventBus::new(8);
        let mut events = bus.subscribe();
        let id = TrackId::allocate();
        let start = Instant::now();
        let wall = WallInstant::now();
        let request = spawn(async move {
            let bytes = client
                .get_bytes(url, None)
                .await
                .expect("modeled segment request");
            assert_eq!(bytes.len(), 2_048);
            bus.publish(QueueEvent::TrackStatusChanged {
                id,
                status: TrackStatus::Loaded,
            });
        });
        wait_for_event(&mut events, "modeled request completion", |event| matches!(event,
            TestEvent::Queue(QueueEvent::TrackStatusChanged { id: found, status: TrackStatus::Loaded }) if *found == id),
            Duration::from_secs(5)).await.expect("modeled completion event");
        request.await.expect("modeled request task");
        assert!(start.elapsed() >= Duration::from_secs(2));
        assert!(wall.elapsed() < Duration::from_secs(1));
    }

    #[kithara::test(tokio)]
    async fn loader_completion_wins_when_its_notification_is_missing() {
        let helper = TestServerHelper::new().await;
        let fixture = helper
            .create_hls(
                HlsFixtureBuilder::new()
                    .variant_count(1)
                    .segments_per_variant(4)
                    .segment_duration_secs(1.0)
                    .packaged_audio_aac_lc(44_100, 2),
            )
            .await
            .expect("HLS fixture");
        let init = helper.register_init_gate(fixture.token(), 0);
        let harness = OfflinePlayer::with_sample_rate(
            OfflinePlayerOptions::builder()
                .downloader(crate::hls_fixture::create_test_downloader())
                .build(),
            44_100,
        )
        .await;
        let url = fixture.master_url().to_string();
        let id = harness
            .with_queue(move |queue| {
                let id = queue.append(url).expect("append gated track");
                queue
                    .select(id, kithara::queue::Transition::None)
                    .expect("select gated track");
                id
            })
            .await;
        assert!(matches!(
            harness.player().track(id).expect("queued track").status,
            TrackStatus::Pending | TrackStatus::Loading | TrackStatus::Slow
        ));

        {
            let unrelated_bus = EventBus::new(4);
            let mut receiver = unrelated_bus.subscribe();
            for status in [TrackStatus::Loaded, TrackStatus::Consumed] {
                unrelated_bus.publish(QueueEvent::TrackStatusChanged { id, status });
            }
            let mut waiting = std::pin::pin!(wait_for_loader_done_event(
                &mut receiver,
                harness.player(),
                id,
                Duration::from_secs(2),
            ));
            let pending = futures::poll!(waiting.as_mut()).is_pending();
            init.release();
            assert!(
                pending,
                "stale terminal events cannot complete a pending load"
            );
            harness
                .render_until_current(id, 512, WallInstant::now() + Duration::from_secs(1))
                .await;
            wait_for_loader_done(harness.player(), id, Duration::from_secs(1))
                .await
                .expect("the authoritative loader state completes");
            waiting
                .await
                .expect("a completed load needs no notification");
        }
        harness.close().await;
    }
}
