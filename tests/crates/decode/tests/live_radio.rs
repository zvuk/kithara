#![cfg(any(target_os = "macos", target_os = "ios"))]

use ::kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioDecoderConfig, ReadOutcome},
    decode::{DecoderBackend, GaplessMode},
    download::{Downloader, DownloaderConfig},
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken,
        time::{self, Duration},
    },
    play::{Resource, ResourceConfig, ResourceSrc},
    stream::ContainerFormat,
    worker::Wake,
};
use kithara_integration_tests::{bufpool_ext::pools, hls_fixture::live::LiveRadio};
use kithara_test_utils::kithara;

#[kithara::test(platform = apple, tokio, multi_thread, timeout(Duration::from_secs(30)))]
#[case::adts_apple(ContainerFormat::Adts, DecoderBackend::Apple)]
#[case::transport_apple(ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::adts_symphonia(ContainerFormat::Adts, DecoderBackend::Symphonia)]
async fn radio_keeps_producing_pcm_after_the_first_live_window(
    #[case] container: ContainerFormat,
    #[case] backend: DecoderBackend,
) {
    let radio = LiveRadio::new(false, container).await;
    let pools = pools();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(HttpClient::new(
            NetOptions::default(),
            pools.clone(),
            CancelToken::never(),
        ))
        .runtime(::kithara::platform::tokio::runtime::Handle::current())
        .build(),
    );
    let config: ResourceConfig<kithara_integration_tests::bufpool_ext::TestPools> =
        ResourceConfig::for_src(ResourceSrc::parse(radio.url().as_str()).expect("URL"))
            .store(
                AssetStore::builder(pools.clone())
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .downloader(downloader)
            .decoder(
                AudioDecoderConfig::builder()
                    .backend(backend)
                    .gapless_mode(GaplessMode::Disabled)
                    .build(),
            )
            .build();
    let mut resource = Resource::open(config, Wake::default(), pools)
        .await
        .expect("live radio resource");
    assert_eq!(resource.duration(), None);
    let mut peak = 0.0_f32;
    let mut buffer = [0.0_f32; 4096];
    for first in 0..6 {
        radio.advance(first);
        let target = Duration::from_secs(first as u64 + 2);
        while resource.position() < target {
            match resource.read(&mut buffer).expect("radio PCM") {
                ReadOutcome::Frames { .. } => {
                    for sample in buffer {
                        assert!(sample.is_finite());
                        peak = peak.max(sample.abs());
                    }
                }
                ReadOutcome::Pending { .. } => time::sleep(Duration::from_millis(5)).await,
                ReadOutcome::Eof { .. } => panic!("a live window is not the end of radio"),
            }
        }
    }
    assert!(peak > 0.1, "radio decoded authored audio");
    assert!(resource.position() >= Duration::from_secs(7));
    assert_eq!(resource.duration(), None);
}
