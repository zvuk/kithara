use std::num::NonZeroUsize;

use kithara::{
    self,
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioControl, AudioRead, ReadOutcome},
    decode::DecoderBackend,
    download::{Downloader, DownloaderConfig},
    hls::{Hls, HlsConfig},
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken, thread,
        time::Duration,
        tokio::{runtime::Handle, task::spawn_blocking},
    },
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
    stream::Stream,
};
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    mock::{LaneAudio, with_blocking_reads},
    reads::blocking_audio,
};
use kithara_test_fixtures::integration_fixtures::origin_tone;
use url::Url;

use super::origin::{Origin, SAMPLE_RATE, TONE_HZ, assert_carries_the_tone};

const PRIMING_SKIP_FRAMES: usize = 4_800;
const READ_FRAMES: usize = 44_100;
const READ_BUF_SAMPLES: usize = 4_096;

#[kithara::test(tokio, flash(false), timeout(Duration::from_secs(60)))]
async fn the_production_client_plays_the_stopped_broadcast(origin_tone: Vec<f32>) {
    assert_plays_stopped_broadcast(origin_tone, |client| {
        Downloader::new(
            DownloaderConfig::for_client(client)
                .runtime(Handle::current())
                .build(),
        )
    })
    .await;
}

/// Keep the current-thread Tokio downloader runtime free while synchronous
/// reads drain segments past segment 0 on the blocking pool.
#[kithara::test(tokio, flash(false), timeout(Duration::from_secs(60)))]
async fn the_production_client_plays_the_stopped_broadcast_while_tail_segments_fetch(
    origin_tone: Vec<f32>,
) {
    assert_plays_stopped_broadcast(origin_tone, |client| {
        Downloader::new(
            DownloaderConfig::for_client(client)
                .runtime(Handle::current())
                .max_concurrent(1)
                .demand_throttle(Duration::from_millis(25))
                .build(),
        )
    })
    .await;
}

async fn assert_plays_stopped_broadcast(
    origin_tone: Vec<f32>,
    build_downloader: impl FnOnce(HttpClient) -> Downloader,
) {
    const SEGMENTS: u64 = 4;

    let origin = Origin::start(origin_tone);
    origin.advance_to(SEGMENTS).await;
    let origin = spawn_blocking(move || {
        origin.handle.stop();
        origin
    })
    .await
    .expect("broadcast drain task completes");

    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .cache_capacity(NonZeroUsize::new(32).expect("nonzero"))
        .build();
    let master = Url::parse(origin.handle.url()).expect("the handle reports a URL");
    let client = HttpClient::new(NetOptions::default(), pools.clone(), CancelToken::never());
    let downloader = build_downloader(client);
    let hls_config = HlsConfig::for_url(master)
        .downloader(downloader)
        .store(store)
        .pools(pools.clone())
        .cancel(CancelToken::never())
        .build();
    let audio_config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .decoder(
            kithara::audio::AudioDecoderConfig::builder()
                .backend(DecoderBackend::Symphonia)
                .build(),
        )
        .build();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());

    let audio = kithara_integration_tests::mock::load_audio(
        &worker,
        (audio_config, TrackConfig::default()),
    )
    .await
    .expect("open the stopped broadcast as HLS");

    let channels = usize::from(audio.spec().channels());
    let (_audio, left) = blocking_audio(with_blocking_reads(audio), move |audio| {
        audio.preload().expect("preload the VOD tail");
        read_left_channel(audio, (PRIMING_SKIP_FRAMES + READ_FRAMES) * channels)
    })
    .await;

    assert!(
        left.len() >= PRIMING_SKIP_FRAMES + READ_FRAMES,
        "the client must play past the encoder's priming, got {} frames",
        left.len()
    );
    assert_carries_the_tone(
        &left[PRIMING_SKIP_FRAMES..],
        TONE_HZ,
        SAMPLE_RATE,
        "the client's PCM",
    );
}

fn read_left_channel(
    audio: &mut LaneAudio<Stream<Hls<TestPools>>, TestPools>,
    samples: usize,
) -> Vec<f32> {
    let channels = usize::from(audio.spec().channels());
    let mut buf = vec![0.0f32; READ_BUF_SAMPLES];
    let mut left = Vec::new();
    while left.len() * channels < samples {
        match audio.read(&mut buf).expect("the client decodes the tail") {
            ReadOutcome::Pending { .. } => thread::yield_now(),
            ReadOutcome::Frames { count, .. } => {
                left.extend(buf[..count.get()].iter().step_by(channels));
            }
            ReadOutcome::Eof { .. } => break,
        }
    }
    left
}
