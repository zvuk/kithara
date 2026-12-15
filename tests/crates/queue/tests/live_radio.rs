#![cfg(not(any(target_arch = "wasm32", target_os = "android")))]

use ::kithara::{
    assets::{AssetSource, AssetStore, StorageBackend},
    audio::AudioDecoderConfig,
    decode::{DecoderBackend, GaplessMode},
    download::{Downloader, DownloaderConfig},
    hls::Hls,
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken,
        time::{self, Duration, Instant},
    },
    play::{ResourceConfig, ResourceSrc},
    queue::{QueueControl, TrackSource, Transition},
    stream::{AudioCodec, ContainerFormat},
};
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    hls_fixture::{assets::cached_files, live::LiveRadio},
    offline::{OfflinePlayer, OfflinePlayerOptions},
};
use kithara_test_fixtures::signal::rms;
use kithara_test_utils::{TestTempDir, kithara};
use num_traits::ToPrimitive;

async fn block(player: &OfflinePlayer) -> Vec<f32> {
    const FRAMES: usize = 1024;

    let started = Instant::now();
    let pcm = player.render(FRAMES).await;
    time::sleep(
        Duration::from_secs_f64(FRAMES.to_f64().expect("block frames") / 44_100.0)
            .saturating_sub(started.elapsed()),
    )
    .await;
    pcm
}

#[kithara::test(tokio, multi_thread, timeout(Long))]
#[case::adts_symphonia(platform = not(android), false, AudioCodec::AacLc, ContainerFormat::Adts, DecoderBackend::Symphonia)]
#[case::adts_apple(platform = apple, false, AudioCodec::AacLc, ContainerFormat::Adts, DecoderBackend::Apple)]
#[case::ts_lc_symphonia(platform = not(android), false, AudioCodec::AacLc, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_lc_apple(platform = apple, false, AudioCodec::AacLc, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::ts_he_symphonia(platform = not(android), true, AudioCodec::AacHe, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_he_apple(platform = apple, true, AudioCodec::AacHe, ContainerFormat::MpegTs, DecoderBackend::Apple)]
#[case::ts_hev2_symphonia(platform = not(android), true, AudioCodec::AacHeV2, ContainerFormat::MpegTs, DecoderBackend::Symphonia)]
#[case::ts_hev2_apple(platform = apple, true, AudioCodec::AacHeV2, ContainerFormat::MpegTs, DecoderBackend::Apple)]
async fn live_radio_pause_survives_refresh_and_station_switch(
    #[case] fixed_sequence: bool,
    #[case] codec: AudioCodec,
    #[case] container: ContainerFormat,
    #[case] backend: DecoderBackend,
) {
    let radio = LiveRadio::with_codec(fixed_sequence, codec, container).await;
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
    let directory = TestTempDir::new();
    let store = AssetStore::builder(pools)
        .backend(StorageBackend::Disk {
            root: directory.path().into(),
        })
        .build();
    let station = |url: url::Url| -> ResourceConfig<TestPools> {
        ResourceConfig::for_src(ResourceSrc::parse(url.as_str()).expect("radio URL"))
            .store(store.clone())
            .downloader(downloader.clone())
            .decoder(
                AudioDecoderConfig::builder()
                    .backend(backend)
                    .gapless_mode(GaplessMode::Disabled)
                    .build(),
            )
            .build()
    };
    let player = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .crossfade_duration(0.0)
            .build(),
        44_100,
    )
    .await;
    let id = player.load_config(station(radio.url())).await;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut sounding_past_window = false;
    while player.position() < 4.0 {
        assert!(Instant::now() < deadline);
        radio.advance(player.position().floor().to_usize().expect("live position"));
        let pcm = block(&player).await;
        if player.position() > 3.0 && rms(&pcm) > 0.01 {
            sounding_past_window = true;
        }
    }
    assert!(sounding_past_window);
    assert_eq!(player.player().current().map(|track| track.id), Some(id));
    player.with_queue(QueueControl::pause).await;
    for _ in 0..4 {
        block(&player).await;
    }
    assert_eq!(player.player().rate(), 0.0);
    let paused = player.position();
    radio.advance(4);
    let deadline = Instant::now() + Duration::from_secs(3);
    while radio.served_window() < 4 {
        assert!(Instant::now() < deadline);
        assert_eq!(rms(&block(&player).await), 0.0);
        assert_eq!(player.player().rate(), 0.0);
        assert_eq!(player.position(), paused);
    }
    for _ in 0..8 {
        assert_eq!(rms(&block(&player).await), 0.0);
        assert_eq!(player.player().rate(), 0.0);
        assert_eq!(player.position(), paused);
    }
    player.with_queue(QueueControl::play).await;
    let deadline = Instant::now() + Duration::from_secs(3);
    while player.position() < paused + 0.2 {
        assert!(Instant::now() < deadline);
        block(&player).await;
    }
    assert!(rms(&block(&player).await) > 0.01);
    assert_eq!(player.player().rate(), 1.0);

    let next_radio = LiveRadio::with_codec(false, codec, container).await;
    let next_config = station(next_radio.url());
    let next = player
        .with_queue(|queue| {
            queue
                .append(TrackSource::from(next_config))
                .expect("append next station")
        })
        .await;
    player
        .with_queue(move |queue| queue.select(next, Transition::Crossfade))
        .await
        .expect("switch station");
    let deadline = Instant::now() + Duration::from_secs(3);
    while player.player().current().map(|track| track.id) != Some(next) {
        assert!(Instant::now() < deadline);
        block(&player).await;
    }
    let mut peak = 0.0_f32;
    for _ in 0..8 {
        peak = peak.max(rms(&block(&player).await));
    }
    assert!(peak > 0.01);
    assert_eq!(player.player().current().map(|track| track.id), Some(next));
    assert_eq!(next_radio.master_requests(), 1);
    assert!(
        next_radio.segment_requests() > 0,
        "the selected station supplies encoded audio"
    );
    player.close().await;
    store.checkpoint().expect("disk checkpoint");
    for url in [radio.url(), next_radio.url()] {
        let scope = store
            .scope::<Hls<TestPools>>(&AssetSource::Remote {
                url,
                discriminator: None,
            })
            .expect("station scope");
        let files = cached_files(&scope, directory.path()).expect("station cache inventory");
        assert!(
            files.is_empty(),
            "live station left disk resources: {files:?}"
        );
    }
}
