#![forbid(unsafe_code)]

use std::num::NonZeroUsize;

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::AudioEvent,
    decode::DecoderBackend,
    host::HostConfig,
    platform::time::{self, Duration},
    play::{PlayWorker, PlayWorkerConfig, ResourceConfig, ResourceSrc},
    queue::{Queue, QueueConfig, TrackSource, Transition},
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper,
    event::TestEvent,
    fixture_protocol::DelayRule,
    kithara,
    offline::{OfflineQueue, QueueTicker, RENDER_PACE},
    waits::{wait_for_loader_done, wait_for_position_at_least},
};
use kithara_test_utils::{bufpool::pools, temp_dir};
use url::Url;

const VARIANT_COUNT: usize = 3;
const SEGMENT_COUNT: usize = 40;

#[kithara::test(tokio, multi_thread, timeout(Heavy))]
#[case::symphonia(platform = not(android), DecoderBackend::Symphonia)]
#[case::apple(platform = apple, DecoderBackend::Apple)]
#[case::android(platform = android, DecoderBackend::Android)]
async fn cold_seek_far_segment_hls_offline(
    #[case] backend: DecoderBackend,
    #[future(awt)] cold_hls: (TestServerHelper, Url),
) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend).await;

    let (helper, master) = cold_hls;

    let temp = temp_dir();
    let store = AssetStore::builder(pools())
        .backend(StorageBackend::Memory)
        .cache_capacity(
            NonZeroUsize::new(VARIANT_COUNT * (SEGMENT_COUNT + 2))
                .expect("all fixture segments, init, and muxed tail"),
        )
        .build();
    let downloader = helper.modeled_downloader();

    let player = kithara::play::ResourcePrep::builder()
        .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
        .build();
    let queue = OfflineQueue::paced(
        HostConfig::offline(pools()).build(),
        Queue::new(QueueConfig::builder().prep(player).build()),
        RENDER_PACE,
    )
    .await
    .expect("create product offline queue");

    let queue_for_tick = queue.control();
    let mut tick_handle = QueueTicker::spawn(queue_for_tick, Duration::from_millis(16));

    let cfg =
        ResourceConfig::for_src(ResourceSrc::parse(master.as_str()).expect("valid master URL"))
            .downloader(downloader.clone())
            .store(store)
            .decoder(
                kithara::audio::AudioDecoderConfig::builder()
                    .backend(backend)
                    .build(),
            )
            .build();
    let source = TrackSource::Config(Box::new(cfg));

    let id = queue
        .run(move |q| q.append(source))
        .await
        .expect("append synthetic HLS track");
    wait_for_loader_done(&queue, id, Duration::from_secs(30))
        .await
        .unwrap_or_else(|e| panic!("load: {e}"));

    queue
        .run(move |q| q.select(id, Transition::None))
        .await
        .expect("select");
    queue.run(kithara::queue::QueueControl::play).await;

    let pos_before = wait_for_position_at_least(&queue, 1.5, Duration::from_secs(20))
        .await
        .expect("track never played past 1.5s");
    eprintln!("[offline] pre-seek pos={pos_before:.3}s");

    let mut events = queue.subscribe();

    let seek_target = 120.0;
    queue
        .run(move |q| q.seek(seek_target))
        .await
        .expect("seek accepted");
    eprintln!("[offline] seek issued target={seek_target:.1}s (of 160s)");

    // Wait on the real playback-progress state: the audio pipeline emits
    // `PlaybackProgress { position_ms }` as committed PCM output advances. The
    // seek landed once that committed position passes the target. The tick task
    // pumps `position_seconds`; if it panics (hang reproduced) the watchdog
    // branch below reports it. `time::timeout` is only a safety deadline here.
    let mut confirmed = false;
    while !tick_handle.is_finished() {
        match time::timeout(Duration::from_secs(60), events.recv())
            .await
            .map(|r| r.map(|env| env.event))
        {
            Ok(Ok(TestEvent::Audio(AudioEvent::PlaybackProgress { position_ms, .. }))) => {
                let pos_secs = Duration::from_millis(position_ms).as_secs_f64();
                if pos_secs > seek_target + 0.5 {
                    confirmed = true;
                    break;
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }

    if tick_handle.is_finished() {
        match tick_handle.join().await {
            Ok(()) => panic!("tick task exited without panic"),
            Err(e) => panic!("seek watchdog panicked — HANG REPRODUCED: {e}"),
        }
    }

    assert!(
        confirmed,
        "cold seek to {seek_target:.2}s never advanced past target \
         (pos_before={pos_before:.2}, last={:?}) — silent hang",
        queue.position_seconds(),
    );

    tick_handle.stop().await;
    queue.close().await;
    drop(downloader);
    drop(temp);
}

#[kithara::fixture]
async fn cold_hls() -> (TestServerHelper, Url) {
    let helper = TestServerHelper::new().await;
    let builder = HlsFixtureBuilder::new()
        .variant_count(VARIANT_COUNT)
        .segments_per_variant(SEGMENT_COUNT)
        .segment_duration_secs(4.0)
        .variant_bandwidths(vec![1_280_000, 2_560_000, 5_120_000])
        .packaged_audio_aac_lc(44_100, 2)
        .push_delay_rule(DelayRule {
            delay_ms: 200,
            ..DelayRule::default()
        });
    let created = helper
        .create_hls(builder)
        .await
        .expect("create long HLS fixture");
    let master = created.master_url();
    (helper, master)
}

#[cfg(not(target_arch = "wasm32"))]
mod continuity {
    use std::num::{NonZeroU32, NonZeroUsize};

    use kithara::{
        assets::{AssetStore, StorageBackend},
        audio::AudioEvent,
        decode::DecoderBackend,
        effects::{Ceiling, LimiterConfig},
        events::{EventReceiver, TryRecvError},
        host::{HostConfig, HostSettings},
        platform::time::{self, Duration, WallInstant},
        play::{ResourceConfig, ResourceSrc},
        signal::{AudioSpec, SegmentId},
    };
    use kithara_integration_tests::{
        HlsFixtureBuilder, SegmentGateHandle, TestServerHelper,
        fixture_protocol::DelayRule,
        kithara,
        offline::{LOCAL_LOAD_DEADLINE, OfflinePlayer, OfflinePlayerOptions},
        output_continuity::CONTINUITY_BLOCK_FRAMES,
        phase_continuity::{CHANNELS, FREQ_HZ, SAMPLE_RATE},
        waits::render_until_position,
    };
    use kithara_test_fixtures::signal::rms;
    use kithara_test_utils::{
        bufpool::pools,
        pcm_oracle::{ContinuityOracle, OracleProfile},
    };
    use url::Url;

    const SINE_SEGMENT_COUNT: usize = 30;
    const COLD_SEEK_SEGMENT: usize = 22;

    struct GateRelease(SegmentGateHandle);
    impl Drop for GateRelease {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    #[kithara::fixture]
    async fn cold_sine_hls() -> (TestServerHelper, Url, SegmentGateHandle) {
        let helper = TestServerHelper::new().await;
        let builder = HlsFixtureBuilder::new()
            .variant_count(1)
            .segments_per_variant(SINE_SEGMENT_COUNT)
            .segment_duration_secs(2.0)
            .variant_bandwidths(vec![1_280_000])
            .packaged_audio_sine_aac_lc(SAMPLE_RATE, CHANNELS, FREQ_HZ)
            .packaged_audio_bit_rate(Some(320_000))
            .push_delay_rule(DelayRule {
                segment_gte: Some(20),
                delay_ms: 200,
                ..DelayRule::default()
            });
        let created = helper
            .create_hls(builder)
            .await
            .expect("create cold sine HLS fixture");
        let gate = helper.register_segment_gate(created.token(), 0, COLD_SEEK_SEGMENT);
        (helper, created.master_url(), gate)
    }

    async fn capture_block(player: &OfflinePlayer, spec: AudioSpec, pcm: &mut Vec<f32>) {
        let block = player.render(CONTINUITY_BLOCK_FRAMES).await;
        assert_eq!(
            block.len(),
            CONTINUITY_BLOCK_FRAMES * usize::from(spec.channels()),
            "render must return every frame of the block"
        );
        pcm.extend_from_slice(&block);
    }

    fn consumed_mark(player: &OfflinePlayer) -> Option<(SegmentId, u64, Duration)> {
        player.deck_snapshot().slots.iter().find_map(|slot| {
            let mark = slot.mark.filter(|mark| mark.lane.frame > 0)?;
            Some((mark.lane.segment, mark.lane.frame, mark.position))
        })
    }

    fn drain_seek_completion(events: &mut EventReceiver<AudioEvent>, done: &mut Option<Duration>) {
        loop {
            match events.try_recv().map(|envelope| envelope.event) {
                Ok(AudioEvent::SeekComplete { position }) => *done = Some(position),
                Ok(AudioEvent::SeekRejected { target }) => panic!("seek to {target:?} rejected"),
                Ok(AudioEvent::TrackFailed { failure }) => panic!("track failed: {failure:?}"),
                Ok(_) => {}
                Err(TryRecvError::Empty) => return,
                Err(error) => panic!("seek event stream lost events: {error}"),
            }
        }
    }

    fn assert_active_context(pcm: &[f32], spec: AudioSpec, label: &str) {
        const ACTIVE_RMS: f32 = 0.017_782_8;

        let channels = usize::from(spec.channels());
        for channel in 0..channels {
            let samples: Vec<f32> = pcm
                .iter()
                .skip(channel)
                .step_by(channels)
                .copied()
                .collect();
            let level = rms(&samples);
            assert!(
                level > ACTIVE_RMS,
                "{label}: channel {channel} context RMS {level} is not above -35 dBFS"
            );
        }
    }

    async fn open_capture_player(
        helper: &TestServerHelper,
        master: Url,
        backend: DecoderBackend,
    ) -> OfflinePlayer {
        let store = AssetStore::builder(pools())
            .backend(StorageBackend::Memory)
            .cache_capacity(
                NonZeroUsize::new(SINE_SEGMENT_COUNT + 2).expect("all fixture segments and init"),
            )
            .build();
        let config = ResourceConfig::for_src(ResourceSrc::Url(master))
            .downloader(helper.modeled_downloader())
            .store(store)
            .decoder(
                kithara::audio::AudioDecoderConfig::builder()
                    .backend(backend)
                    .build(),
            )
            .build();
        let mut player = OfflinePlayer::with_options(
            OfflinePlayerOptions::builder()
                .block_on_underrun(true)
                .crossfade_duration(0.0)
                .build(),
            HostConfig::offline(pools())
                .settings(
                    HostSettings::builder()
                        .sample_rate(NonZeroU32::new(SAMPLE_RATE).expect("sample rate is non-zero"))
                        .build(),
                )
                .limiter(LimiterConfig::builder().ceiling(Ceiling::MAX).build())
                .build(),
        )
        .await;
        player
            .set_volume(0.9)
            .await
            .expect("the player takes the volume");
        let id = player.load_config(config).await;
        player
            .render_until_current(
                id,
                CONTINUITY_BLOCK_FRAMES,
                WallInstant::now() + LOCAL_LOAD_DEADLINE,
            )
            .await;
        render_until_position(&mut player, 16, 0.5, CONTINUITY_BLOCK_FRAMES, 5_000).await;
        player
    }

    #[kithara::test(tokio, multi_thread, native, timeout(Heavy))]
    #[case::symphonia(platform = not(android), DecoderBackend::Symphonia)]
    #[case::apple(platform = apple, DecoderBackend::Apple)]
    #[case::android(platform = android, DecoderBackend::Android)]
    async fn cold_seek_far_segment_keeps_pcm_continuity(
        #[case] backend: DecoderBackend,
        #[future(awt)] cold_sine_hls: (TestServerHelper, Url, SegmentGateHandle),
    ) {
        const SEEK_TARGET_SECS: f64 = 45.0;
        const LANDING_TOLERANCE_SECS: f64 = 0.25;
        const CONTEXT_BLOCKS: usize = 24;
        const LANDING_BUDGET_BLOCKS: usize = 860;

        #[cfg(any(target_os = "macos", target_os = "ios"))]
        kithara_integration_tests::apple_warmup::warm_if_apple(backend).await;

        let (helper, master, gate) = cold_sine_hls;
        let _release = GateRelease(gate.clone());
        let player = open_capture_player(&helper, master, backend).await;
        let spec = player.host().spec().await;
        let channels = usize::from(spec.channels());
        let context = spec
            .frames_for(Duration::from_millis(30))
            .expect("context window fits frames")
            .get()
            * channels;

        let start = player.host().position();
        let mut pcm = Vec::new();
        for _ in 0..CONTEXT_BLOCKS {
            capture_block(&player, spec, &mut pcm).await;
        }
        assert_active_context(&pcm[pcm.len() - context..], spec, "before seek");
        let (before, _, position) = consumed_mark(&player).expect("consumed PCM before seek");
        assert!(
            position.as_secs_f64() < SEEK_TARGET_SECS / 2.0,
            "seek target must be far from {position:?}"
        );
        let mut events = player.player().subscribe::<AudioEvent>();
        let mut completed = None;
        let requested_before_seek = gate.requested();
        player.seek(SEEK_TARGET_SECS).await;
        let held = gate.clone();
        let waiter = kithara::platform::tokio::task::spawn(async move {
            let release = GateRelease(held);
            let parked = time::timeout(LOCAL_LOAD_DEADLINE, async {
                while release.0.requested() == 0 {
                    time::sleep(Duration::from_millis(1)).await;
                }
                release.0.requested()
            })
            .await;
            drop(release);
            parked.expect("seek target requested within the load deadline")
        });
        let mut landed = None;
        for _ in 0..LANDING_BUDGET_BLOCKS {
            capture_block(&player, spec, &mut pcm).await;
            drain_seek_completion(&mut events, &mut completed);
            landed = consumed_mark(&player).filter(|mark| mark.0 > before);
            if landed.is_some() && completed.is_some() {
                break;
            }
        }
        let parked = waiter.await.expect("withheld seek-target waiter");
        if requested_before_seek == 0 {
            assert!(
                parked > 0,
                "seek requested withheld segment {COLD_SEEK_SEGMENT}"
            );
        } else {
            assert!(
                parked >= requested_before_seek,
                "pre-seek withheld request must remain visible: {requested_before_seek} -> {parked}"
            );
        }
        let completed = completed.expect("SeekComplete inside the capture");
        let (segment, played, position) =
            landed.expect("consumed post-seek PCM inside the capture");
        let played_time = spec.duration_for(played).expect("played frames fit time");
        let entry = position.saturating_sub(played_time).as_secs_f64();
        for (witness, seconds) in [("event", completed.as_secs_f64()), ("mark", entry)] {
            assert!(
                (seconds - SEEK_TARGET_SECS).abs() <= LANDING_TOLERANCE_SECS,
                "{witness} landing {seconds:.3}s misses {SEEK_TARGET_SECS:.3}s"
            );
        }

        for _ in 0..CONTEXT_BLOCKS {
            capture_block(&player, spec, &mut pcm).await;
        }
        drain_seek_completion(&mut events, &mut None);
        let (after, advanced, _) = consumed_mark(&player).expect("consumed PCM after seek");
        assert_eq!(after, segment, "the sought segment keeps playing");
        assert!(advanced > played, "post-seek PCM must advance");
        assert!(
            player.position() > SEEK_TARGET_SECS,
            "queue position {} must pass the seek target",
            player.position()
        );
        assert_active_context(&pcm[pcm.len() - context..], spec, "after seek");

        let rendered = player.host().position() - start;
        assert_eq!(
            u64::try_from(pcm.len() / channels).expect("frames fit u64"),
            rendered,
            "capture must hold every rendered frame"
        );
        assert_eq!(player.host().spec().await, spec, "output format changed");
        drop(events);
        player.close().await;
        ContinuityOracle::check(
            OracleProfile::StreamingRealworld,
            &pcm,
            spec.channels(),
            spec.sample_rate.get(),
        )
        .assert_clean("cold_seek");
    }
}
