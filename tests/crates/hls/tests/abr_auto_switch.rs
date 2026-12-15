#![cfg(not(target_arch = "wasm32"))]

use kithara::{
    abr::AbrEvent,
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioRead, AudioSession, ReadOutcome},
    events::{EventBus, EventReceiver},
    hls::{Hls, HlsConfig},
    platform::{CancelToken, sync::Arc, time::Duration, tokio::task::spawn_blocking},
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
    stream::{AudioCodec, ContainerFormat, MediaInfo, Stream},
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, TestServerHelper, abr_fast, auto,
    bufpool_ext::{TestPools, pools},
    event::TestEvent,
    fixture_protocol::DelayRule,
    hls_fixture::create_test_downloader,
    mock::LaneAudio,
};
use kithara_test_fixtures::hls_fixtures::{hls_header_thirty, hls_pcm_thirty};
use kithara_test_utils::{TestTempDir, pace, temp_dir};
use tracing::info;

use crate::common::test_defaults::SawWav;

mod consts {
    use super::SawWav;

    pub(super) const D: SawWav = SawWav::DEFAULT;
    pub(super) const SEGMENT_COUNT: usize = 30;
}

/// ABR must switch variant at least once during HLS playback.
///
/// V0 segments are delayed after segment 3, making V0 throughput low relative
/// to its declared bandwidth (5 Mbps). ABR should down-switch to V1 (1 Mbps).
///
/// Also verifies that `content_duration` from fast initial segments (< 10ms)
/// is accumulated for buffer level tracking, which is required for up-switch
/// decisions (`min_buffer_for_up_switch_secs` check).
#[kithara::fixture]
async fn audio_server(hls_header_thirty: Vec<u8>, hls_pcm_thirty: Vec<u8>) -> CreatedHls {
    let init_segment = Arc::new(hls_header_thirty);
    let pcm_data = Arc::new(hls_pcm_thirty);

    let segment_duration = consts::D.segment_duration_secs();

    TestServerHelper::new()
        .await
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(2)
                .segments_per_variant(consts::SEGMENT_COUNT)
                .segment_size(consts::D.segment_size)
                .segment_duration_secs(segment_duration)
                .custom_data_per_variant(vec![Arc::clone(&pcm_data), Arc::clone(&pcm_data)])
                .init_data_per_variant(vec![Arc::clone(&init_segment), Arc::clone(&init_segment)])
                .variant_bandwidths(vec![5_000_000, 1_000_000])
                .codecs("wav".to_string())
                .delay_rules(vec![DelayRule {
                    variant: Some(0),
                    segment_gte: Some(3),
                    delay_ms: 500,
                    ..Default::default()
                }]),
        )
        .await
        .expect("create HLS fixture")
}

#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Long),
    // `wait_for_packet` inherits this budget. A delayed variant holds the
    // producer with no packet; under suite load that gap crosses 3s
    // (`producer_held`, position == frontier) and the retry then passes.
    // 15s still fails a producer that never publishes, inside Long's 30s.
    hang_timeout_secs(15),
    tracing("kithara_abr=debug,kithara_audio=debug,kithara_hls=debug,kithara_stream=debug")
)]
async fn abr_auto_switch_during_playback(
    #[future(awt)] audio_server: CreatedHls,
    temp_dir: TestTempDir,
    _abr_fast: kithara::abr::AbrSettings,
) {
    let server = audio_server;
    let url = server.master_url();
    info!(%url, "HLS server ready with 2 variants");

    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );

    let bus = EventBus::new(32);
    let mut events_rx = bus.subscribe::<TestEvent>();

    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Disk {
                    root: temp_dir.path().to_path_buf(),
                })
                .build(),
        )
        .pools(pools)
        .cancel(cancel)
        .events(bus.clone())
        .initial_abr_mode(auto(0))
        .build();

    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .events(bus)
        .media_info(wav_info)
        .build();
    let config = (
        config,
        TrackConfig::builder().block_on_underrun(true).build(),
    );
    let mut audio = kithara_integration_tests::mock::load_audio(&worker, config)
        .await
        .expect("create Audio<Stream<Hls>>");

    let abr = audio.abr_handle();

    let (result, switch_count) = spawn_blocking(move || read_playback(&mut audio, &mut events_rx))
        .await
        .expect("spawn_blocking");

    let final_variant = abr.and_then(|h| h.current_variant_index());
    info!(
        switch_count,
        ?final_variant,
        total_samples = result,
        "test complete"
    );

    assert!(result > 0, "expected audio output, got 0 samples");
    // Assert on the authoritative ABR state, not the VariantApplied event
    // count: the event rides a bounded broadcast and can be dropped under
    // full-suite load, but the committed variant index is lossless.
    assert!(
        final_variant.is_some_and(|v| v != 0),
        "ABR must down-switch away from the slow variant 0 during playback; \
         final variant index = {final_variant:?} (observed {switch_count} VariantApplied events)"
    );
}

#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog]
fn read_playback(
    audio: &mut LaneAudio<Stream<Hls<TestPools>>, TestPools>,
    events: &mut EventReceiver<TestEvent>,
) -> (u64, usize) {
    let mut samples = [0.0; 4096];
    let mut total = 0u64;
    let mut switches = 0usize;
    loop {
        hang_tick!();
        match audio.read(&mut samples) {
            Ok(ReadOutcome::Frames { count, .. }) => {
                total += count.get() as u64;
                hang_reset!();
            }
            Ok(ReadOutcome::Pending { .. }) => {
                hang_park!(|remaining: Duration| pace(remaining.min(Duration::from_micros(500))));
            }
            Ok(ReadOutcome::Eof { .. }) => return (total, switches),
            Err(error) => panic!("ABR playback decode: {error}"),
        }
        while let Ok(envelope) = events.try_recv() {
            hang_tick!();
            if matches!(
                envelope.event,
                TestEvent::Abr(AbrEvent::VariantApplied { .. })
            ) {
                switches += 1;
            }
        }
    }
}
