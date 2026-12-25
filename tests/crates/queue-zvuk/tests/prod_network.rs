#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use kithara::{
    abr::AbrMode,
    assets::{AssetStore, FlushHub, FlushPolicy, StorageBackend},
    decode::DecoderBackend,
    download::{Downloader, DownloaderConfig},
    host::HostConfig,
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken,
        time::{Duration, sleep},
    },
    play::{PlayWorker, PlayWorkerConfig},
    queue::{Queue, QueueConfig, TrackSource, Transition},
};
use kithara_app::{
    config::AppConfig,
    pools::{AppPools, PoolsSection, build as app_pools},
};
use kithara_integration_tests::{
    kithara,
    offline::{OfflineQueue, QueueTicker, RENDER_PACE, app_drm, app_track_source, prod_document},
    user_sim::{actions::Action, scenarios},
};
use kithara_test_utils::TestTempDir;

/// Production zvuk DRM track URL - same one `zvuk_prod_drm_e2e.rs`
/// runs end-to-end. HE-AAC v2 fragments behind AES-128 + per-segment
/// X-Encrypted-Key signing; pinned because this is what the user
/// catches the seek bugs on manually.
const PROD_DRM_TRACK: &str = "https://cdn-hls-slicer.zvuk.com/drm/track/180082552_1/master.m3u8";
/// Second prod DRM track - exercises the same provider but a
/// different track id, in case the bug is content-specific. URL
/// shape sourced from `app.yaml` playlist.
const PROD_DRM_TRACK_ALT: &str = "https://cdn-hls-slicer.zvuk.com/drm/track/5807750_3/master.m3u8";

/// Build a prod-DRM track through the same `kithara-app` source resolver
/// the binary uses. The `zvuk-prod` keyserver provider signs key requests
/// and the Zvuk source grants them its account token.
fn prod_drm_spec(url: &str, ctx: &ProdCtx) -> TrackSource<AppPools> {
    app_track_source(
        url,
        &ctx.config,
        ctx.config.store.clone(),
        DecoderBackend::Symphonia,
        AbrMode::Auto(None),
        None,
    )
}

pub(super) struct ProdCtx {
    pub(super) config: AppConfig,
    _cache: TestTempDir,
}

pub(super) fn build_prod_ctx() -> ProdCtx {
    let pools = app_pools(&PoolsSection::default()).expect("build app pool region");
    let net = NetOptions::default();
    let client = HttpClient::new(net, pools.clone(), CancelToken::never());
    let downloader = Downloader::new(
        DownloaderConfig::for_client(client.clone())
            .runtime(kithara::platform::tokio::runtime::Handle::current())
            .build(),
    );
    let flush_hub = FlushHub::new(CancelToken::never(), FlushPolicy::default());
    let shutdown = CancelToken::never();
    let document = prod_document();
    let cache = TestTempDir::new();
    let store = AssetStore::builder(pools.clone())
        .cancel(shutdown.child())
        .backend(StorageBackend::Disk {
            root: cache.path().to_path_buf(),
        })
        .flush_hub(flush_hub)
        .layouts(document.asset_layouts())
        .build();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools)
            .cancel(shutdown.child())
            .build(),
    );
    let config = AppConfig::builder()
        .drm(app_drm(&document, &client, &shutdown))
        .net(client)
        .downloader(downloader)
        .shutdown(shutdown)
        .worker(worker)
        .store(store)
        .build();
    ProdCtx {
        config,
        _cache: cache,
    }
}

pub(super) async fn prod_queue(prod: &ProdCtx, pacing: Option<Duration>) -> OfflineQueue<AppPools> {
    let session = HostConfig::offline(prod.config.worker.pools().clone()).build();
    let player = kithara::play::ResourcePrep::builder()
        .worker(prod.config.worker.clone())
        .build();
    let queue = Queue::new(
        QueueConfig::builder()
            .prep(player)
            .store(prod.config.store.clone())
            .downloader(prod.config.downloader.clone())
            .build(),
    );
    match pacing {
        Some(interval) => OfflineQueue::paced(session, queue, interval).await,
        None => OfflineQueue::new(session, queue).await,
    }
    .expect("create product offline queue")
}

async fn run_prod_drm_scenario(url: &str, actions: Vec<Action>) {
    let prod = build_prod_ctx();
    let queue = prod_queue(&prod, Some(RENDER_PACE)).await;
    let q_for_tick = queue.control();
    let mut tick = QueueTicker::spawn(q_for_tick, Duration::from_millis(50));
    let track_id = queue
        .run({
            let source = prod_drm_spec(url, &prod);
            move |q| q.append(source)
        })
        .await
        .expect("append production DRM track");

    /// Reuses harness checks but drives the queue directly, skipping cache
    /// bootstrap. Auth-gated prod tracks need the `kithara-app` resolver, not
    /// `ResourceConfig::for_src`.
    use kithara_integration_tests::user_sim::harness::{
        wait_for_loaded, wait_for_position_at_least,
    };
    wait_for_loaded(&queue, track_id, Duration::from_secs(60))
        .await
        .unwrap_or_else(|e| panic!("prod DRM load fail: {e}"));
    queue
        .run(move |q| q.select(track_id, Transition::None))
        .await
        .expect("select prod DRM");
    wait_for_position_at_least(&queue, 1.0, Duration::from_secs(20))
        .await
        .unwrap_or_else(|e| panic!("prod DRM play fail: {e}"));

    // Apply actions directly through the queue - bypass SimHarness because
    // it is wired around the offline-fixture builder. The assertions
    // mirror the ones in `harness.rs` but live inline here.
    for action in actions {
        apply_action_to_queue(&queue, &action).await;
    }

    tick.stop().await;
    queue.close().await;
}

async fn apply_action_to_queue(queue: &OfflineQueue<AppPools>, action: &Action) {
    let label = action.label();
    let duration = queue.duration_seconds().unwrap_or(0.0);
    assert!(duration > 0.0, "[{label}] duration unknown");
    match action {
        Action::SeekRatio(r) | Action::SeekNearEnd(r) => {
            let target = (duration * r).clamp(0.0, duration);
            let pre_track = queue.current().map(|e| e.id);
            queue
                .run(move |q| q.seek(target))
                .await
                .unwrap_or_else(|e| panic!("[{label}] seek Err: {e}"));
            // A seek to the known end ends the track: there is no position
            // to settle at.
            if target >= duration {
                return;
            }
            let started = kithara::platform::time::Instant::now();
            let budget = Duration::from_secs(10);
            let mut landed = false;
            while started.elapsed() < budget {
                if let Some(pos) = queue.position_seconds()
                    && (pos - target).abs() <= 2.0
                {
                    landed = true;
                    break;
                }
                sleep(Duration::from_millis(50)).await;
            }
            assert!(
                landed,
                "[{label}] HANG: prod DRM seek to {target:.2}s never \
                 settled within {budget:?} (pos={:?}, dur={duration:.2}s)",
                queue.position_seconds()
            );
            if queue.current().map(|e| e.id) != pre_track {
                let pos_after = queue.position_seconds().unwrap_or(0.0);
                // SeekNearEnd close to dur is allowed to roll natural EOF
                if !matches!(action, Action::SeekNearEnd(_)) || (duration - pos_after).abs() > 5.0 {
                    panic!(
                        "[{label}] SPURIOUS AUTO-ADVANCE on prod DRM: \
                         track flipped (target={target:.2}s, pos={pos_after:.2}s, \
                         dur={duration:.2}s)"
                    );
                }
            }
        }
        Action::RenderFor(d) => {
            let pre = queue.position_seconds().unwrap_or(0.0);
            sleep(*d).await;
            let post = queue.position_seconds().unwrap_or(0.0);
            let advance = post - pre;
            let target = d.as_secs_f64();
            assert!(
                advance >= target * 0.5,
                "[{label}] PROD DRM stalled: advanced {advance:.2}s in {target:.2}s \
                 (pre={pre:.2}s, post={post:.2}s)"
            );
        }
        _ => {}
    }
}

/// PROD DRM seek tests on HE-AAC v2 fragments behind keyserver signing.
/// Covers `forward -> backward -> middle`, backward seeks after long play,
/// near-end seeks (Bug #7), cold-tail seeks (Bug #5), seek storms, and seeks
/// after EOF (Bug #6). Every seek must avoid hangs, false EOF, or auto-advance.
#[kithara::test(tokio, multi_thread, timeout(Network))]
#[case::scripted(PROD_DRM_TRACK, scenarios::scripted_forward_back_end())]
#[case::seek_after_long_play(PROD_DRM_TRACK, scenarios::seek_backward_after_long_play_repro())]
#[case::seek_after_long_play_alt_track(
    PROD_DRM_TRACK_ALT,
    scenarios::seek_backward_after_long_play_repro()
)]
#[case::seek_near_end(PROD_DRM_TRACK, scenarios::seek_near_end_repro())]
#[case::long_play_then_seek_backward(PROD_DRM_TRACK, scenarios::long_play_then_seek_backward())]
#[case::long_play_then_seek_forward(PROD_DRM_TRACK, scenarios::long_play_then_seek_forward())]
#[case::seek_storm(PROD_DRM_TRACK, scenarios::seek_storm())]
#[case::seek_backward_after_natural_eof(
    PROD_DRM_TRACK,
    scenarios::seek_backward_after_natural_eof_repro()
)]
async fn user_sim_prod_drm(#[case] url: &str, #[case] actions: Vec<Action>) {
    run_prod_drm_scenario(url, actions).await;
}

/// PROD DRM seeded fuzz. The random trajectory is what surfaces Bug #6 on
/// the local fixtures; a second seed catches trajectory-specific bugs the
/// first one misses.
#[kithara::test(tokio, multi_thread, timeout(Network))]
#[case::seed_42(42, 10)]
#[case::seed_1337(1337, 12)]
async fn user_sim_prod_drm_random(#[case] seed: u64, #[case] len: usize) {
    run_prod_drm_scenario(PROD_DRM_TRACK, scenarios::random_seed(seed, len)).await;
}

/// PROD DRM Auto-ABR up-switch and seek burst repro.
/// Plays 15 s to trigger `UpSwitch`, then bursts 4 seeks. Each seek must
/// avoid false EOF or hang across two tracks.
#[kithara::test(tokio, multi_thread, timeout(Network))]
#[case::main(PROD_DRM_TRACK)]
#[case::alt(PROD_DRM_TRACK_ALT)]
async fn user_sim_prod_drm_auto_abr_upswitch_then_seek_burst(#[case] url: &str) {
    run_prod_drm_scenario(url, scenarios::auto_abr_upswitch_then_seek_burst()).await;
}

/// PROD DRM race repro: seek right after `Loaded`, before samples decode.
/// Every `SeekOutOfRange` in `app.log` has `epoch=1`, so this hits seek one.
#[kithara::test(tokio, multi_thread, timeout(Network))]
#[case::high(0.95)]
#[case::mid(0.50)]
#[case::low(0.20)]
async fn user_sim_prod_drm_seek_immediately_after_loaded(#[case] ratio: f64) {
    run_prod_drm_scenario_no_warmup(PROD_DRM_TRACK, ratio).await;
}

/// PROD DRM GUI contract: select a track and scrub right after `Loaded`.
/// No duration wait or per-seek wait runs. The track must not auto-advance
/// regardless of root cause (`SeekOutOfRange`, recreate loop, or `byte_shift`).
///
/// `wait_for_loaded` matches the GUI loading state before scrubbing unlocks.
// flash(false): prod-CDN e2e; raw tokio::spawn ticker + wall-clock scrub/settle windows.
#[kithara::test(tokio, multi_thread, timeout(Network))]
async fn user_sim_prod_drm_rapid_scrub_no_warmup_no_advance() {
    let prod = build_prod_ctx();
    let queue = prod_queue(&prod, Some(RENDER_PACE)).await;
    let q_for_tick = queue.control();
    let mut tick = QueueTicker::spawn(q_for_tick, Duration::from_millis(50));

    let track0 = queue
        .run({
            let source = prod_drm_spec(PROD_DRM_TRACK, &prod);
            move |q| q.append(source)
        })
        .await
        .expect("append production DRM track 0");
    let track1 = queue
        .run({
            let source = prod_drm_spec(PROD_DRM_TRACK_ALT, &prod);
            move |q| q.append(source)
        })
        .await
        .expect("append production DRM track 1");

    use kithara_integration_tests::user_sim::harness::wait_for_loaded;
    wait_for_loaded(&queue, track0, Duration::from_secs(60))
        .await
        .unwrap_or_else(|e| panic!("prod DRM load fail: {e}"));
    queue
        .run(move |q| q.select(track0, Transition::None))
        .await
        .expect("select prod DRM");

    let check_not_advanced = |label: &str| {
        let current = queue.current().map(|e| e.id);
        if let Some(id) = current
            && id != track0
        {
            panic!(
                "AUTO-ADVANCE [{label}]: queue.current flipped to {id:?} \
                 (track0={track0:?}, track1={track1:?})"
            );
        }
    };

    let scrub_targets = [5.0_f64, 30.0, 60.0, 15.0, 90.0, 45.0, 20.0, 75.0];
    for target in scrub_targets {
        let _ = queue.run(move |q| q.seek(target)).await;
        check_not_advanced(&format!("after seek({target:.2}s)"));
        sleep(Duration::from_millis(120)).await;
        check_not_advanced(&format!("post-seek({target:.2}s)+120ms"));
    }

    sleep(Duration::from_secs(5)).await;
    check_not_advanced("after 5s settle");

    tick.stop().await;
    queue.close().await;
}

/// Like `run_prod_drm_scenario`, seeking right after `Loaded` without waiting
/// for playback. Catches the race where Queue has playlist duration before
/// the decoder parses `mvhd`, failing targets as `OutOfRange`.
async fn run_prod_drm_scenario_no_warmup(url: &str, ratio: f64) {
    let prod = build_prod_ctx();
    let queue = prod_queue(&prod, Some(RENDER_PACE)).await;
    let q_for_tick = queue.control();
    let mut tick = QueueTicker::spawn(q_for_tick, Duration::from_millis(50));
    let track_id = queue
        .run({
            let source = prod_drm_spec(url, &prod);
            move |q| q.append(source)
        })
        .await
        .expect("append no-warmup production DRM track");

    use kithara_integration_tests::user_sim::harness::wait_for_loaded;
    wait_for_loaded(&queue, track_id, Duration::from_secs(60))
        .await
        .unwrap_or_else(|e| panic!("prod DRM load fail: {e}"));
    queue
        .run(move |q| q.select(track_id, Transition::None))
        .await
        .expect("select prod DRM");

    // Wait until duration is *known* (post-mvhd) - that is the contract
    // moment after which a user-issued seek can reasonably target a
    // ratio of the track. Before mvhd parsing `duration_seconds()`
    // returns `None`, which is the deliberate "unknown" signal. Without
    // this wait, the test would race the demuxer.
    let dur_deadline = kithara::platform::time::Instant::now() + Duration::from_secs(30);
    let duration = loop {
        if let Some(d) = queue.duration_seconds() {
            break d;
        }
        if kithara::platform::time::Instant::now() >= dur_deadline {
            panic!("duration never became known within 30 s after Loaded");
        }
        sleep(Duration::from_millis(50)).await;
    };
    let target = (duration * ratio).clamp(0.0, duration);
    queue
        .run(move |q| q.seek(target))
        .await
        .unwrap_or_else(|e| panic!("queue.seek Err: {e}"));
    let started = kithara::platform::time::Instant::now();
    let budget = Duration::from_secs(15);
    let mut landed = false;
    while started.elapsed() < budget {
        if let Some(pos) = queue.position_seconds()
            && (pos - target).abs() <= 2.5
        {
            landed = true;
            break;
        }
        // Also fail if the track flipped (auto-advance on false EOF)
        if queue.current().map(|e| e.id) != Some(track_id) {
            panic!(
                "AUTO-ADVANCE: track flipped during seek (target={target:.2}s, pos={:?})",
                queue.position_seconds()
            );
        }
        sleep(Duration::from_millis(50)).await;
    }
    assert!(
        landed,
        "HANG: seek to {target:.2}s (ratio={ratio:.2}) never landed within {budget:?} \
         (pos={:?}, dur={duration:.2}s) — user-reported bug",
        queue.position_seconds()
    );

    // Brief play after to confirm we are not in a hung state.
    sleep(Duration::from_secs(2)).await;
    let post_seek_pos = queue.position_seconds().unwrap_or(0.0);
    assert!(
        post_seek_pos > target - 0.5,
        "POST-SEEK HANG: position regressed after seek (target={target:.2}s, \
         post-seek+2s={post_seek_pos:.2}s)"
    );

    tick.stop().await;
    queue.close().await;
}

/// Live prod-DRM tracks on `cdn-hls-slicer.zvuk.com` (`zvuk-prod`).
/// All carry HE-AAC v2 and two AAC-LC variants; eight add FLAC fMP4 (all but
/// `79829257_2` and `34487517_1`).
///
/// First four come from `app.yaml` (`173388194_1`, `50984034_1`, `171515249_1`
/// return 502). Tracks must exceed 100 s for 90% seeks plus 10 s windows;
/// `160830411_2` (85.88 s) is excluded.
///
/// Each id resolves on exactly one suffix; others return 502.
const PROD_DRM_PLAYLIST: &[&str] = &[
    "https://cdn-hls-slicer.zvuk.com/drm/track/180082552_1/master.m3u8",
    "https://cdn-hls-slicer.zvuk.com/drm/track/5807750_3/master.m3u8",
    "https://cdn-hls-slicer.zvuk.com/drm/track/79829257_2/master.m3u8",
    "https://cdn-hls-slicer.zvuk.com/drm/track/59232754_2/master.m3u8",
    "https://cdn-hls-slicer.zvuk.com/drm/track/34487517_1/master.m3u8",
    "https://cdn-hls-slicer.zvuk.com/drm/track/149150095_3/master.m3u8",
    "https://cdn-hls-slicer.zvuk.com/drm/track/24288695_2/master.m3u8",
    "https://cdn-hls-slicer.zvuk.com/drm/track/150005977_2/master.m3u8",
    "https://cdn-hls-slicer.zvuk.com/drm/track/116711682_2/master.m3u8",
    "https://cdn-hls-slicer.zvuk.com/drm/track/133269928_2/master.m3u8",
];

/// Amplitude above which a sample counts as content. Shared by the
/// render loop and [`assert_audio_live`] so both agree on what "the
/// engine is producing audio" means.
const SILENCE_FLOOR: f32 = 1.0e-4;
/// Stall timeout before failing on no audio or handover progress.
/// Matches `audio_worker_loop no progress for 10s` and covers live CDN
/// playlist, key-signing, and segment latency.
const ENGINE_PROGRESS_BUDGET: Duration = Duration::from_secs(10);
/// Pause between render blocks while the engine has nothing to hand
/// back, so the loop paces against the network instead of spinning.
const RENDER_POLL: Duration = Duration::from_millis(20);

/// Render until `target_frames` of audio arrive, ticking the queue between
/// blocks. Returns interleaved PCM (`stereo x target_frames`).
///
/// `OfflineBackend::render` has no wall clock and zero-fills dry rings.
/// Unpaced loops measure CDN latency instead of audio after `Queue::seek`.
/// Silent blocks pace the loop until [`ENGINE_PROGRESS_BUDGET`] expires.
async fn render_audio_frames(
    queue: &OfflineQueue<AppPools>,
    target_frames: usize,
    label: &str,
) -> Vec<f32> {
    let channels = usize::from(queue.host().spec().await.channels());
    let block_frames = usize::try_from(queue.host().max_block_frames().get())
        .expect("offline render block fits usize");
    let mut pcm = Vec::with_capacity(target_frames * channels);
    let mut silent_since = None;
    while pcm.len() / channels < target_frames {
        let block = queue.render(block_frames).await;
        let _ = queue.run(move |q| q.tick()).await;
        if block.iter().any(|s| s.abs() > SILENCE_FLOOR) {
            silent_since = None;
            pcm.extend_from_slice(&block);
            continue;
        }
        let since = *silent_since.get_or_insert_with(kithara::platform::time::Instant::now);
        assert!(
            since.elapsed() < ENGINE_PROGRESS_BUDGET,
            "{label}: no audio for {ENGINE_PROGRESS_BUDGET:?} — the audio worker stalled, or \
             no stream was ever started (captured {captured} of {target_frames} frames)",
            captured = pcm.len() / channels
        );
        sleep(RENDER_POLL).await;
    }
    pcm
}

/// Tick the queue and pull render blocks until the named track becomes
/// the current item with a known duration. Bounded by wall clock rather
/// than by an iteration count: a render block costs microseconds here
/// (see [`render_audio_frames`]), so counting blocks bounds nothing.
async fn wait_for_handover(
    queue: &OfflineQueue<AppPools>,
    track_id: kithara::events::TrackId,
    label: &str,
) {
    let block_frames = usize::try_from(queue.host().max_block_frames().get())
        .expect("offline render block fits usize");
    let started = kithara::platform::time::Instant::now();
    loop {
        let _ = queue.run(move |q| q.tick()).await;
        let _ = queue.render(block_frames).await;
        if queue.current().map(|e| e.id) == Some(track_id)
            && queue.duration_seconds().is_some_and(|d| d > 0.0)
        {
            return;
        }
        assert!(
            started.elapsed() < ENGINE_PROGRESS_BUDGET,
            "{label}: track {track_id:?} never became current with known duration within \
             {ENGINE_PROGRESS_BUDGET:?}"
        );
        sleep(RENDER_POLL).await;
    }
}

/// Accepts interleaved stereo PCM as live when RMS and non-trivial sample
/// share exceed thresholds. [`render_audio_frames`] rejects empty blocks; this
/// level check also rejects sparse-click blocks.
fn assert_audio_live(samples: &[f32], label: &str) {
    assert!(
        !samples.is_empty(),
        "{label}: received zero PCM samples — engine never produced audio"
    );
    let mut sum_sq = 0.0_f64;
    let mut nonzero: u32 = 0;
    for &s in samples {
        let s_f = f64::from(s);
        sum_sq += s_f * s_f;
        if s.abs() > SILENCE_FLOOR {
            nonzero = nonzero.saturating_add(1);
        }
    }
    // Cap at u32::MAX so `f64::from(...)` is lossless. A 10 s buffer
    // at 44.1 kHz × stereo is ~882 k samples - far below u32::MAX.
    let total_samples = u32::try_from(samples.len()).unwrap_or(u32::MAX);
    let total = f64::from(total_samples);
    let rms = (sum_sq / total).sqrt();
    let nonzero_ratio = f64::from(nonzero) / total;
    assert!(
        rms >= 0.001 && nonzero_ratio >= 0.3,
        "{label}: silence detected — rms={rms:.5} non_zero_ratio={nonzero_ratio:.3} over \
         {} interleaved samples. The audio worker stalled (HangDetector either fired \
         or the PCM ring is dry).",
        samples.len()
    );
}

/// Plain HLS playlist from `app.yaml` (fMP4 ABR, no AES-128 keyserver).
/// Isolates `HlsVariant` recreate hangs from DRM PKCS7 seams.
///
/// Body of `user_sim_prod_*_multi_track_select_seek_end_hang`. For each track:
/// 1. Select.
/// 2. Capture 10 s of live audio.
/// 3. Seek near-end and capture 10 s more.
///
/// Worker stalls (`HangDetector` panic or dry PCM) fail in
/// [`render_audio_frames`] within [`ENGINE_PROGRESS_BUDGET`].
/// Cached `position_seconds()` can advance during silence, so PCM is truth.
#[kithara_test_utils::kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn run_multi_track_select_seek_end_hang(urls: &[&str], label: &str) {
    /// Allowed gap between published position and landed seek target.
    /// Seeks judged past EOF keep the pre-seek position instead.
    const LANDING_SLACK_S: f64 = 1.0;

    let prod = build_prod_ctx();
    let queue = prod_queue(&prod, None).await;
    let ten_seconds_frames = usize::try_from(queue.host().spec().await.sample_rate.get())
        .expect("offline sample rate fits usize")
        .checked_mul(10)
        .expect("ten-second render frame count fits usize");

    let mut track_ids = Vec::with_capacity(urls.len());
    for url in urls {
        hang_tick!(format!("{label}: append production DRM source"));
        track_ids.push(
            queue
                .run({
                    let source = prod_drm_spec(url, &prod);
                    move |q| q.append(source)
                })
                .await
                .expect("append multi-track production DRM track"),
        );
        hang_reset!();
    }

    use kithara_integration_tests::user_sim::harness::wait_for_loaded;
    wait_for_loaded(&queue, track_ids[0], Duration::from_secs(60))
        .await
        .unwrap_or_else(|e| panic!("{label}[0] load fail: {e}"));

    let rotations: u32 = if track_ids.len() >= 7 { 2 } else { 4 };
    for rotation in 0..rotations {
        hang_tick!(format!("{label}: rotation {rotation}"));
        for (idx, &track_id) in track_ids.iter().enumerate() {
            let ctx = format!("{label} [rot={rotation} idx={idx}]");
            hang_tick!(format!("{ctx}: select {track_id:?}"));

            queue
                .run(move |q| q.select(track_id, Transition::None))
                .await
                .unwrap_or_else(|e| panic!("{ctx} select Err: {e}"));
            hang_reset!();

            wait_for_handover(&queue, track_id, &ctx).await;
            hang_reset!();

            let phase1 = format!("{ctx} phase1 (post-select)");
            let pcm_phase1 = render_audio_frames(&queue, ten_seconds_frames, &phase1).await;
            hang_reset!();
            assert_audio_live(&pcm_phase1, &phase1);

            let duration = queue
                .duration_seconds()
                .expect("duration known after wait_for_handover");
            let target = (duration * 0.90).clamp(0.0, duration);
            queue
                .run(move |q| q.seek(target))
                .await
                .unwrap_or_else(|e| panic!("{ctx} seek Err: {e}"));
            hang_reset!();
            let landed = queue.position_seconds();
            assert!(
                landed.is_some_and(|landed| (landed - target).abs() < LANDING_SLACK_S),
                "{ctx} seek to {target:.2}s of a {duration:.2}s track did not land \
                 (the queue reads {landed:?}) — the reader parked at the end, so there \
                 is no post-seek audio to measure"
            );

            let phase2 = format!("{ctx} phase2 (post-near-end-seek)");
            let pcm_phase2 = render_audio_frames(&queue, ten_seconds_frames, &phase2).await;
            hang_reset!();
            assert_audio_live(&pcm_phase2, &phase2);
        }
    }
    queue.close().await;
}

/// PROD DRM multi-track near-end seek + ABR up-switch hang repro from
/// `app.log` (line 1849: `[HangDetector] audio_worker_loop no progress
/// for 10s`). Mirrors the user's manual GUI flow with prod DRM tracks
/// from `app.yaml`. Codec-agnostic: app.log captured the same hang on
/// `AacLc` and Flac variants on different runs.
#[kithara::test(tokio, multi_thread, timeout(Network))]
async fn user_sim_prod_drm_multi_track_select_seek_end_hang() {
    run_multi_track_select_seek_end_hang(PROD_DRM_PLAYLIST, "prod-drm").await;
}
