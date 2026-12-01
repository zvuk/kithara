#![cfg(not(target_arch = "wasm32"))]

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{Audio, AudioConfig, AudioRead, ReadOutcome},
    hls::{AbrMode, Hls, HlsConfig},
    platform::{
        CancelToken,
        sync::Arc,
        time::{Duration, timeout},
        tokio,
    },
    stream::{AudioCodec, ContainerFormat, MediaInfo, Stream, mock::NoopWorkerWake},
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper, aes128_encryption,
    bufpool_ext::{TestPools, pools},
    hls_fixture::create_test_downloader,
};
use kithara_test_fixtures::hls_fixtures::{hls_header_boundary, hls_pcm_boundary};
use kithara_test_utils::{TestTempDir, test::usdt};

#[kithara::test(native, flash(false), timeout(Duration::from_secs(30)))]
#[case::plain(false)]
#[case::encrypted(true)]
fn cold_audio_open_with_one_blocking_worker(
    #[case] encrypted: bool,
    hls_header_boundary: Vec<u8>,
    hls_pcm_boundary: Vec<u8>,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .expect("one blocking worker runtime");
    let cancel = CancelToken::never();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        runtime.block_on(async {
            timeout(Duration::from_secs(5), async {
                let helper = TestServerHelper::new().await;
                let mut bytes = hls_header_boundary;
                bytes.extend_from_slice(&hls_pcm_boundary);
                let fixture = HlsFixtureBuilder::new()
                    .variant_count(1)
                    .segments_per_variant(2)
                    .segment_size(bytes.len())
                    .segment_duration_secs(1.0)
                    .custom_data_per_variant(vec![Arc::new(bytes)])
                    .variant_bandwidths(vec![1_000_000]);
                let fixture = if encrypted {
                    fixture.encryption(aes128_encryption())
                } else {
                    fixture
                };
                let created = helper.create_hls(fixture).await.expect("cold HLS fixture");
                let gate = helper.register_segment_gate(created.token(), 0, 0);
                let directory = TestTempDir::new();
                let pools = pools();
                let config = HlsConfig::for_url(created.master_url())
                    .pools(pools.clone())
                    .cancel(cancel.clone())
                    .initial_abr_mode(AbrMode::manual(0))
                    .downloader(create_test_downloader())
                    .store(
                        AssetStore::builder(pools.clone())
                            .backend(StorageBackend::Disk {
                                root: directory.path().into(),
                            })
                            .build(),
                    )
                    .build();
                let media_info = MediaInfo::builder()
                    .maybe_codec(Some(AudioCodec::Pcm))
                    .maybe_container(Some(ContainerFormat::Wav))
                    .build();
                let config = AudioConfig::<Hls<TestPools>>::for_stream(config)
                    .media_info(media_info)
                    .build();
                let scope = usdt::scope();
                let open = Audio::<Stream<Hls<TestPools>>>::prepare(
                    config,
                    Arc::new(NoopWorkerWake),
                    pools,
                );
                let release = async {
                    scope
                        .wait_for(|events| {
                            events
                                .iter()
                                .any(|event| event.probe == "construction_wait_parked")
                        })
                        .await;
                    gate.release();
                };
                let (opened, ()) = tokio::join!(open, release);
                let mut audio = opened.expect("decoder opens while sharing one blocking worker");
                let read = tokio::task::spawn_blocking(move || {
                    let mut samples = [0.0; 128];
                    AudioRead::read(&mut audio, &mut samples)
                })
                .await
                .expect("read first decoded frames");
                assert!(
                    matches!(read, Ok(ReadOutcome::Frames { .. })),
                    "cold open produced no frames: {read:?}"
                );
                let writes = scope.events_of("segment_body_written");
                drop(scope);
                assert!(!writes.is_empty(), "the disk segment was written");
                let runtime_thread = kithara::platform::thread::current().id();
                assert!(
                    writes.iter().all(|write| write.thread != runtime_thread),
                    "disk body writes ran on Tokio"
                );
            })
            .await
        })
    }));
    cancel.cancel();
    runtime.shutdown_background();
    let result = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    assert!(
        result.is_ok(),
        "cold open depends on its decoder's blocking pool"
    );
}
