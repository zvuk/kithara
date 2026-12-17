use kithara::{
    abr::AbrMode,
    audio::{AudioConfig, AudioControl, AudioRead, ReadOutcome},
    hls::{Hls, HlsConfig},
    platform::{
        CancelToken,
        time::{Duration, sleep},
    },
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
};
use kithara_integration_tests::{
    TestServerHelper,
    bufpool_ext::{TestPools, pools},
    hls_fixture::create_test_downloader,
    memory_asset_store,
};
use kithara_test_fixtures::signal::ascending_phase_replays;

mod consts {
    pub(super) const BOUNDARY_SECONDS: [u64; 8] = [4, 8, 18, 28, 38, 48, 58, 68];
    pub(super) const CHANNELS: usize = 2;
    pub(super) const LOSSLESS_VARIANT: usize = 3;
    pub(super) const PHASE_TOLERANCE: i32 = 3;
    pub(super) const READ_SAMPLES: usize = 8_192;
    pub(super) const SAMPLE_RATE: usize = 44_100;
    pub(super) const WINDOW_FRAMES: usize = 2_048;
}

#[kithara::fixture]
async fn server() -> TestServerHelper {
    TestServerHelper::new().await
}

#[kithara::test(
    platform = [default, android],
    native,
    tokio,
    multi_thread,
    serial,
    timeout(Duration::from_secs(90)),
    hang_timeout_secs(2)
)]
#[case::plain("/assets/hls-gapless/master.m3u8")]
#[case::drm("/assets/drm-gapless/master.m3u8")]
async fn nonuniform_gapless_hls_is_continuous_at_every_boundary(
    #[case] path: &str,
    #[future(awt)] server: TestServerHelper,
) {
    let pools = pools();
    let hls = HlsConfig::for_url(server.url(path))
        .downloader(create_test_downloader())
        .store(memory_asset_store())
        .pools(pools.clone())
        .cancel(CancelToken::never())
        .initial_abr_mode(AbrMode::manual(consts::LOSSLESS_VARIANT))
        .build();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(hls).build();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
    let mut audio =
        kithara_integration_tests::mock::load_audio(&worker, (config, TrackConfig::default()))
            .await
            .unwrap_or_else(|error| panic!("open {path}: {error}"));
    audio
        .preload()
        .unwrap_or_else(|error| panic!("preload {path}: {error}"));
    assert_eq!(
        audio.spec().channels(),
        u16::try_from(consts::CHANNELS).expect("invariant: stereo")
    );
    assert_eq!(
        audio.spec().sample_rate.get(),
        u32::try_from(consts::SAMPLE_RATE).expect("invariant: fixture rate fits u32")
    );

    let mut pcm = Vec::new();
    let mut block = vec![0.0; consts::READ_SAMPLES];
    loop {
        match audio.read(&mut block) {
            Ok(ReadOutcome::Frames { count, .. }) => pcm.extend_from_slice(&block[..count.get()]),
            Ok(ReadOutcome::Pending { .. }) => sleep(Duration::from_millis(1)).await,
            Ok(ReadOutcome::Eof { .. }) => break,
            Err(error) => panic!("read {path}: {error}"),
        }
    }

    assert!(pcm.len().is_multiple_of(consts::CHANNELS));
    let left = pcm
        .as_chunks::<{ consts::CHANNELS }>()
        .0
        .iter()
        .map(|frame| frame[0])
        .collect::<Vec<_>>();
    let whole = ascending_phase_replays(&left, 0, left.len(), consts::PHASE_TOLERANCE);
    assert!(
        whole.is_empty(),
        "{path}: phase replay in full track: {whole:?}"
    );

    for seconds in consts::BOUNDARY_SECONDS {
        let seconds = usize::try_from(seconds).expect("invariant: boundary fits usize");
        let boundary = seconds * consts::SAMPLE_RATE;
        let start = boundary.saturating_sub(consts::WINDOW_FRAMES);
        let end = boundary.saturating_add(consts::WINDOW_FRAMES);
        assert!(
            end <= left.len(),
            "{path}: decoded track ends before {seconds}s boundary"
        );
        let replays = ascending_phase_replays(&left, start, end, consts::PHASE_TOLERANCE);
        assert!(
            replays.is_empty(),
            "{path}: phase replay around {seconds}s boundary: {replays:?}"
        );
    }
}
