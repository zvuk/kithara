#![cfg(not(target_arch = "wasm32"))]

//! Regression contract for forward playback at a withheld HLS segment.
//!
//! The decoder must park at the real segment gate and then resume after the
//! body arrives. Parking is measured off the `decode_step` USDT probe: a
//! parked worker fires it only on the occasional wake, while a busy-spin fires
//! it thousands of times over the same window.

use std::{
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, Ordering},
};

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioRead, ReadOutcome},
    hls::{AbrMode, Hls, HlsConfig},
    platform::{
        CancelToken,
        sync::Arc,
        thread,
        time::{self, Duration, WallInstant},
        tokio,
        tokio::task::spawn_blocking,
    },
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
    stream::{AudioCodec, ContainerFormat, MediaInfo, Stream},
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, SegmentGateHandle, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    hls_fixture::create_test_downloader,
    mock::LaneAudio,
    usdt_trace::{self, ProbeEvent},
};
use kithara_test_fixtures::hls_fixtures::{hls_header_boundary, hls_pcm_boundary};
use kithara_test_utils::{kithara as watchdog, test::usdt::events_of};
use num_traits::AsPrimitive;
use tracing::info;

const SAMPLE_RATE: u32 = 44_100;
const CHANNELS: u16 = 2;
/// Small segments so the boundary is reached after only a few reads.
const SEGMENT_SIZE: usize = 32_768;
const SEGMENT_COUNT: usize = 8;
/// The segment whose body is withheld; forward playback parks at its start.
/// Past the first 128 `KiB` of PCM: Android's `AMediaExtractor` reads that far
/// while it opens the WAV, and a gate inside that window parks the open
/// itself, before any playback can reach the boundary.
const GATED_SEGMENT: usize = 5;

/// Window over which the parked worker's `decode_one_step` invocations are
/// counted while the consumer is blocked at the withheld boundary. A real
/// budget — long enough that a busy-spin (thousands/sec) blows the bound by
/// orders of magnitude.
const OBSERVE_WINDOW: Duration = Duration::from_millis(700);
/// Upper bound on `decode_step` firings over the window while parked. The
/// busy-spin fires it thousands of times per second; a parked worker re-checks
/// the source phase per wake and stays an order of magnitude below this.
const MAX_PARKED_DECODE_STEPS: usize = 100;

fn count_decode_steps(events: &[ProbeEvent]) -> usize {
    events
        .iter()
        .filter(|event| event.target == "kithara_audio_probe" && event.probe == "decode_step")
        .count()
}

#[kithara::fixture]
async fn gated_audio(
    hls_header_boundary: Vec<u8>,
    hls_pcm_boundary: Vec<u8>,
) -> (CreatedHls, SegmentGateHandle) {
    let init_segment = Arc::new(hls_header_boundary);
    let pcm = Arc::new(hls_pcm_boundary);
    let (segment_size, sample_bytes): (f64, f64) = (SEGMENT_SIZE.as_(), size_of::<i16>().as_());
    let segment_duration =
        segment_size / (f64::from(SAMPLE_RATE) * f64::from(CHANNELS) * sample_bytes);
    let config = HlsFixtureBuilder::new()
        .variant_count(1)
        .segments_per_variant(SEGMENT_COUNT)
        .segment_size(SEGMENT_SIZE)
        .segment_duration_secs(segment_duration)
        .custom_data_per_variant(vec![Arc::clone(&pcm)])
        .init_data_per_variant(vec![Arc::clone(&init_segment)])
        .variant_bandwidths(vec![1_000_000]);

    // Withhold the BODY of GATED_SEGMENT; its HEAD (size) stays open so the
    // up-front layout is complete and the worker reaches the boundary.
    let helper = TestServerHelper::new().await;
    let hls = helper.create_hls(config).await.expect("create HLS fixture");
    let gate = helper.register_segment_gate(hls.token(), 0, GATED_SEGMENT);
    (hls, gate)
}

#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Duration::from_secs(30)),
    tracing("kithara_audio=info,kithara_hls=info")
)]
async fn forward_into_withheld_segment_waits_and_resumes(
    #[future(awt)] gated_audio: (CreatedHls, SegmentGateHandle),
) {
    let (server, gate) = gated_audio;
    let trace = usdt_trace::scope();
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .cache_capacity(NonZeroUsize::new(SEGMENT_COUNT + 10).expect("nonzero"))
        .build();
    let hls_config = HlsConfig::for_url(server.master_url())
        .downloader(create_test_downloader())
        .store(store)
        .pools(pools)
        .cancel(cancel)
        .initial_abr_mode(AbrMode::manual(0))
        .build();
    let wav_info = MediaInfo::builder()
        .maybe_codec(Some(AudioCodec::Pcm))
        .maybe_container(Some(ContainerFormat::Wav))
        .build();
    let audio_config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .media_info(wav_info)
        .build();

    let audio_config = (
        audio_config,
        TrackConfig::builder().block_on_underrun(true).build(),
    );
    let audio = kithara_integration_tests::mock::load_audio(&worker, audio_config)
        .await
        .expect("audio creation (segment 0 not withheld)");

    let spec = audio.spec();
    let read_samples = spec.channels() as usize * 512;

    // Set once decoding reaches the withheld boundary.
    let at_boundary = Arc::new(AtomicBool::new(false));
    let released = Arc::new(AtomicBool::new(false));

    // Release only after the real segment request and decoding boundary.
    let release_gate = gate.clone();
    let release_at_boundary = Arc::clone(&at_boundary);
    let release_flag = Arc::clone(&released);
    let releaser = tokio::task::spawn(async move {
        wait_for_boundary(&release_gate, &release_at_boundary).await;

        let before = count_decode_steps(&events_of("decode_step"));
        assert!(
            before > 0,
            "decode_step never fired before the withheld boundary"
        );
        time::sleep(OBSERVE_WINDOW).await;
        let parked = count_decode_steps(&events_of("decode_step")).saturating_sub(before);

        release_flag.store(true, Ordering::Release);
        release_gate.release();
        parked
    });

    let decode_at_boundary = Arc::clone(&at_boundary);
    let decode_released = Arc::clone(&released);
    let decode = spawn_blocking(move || {
        read_at_boundary(audio, read_samples, decode_at_boundary, decode_released)
    });

    let parked = releaser.await.expect("releaser joins");
    let (frames_before, frames_after) = decode.await.expect("decode task joins");
    drop(trace);

    info!(
        frames_before,
        frames_after, parked, "F5 forward-withhold result"
    );

    assert!(
        parked <= MAX_PARKED_DECODE_STEPS,
        "decode busy-spun at the withheld boundary: {parked} decode steps in \
         {OBSERVE_WINDOW:?}, bound {MAX_PARKED_DECODE_STEPS}"
    );

    assert!(
        frames_before > 0,
        "expected some frames decoded before the withheld boundary"
    );

    assert!(
        frames_after > 0,
        "playback did not resume after releasing the withheld body"
    );

    drop(server);
}

#[watchdog::hang_watchdog(timeout = Duration::from_secs(1))]
async fn wait_for_boundary(gate: &SegmentGateHandle, at_boundary: &AtomicBool) {
    let deadline = WallInstant::now() + Duration::from_secs(8);
    loop {
        hang_tick!();
        if gate.requested() > 0 && at_boundary.load(Ordering::Acquire) {
            break;
        }
        assert!(
            WallInstant::now() < deadline,
            "decode never parked at the withheld boundary within budget"
        );
        time::sleep(Duration::from_millis(5)).await;
    }
}

#[watchdog::hang_watchdog(timeout = Duration::from_secs(1))]
fn read_at_boundary(
    mut audio: LaneAudio<Stream<Hls<TestPools>>, TestPools>,
    read_samples: usize,
    at_boundary: Arc<AtomicBool>,
    released: Arc<AtomicBool>,
) -> (u64, u64) {
    let mut buf = vec![0.0f32; read_samples];
    let mut frames_before = 0u64;
    let mut frames_after = 0u64;

    // Phase 1: drive forward (blocking reads — the offline-pull contract)
    // until the gate has been released. Before release, reads consume the
    // ready segments 0..GATED_SEGMENT, then block at the withheld
    // boundary. The moment a read blocks (consumes all ready data and the
    // worker can't fill the ring), signal the boundary so the releaser
    // can release the real segment body.
    let deadline = WallInstant::now() + Duration::from_secs(20);
    loop {
        hang_tick!();
        if released.load(Ordering::Acquire) {
            break;
        }
        // Signal "at boundary" once we've decoded a full segment's worth —
        // the worker is now past the ready segments and about to (or
        // already) block on the withheld one.
        if frames_before >= (GATED_SEGMENT as u64) * (SEGMENT_SIZE as u64) / 4 {
            at_boundary.store(true, Ordering::Release);
        }
        match audio.read(&mut buf) {
            Ok(ReadOutcome::Frames { count, .. }) => {
                hang_reset!();
                frames_before += count.get() as u64;
            }
            Ok(ReadOutcome::Pending { .. }) => {
                at_boundary.store(true, Ordering::Release);
            }
            Ok(ReadOutcome::Eof { .. }) => break,
            Err(e) => panic!("read error before release: {e}"),
        }
        assert!(
            WallInstant::now() < deadline,
            "decode stalled before the gate released within budget"
        );
    }

    // Phase 2: gate released — playback must resume past the boundary.
    let resume_deadline = WallInstant::now() + Duration::from_secs(15);
    while frames_after < 4_096 {
        hang_tick!();
        match audio.read(&mut buf) {
            Ok(ReadOutcome::Frames { count, .. }) => {
                hang_reset!();
                frames_after += count.get() as u64;
            }
            Ok(ReadOutcome::Pending { .. }) => thread::yield_now(),
            Ok(ReadOutcome::Eof { .. }) => break,
            Err(e) => panic!("read error after release: {e}"),
        }
        assert!(
            WallInstant::now() < resume_deadline,
            "playback did not resume within budget after releasing the body"
        );
    }

    (frames_before, frames_after)
}
