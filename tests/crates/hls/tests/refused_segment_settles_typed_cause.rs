#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::AudioConfig,
    events::EventBus,
    hls::{Hls, HlsConfig, HlsEvent, HlsFailure},
    net::NetError,
    platform::{CancelToken, sync::Arc},
    play::{LoadRefusal, PlayWorker, PlayWorkerConfig, SourceFailure, SourceFailureKind, TrackConfig},
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, TestServerHelper, auto,
    bufpool_ext::{Pools, TestPools, pools},
    event::TestEvent,
    fixture_protocol::{HlsRouteKind, HttpErrorRule},
    hls_fixture::create_test_downloader,
    mock::load_audio,
    test_defaults::SawWav,
};
use kithara_test_fixtures::hls_fixtures::{hls_header_boundary, hls_pcm_boundary};

const SAMPLE_RATE: u32 = 44_100;
const CHANNELS: u16 = 2;
const SEGMENT_SIZE: usize = 32_768;
const SEGMENT_COUNT: usize = 8;

fn refused_ladder(status: u16, media: Vec<u8>) -> HlsFixtureBuilder {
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
        .error_rules(vec![HttpErrorRule {
            kind: HlsRouteKind::Segment,
            status,
            ..Default::default()
        }])
}

#[kithara::fixture]
fn refused_segment_config(
    hls_header_boundary: Vec<u8>,
    hls_pcm_boundary: Vec<u8>,
) -> HlsFixtureBuilder {
    let mut media = hls_header_boundary;
    media.extend_from_slice(&hls_pcm_boundary);
    refused_ladder(401, media)
}

#[kithara::fixture]
fn forbidden_segment_config(
    hls_header_boundary: Vec<u8>,
    hls_pcm_boundary: Vec<u8>,
) -> HlsFixtureBuilder {
    let mut media = hls_header_boundary;
    media.extend_from_slice(&hls_pcm_boundary);
    refused_ladder(403, media)
}

fn audio_config(
    server: &CreatedHls,
    pools: &Pools,
    cancel: &CancelToken,
    bus: EventBus,
) -> AudioConfig<Hls<TestPools>> {
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let hls_config = HlsConfig::for_url(server.master_url())
        .store(store)
        .pools(pools.clone())
        .cancel(cancel.clone())
        .initial_abr_mode(auto(0))
        .downloader(create_test_downloader())
        .events(bus.clone())
        .build();
    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus)
        .media_info(wav_info)
        .build()
}

/// A terminal segment refusal settles on the bus as the typed network cause
/// it arrived with, and the load the queue settles classifies from that same
/// cause — the settlement's reason text never names either kind. Without the
/// typed cause the failure degrades to `Other` at the bus and `Unavailable` at
/// the load, losing the recovery story at both surfaces.
async fn assert_refused_segment_settles_typed(
    config: HlsFixtureBuilder,
    status: u16,
    expected: SourceFailureKind,
) {
    let helper = TestServerHelper::new().await;
    let server = helper
        .create_hls(config)
        .await
        .expect("create the refused-segment HLS fixture");
    let cancel = CancelToken::never();
    let pools = pools();
    let bus = EventBus::new(32);
    let mut events_rx = bus.subscribe::<TestEvent>();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );

    let result = load_audio(
        &worker,
        (
            audio_config(&server, &pools, &cancel, bus),
            TrackConfig::default(),
        ),
    )
    .await;

    let Err(refusal) = result else {
        panic!("construction must refuse the stream whose segments answer {status}");
    };
    let failure = SourceFailure::classify(&refusal);
    assert_eq!(
        failure.kind, expected,
        "the load the queue settles classifies the typed cause, got {failure:?}"
    );
    let mut failures = Vec::new();
    while let Ok(envelope) = events_rx.try_recv() {
        if let TestEvent::Hls(HlsEvent::Error { error }) = envelope.event {
            failures.push(error);
        }
    }
    let Some(error) = failures.first() else {
        panic!("the terminal segment refusal must settle as HlsEvent::Error on the bus");
    };
    let HlsFailure::Other(other) = error else {
        panic!("a refused segment settles as Other carrying its cause, got {error:?}");
    };
    assert_eq!(other.message, "segment fetch failed");
    assert!(
        matches!(
            other.cause.as_deref(),
            Some(NetError::Status { status: got, .. }) if *got == status
        ),
        "the typed network cause must survive the settlement, got {:?}",
        other.cause
    );
    let bus_failure = SourceFailure::from(error);
    assert_eq!(bus_failure.kind, expected);
}

#[kithara::test(
    tokio,
    native,
    timeout(Long),
    tracing("kithara_audio=info,kithara_hls=info,kithara_stream=info")
)]
async fn a_refused_segment_settles_the_typed_network_cause(
    refused_segment_config: HlsFixtureBuilder,
) {
    assert_refused_segment_settles_typed(
        refused_segment_config,
        401,
        SourceFailureKind::AuthExpired,
    )
    .await;
}

#[kithara::test(
    tokio,
    native,
    timeout(Long),
    tracing("kithara_audio=info,kithara_hls=info,kithara_stream=info")
)]
async fn a_forbidden_segment_settles_the_typed_network_cause(
    forbidden_segment_config: HlsFixtureBuilder,
) {
    assert_refused_segment_settles_typed(
        forbidden_segment_config,
        403,
        SourceFailureKind::Forbidden,
    )
    .await;
}
