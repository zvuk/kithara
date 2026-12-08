#![cfg(not(target_arch = "wasm32"))]

//! Decoder construction must stay bounded when the bytes it reads are
//! withheld, and must surface the stream's typed readiness error rather than a
//! synthetic timeout. Releasing the body restores playback.
//!
//! The WAV header heads segment 0 instead of riding a separate `EXT-X-MAP`
//! init, because the withheld unit has to be the one construction reads: a
//! read never awaits past the unit holding its cursor, so an init leaves
//! construction satisfied by those 44 bytes and the withheld segment asserts
//! nothing: construction with an init returns `Ok` in 0.25 s, while reading
//! the withheld unit spends the 1.5 s blocking-read budget and then fails.
use std::{
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, Ordering},
};

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{Audio, AudioConfig, AudioDecoderConfig},
    decode::DecoderBackend,
    download::{Downloader, DownloaderConfig},
    hls::{Hls, HlsConfig},
    net::{NetOptions, RetryPolicy},
    platform::{
        CancelToken,
        sync::Arc,
        time::{Duration, Instant, WallInstant},
        tokio,
    },
    play::{LoadRefusal, PlayWorker, PlayWorkerConfig, TrackConfig},
    stream::{AudioCodec, ContainerFormat, MediaInfo, Stream, mock::NoopWorkerWake},
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, TestServerHelper, auto,
    bufpool_ext::{Pools, TestPools, pools},
    hls_server::aes128_encryption,
    test_defaults::SawWav,
};
use kithara_test_fixtures::hls_fixtures::{hls_header_boundary, hls_pcm_boundary};
use kithara_test_utils::{test::usdt, wait_until};
use tracing::info;

const SAMPLE_RATE: u32 = 44_100;
const CHANNELS: u16 = 2;
const SEGMENT_SIZE: usize = 32_768;
const SEGMENT_COUNT: usize = 8;

#[kithara::fixture]
fn fixture_config(hls_header_boundary: Vec<u8>, hls_pcm_boundary: Vec<u8>) -> HlsFixtureBuilder {
    let mut media = hls_header_boundary;
    media.extend_from_slice(&hls_pcm_boundary);
    let segment_duration = SawWav {
        sample_rate: SAMPLE_RATE,
        channels: CHANNELS,
        segment_size: SEGMENT_SIZE,
    }
    .segment_duration_secs();
    HlsFixtureBuilder::new()
        .variant_count(1)
        .segments_per_variant(SEGMENT_COUNT)
        .segment_size(SEGMENT_SIZE)
        .segment_duration_secs(segment_duration)
        .custom_data_per_variant(vec![Arc::new(media)])
        .variant_bandwidths(vec![1_000_000])
}

fn audio_config(
    server: &CreatedHls,
    pools: &Pools,
    cancel: &CancelToken,
) -> AudioConfig<Hls<TestPools>> {
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .cache_capacity(NonZeroUsize::new(8).expect("nonzero"))
        .build();
    // Exhaust a withheld body's retries within the five-second construction bound.
    let net = NetOptions::builder()
        .inactivity_timeout(Duration::from_millis(400))
        .retry_policy(
            RetryPolicy::builder()
                .max_retries(2)
                .base_delay(Duration::from_millis(20))
                .max_delay(Duration::from_millis(100))
                .build(),
        )
        .build();
    let hls_config = HlsConfig::for_url(server.master_url())
        .store(store)
        .pools(pools.clone())
        .cancel(cancel.clone())
        .initial_abr_mode(auto(0))
        .downloader(Downloader::new(
            DownloaderConfig::for_client(TestServerHelper::shared_client(net, cancel.child()))
                .runtime(tokio::runtime::Handle::current())
                .build(),
        ))
        .build();
    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .media_info(wav_info)
        .build()
}

#[kithara::test(tokio, native, timeout(Duration::from_secs(15)), hang_timeout_secs(10))]
#[case::symphonia(DecoderBackend::Symphonia; cfg(not(android)))]
#[case::android(platform = android, DecoderBackend::default())]
async fn cold_aes_decoder_opens_with_one_shared_blocking_worker(
    fixture_config: HlsFixtureBuilder,
    #[case] backend: DecoderBackend,
) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("one shared runtime");
    let _trace = usdt::scope();
    let handle = runtime.handle().clone();
    let result = tokio::task::spawn_on(runtime.handle(), async move {
        let helper = TestServerHelper::new().await;
        let server = helper
            .create_hls(fixture_config.encryption(aes128_encryption()))
            .await
            .expect("cold AES fixture");
        let gate = helper.register_segment_gate(server.token(), 0, 0);
        let cancel = CancelToken::never();
        let pools = pools();
        let store = AssetStore::builder(pools.clone())
            .backend(StorageBackend::Memory)
            .build();
        let downloader = Downloader::new(
            DownloaderConfig::for_client(TestServerHelper::shared_client(
                NetOptions::default(),
                cancel.child(),
            ))
            .runtime(handle)
            .build(),
        );
        let stream = HlsConfig::for_url(server.master_url())
            .store(store)
            .pools(pools.clone())
            .cancel(cancel.clone())
            .initial_abr_mode(auto(0))
            .downloader(downloader)
            .build();
        // Start the withheld fetch before decoder construction can occupy the worker.
        let fetcher = Stream::<Hls<TestPools>>::new(stream.clone())
            .await
            .expect("fetch-only stream");
        wait_until(Duration::from_secs(2), "withheld AES GET", || {
            gate.requested() > 0
        })
        .await
        .expect("fetch reached its gate before decoder construction");
        let config = AudioConfig::<Hls<TestPools>>::for_stream(stream)
            .media_info(
                MediaInfo::builder()
                    .codec(AudioCodec::Pcm)
                    .container(ContainerFormat::Wav)
                    .build(),
            )
            .decoder(AudioDecoderConfig::builder().backend(backend).build())
            .build();
        let body_released = AtomicBool::new(false);
        let opened = kithara::platform::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                Audio::prepare(config, Arc::new(NoopWorkerWake), pools),
                async {
                    wait_until(
                        Duration::from_secs(2),
                        "decoder probe entered the blocking worker",
                        || !usdt::events_of("stream_probe_entered").is_empty(),
                    )
                    .await?;
                    assert!(gate.requested() > 0);
                    gate.release();
                    body_released.store(true, Ordering::Release);
                    Ok::<_, String>(())
                },
            )
        })
        .await;
        cancel.cancel();
        drop(fetcher);
        assert_eq!(usdt::events_of("stream_probe_entered").len(), 1);
        assert!(
            body_released.load(Ordering::Acquire),
            "body was released after the decoder occupied the worker"
        );
        let (audio, released) = opened
            .expect("commit/decrypt must run while the lone blocking worker waits for AES bytes");
        released.expect("decoder probe held the blocking worker before the body was released");
        let audio = audio.expect("cold AES decoder");
        assert_eq!(audio.spec().sample_rate.get(), SAMPLE_RATE);
        assert_eq!(audio.spec().channels(), CHANNELS);
    })
    .await;
    runtime.shutdown_background();
    result.expect("dedicated AES runtime task");
}

#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Duration::from_secs(30)),
    tracing("kithara_audio=info,kithara_hls=info,kithara_stream=info")
)]
async fn audio_new_is_bounded_when_first_segment_withheld(fixture_config: HlsFixtureBuilder) {
    let helper = TestServerHelper::new().await;
    let server = helper
        .create_hls(fixture_config)
        .await
        .expect("create HLS fixture");
    let _gate = helper.register_segment_gate(server.token(), 0, 0);
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let started = WallInstant::now();
    let result = kithara_integration_tests::mock::load_audio(
        &worker,
        (
            audio_config(&server, &pools, &cancel),
            TrackConfig::default(),
        ),
    )
    .await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "opening must be bounded while media is withheld: {elapsed:?}"
    );
    let Some(LoadRefusal::Open(err)) = result.err() else {
        panic!("construction reads the withheld segment it opens in");
    };
    let message = err.to_string();
    info!(?elapsed, %message, error_class = ?err.classify(), "PlayWorker::load failed");
    let lower = message.to_ascii_lowercase();
    assert!(
        lower.contains("not ready") || lower.contains("wait budget"),
        "opening must preserve the stream readiness error: {message}"
    );
    assert!(
        !lower.contains("timed out") && !lower.contains("timeout"),
        "a source wait must not become a synthetic timeout: {message}"
    );
}

#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Duration::from_secs(30)),
    tracing("kithara_audio=info,kithara_hls=info,kithara_stream=info")
)]
async fn audio_new_succeeds_when_first_segment_released_during_probe(
    fixture_config: HlsFixtureBuilder,
) {
    let helper = TestServerHelper::new().await;
    let server = helper
        .create_hls(fixture_config)
        .await
        .expect("create HLS fixture");
    let gate = helper.register_segment_gate(server.token(), 0, 0);
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    // Release the body when its GET reaches the gate.
    let release_gate = gate.clone();
    let releaser = tokio::task::spawn(async move {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if release_gate.requested() > 0 {
                release_gate.release();
                return;
            }
            assert!(
                Instant::now() < deadline,
                "withheld GET never reached the gate"
            );
            tokio::task::yield_now().await;
        }
    });

    let result = kithara_integration_tests::mock::load_audio(
        &worker,
        (
            audio_config(&server, &pools, &cancel),
            TrackConfig::default(),
        ),
    )
    .await;
    releaser.await.expect("releaser joins");

    assert!(
        result.is_ok(),
        "PlayWorker::load must succeed once the slow first segment arrives, got {:?}",
        result.err().map(|e| e.to_string())
    );
}
