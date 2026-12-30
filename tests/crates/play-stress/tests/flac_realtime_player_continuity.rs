#![forbid(unsafe_code)]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    abr::AbrMode,
    audio::{AudioDecoderConfig, AudioEvent},
    decode::DecoderBackend,
    events::{EventReceiver, TrackId},
    platform::{
        time::{Duration, timeout},
        tokio::sync::broadcast::{Receiver, error::TryRecvError},
    },
    play::{ResourceConfig, ResourceSrc},
    render::{
        LaneFrame,
        bridge::{DeckEvent, SlotMark, SlotSnapshot},
    },
    stream::AudioCodec,
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, SegmentGateHandle, TestServerHelper,
    fixture_protocol::DelayRule,
    hls_fixture::create_test_downloader,
    memory_asset_store,
    offline::{OfflinePlayer, OfflinePlayerOptions},
    phase_continuity::{
        CHANNELS, FREQ_HZ, MIN_SIGNAL_AMP, READ_FRAMES_AFTER_SEEK, SAMPLE_RATE, SinePhaseSpec,
        TOLERANCE_SAMPLES, measure_phase_rad_window, phase_jump_samples,
    },
};
use num_traits::ToPrimitive;

use crate::bufpool_ext::TestPools;

const FLAC: usize = 2;
const HELD_SEGMENT: usize = 2;
const HELD_FRAME: u32 = 184_320;
const HELD_GUARD_MARGIN_FRAMES: u32 = 18_090;
const HELD_GUARD_FRAMES: u32 = HELD_FRAME + HELD_GUARD_MARGIN_FRAMES;
const FLAC_PACKET: u32 = 4608;
const BLOCK: usize = 512;
const RESUMED_FRAMES: usize = 8192;
const TRUNCATED_DELAY_SAMPLES: f64 = 1.0;

#[kithara::fixture]
async fn flac_source() -> (TestServerHelper, CreatedHls, SegmentGateHandle) {
    let helper = TestServerHelper::new().await;
    let ladder = HlsFixtureBuilder::new()
        .variant_count(3)
        .segments_per_variant(30)
        .segment_duration_secs(2.0)
        .packaged_audio_sine_aac_lc(SAMPLE_RATE, CHANNELS, FREQ_HZ)
        .override_variant_codec(FLAC, AudioCodec::Flac)
        .push_delay_rule(DelayRule {
            variant: Some(FLAC),
            segment_eq: Some(HELD_SEGMENT),
            segment_gte: None,
            delay_ms: 40,
        });
    let created = helper.create_hls(ladder).await.expect("sine HLS fixture");
    let gate = helper.register_segment_gate(created.token(), FLAC, HELD_SEGMENT);
    (helper, created, gate)
}

fn slot(player: &OfflinePlayer, id: TrackId) -> Option<SlotSnapshot> {
    player
        .deck_snapshot()
        .slots
        .into_iter()
        .find(|slot| slot.binding.is_some_and(|binding| binding.item() == id))
}

async fn refill(events: &mut EventReceiver<AudioEvent>, budget: Duration) -> bool {
    timeout(budget, async {
        loop {
            let event = events.recv().await.expect("complete audio event stream");
            if matches!(event.event, AudioEvent::OutputAvailable) {
                break;
            }
        }
    })
    .await
    .is_ok()
}

fn assert_progress(origin: SlotMark, after: SlotSnapshot, played: usize, rate: u32) {
    let mark = after.mark.expect("continuous FLAC track");
    assert_eq!(mark.lane.segment, origin.lane.segment);
    assert_eq!(after.source.expect("FLAC source").variant_index, Some(FLAC));
    assert_eq!(
        mark.lane.frame.checked_sub(origin.lane.frame),
        played.to_u64()
    );
    let elapsed = mark
        .position
        .checked_sub(origin.position)
        .expect("monotonic source position");
    let frames = elapsed.as_secs_f64() * f64::from(rate);
    assert!(
        (frames - played.to_f64().expect("played frames")).abs() <= 2.0,
        "source position diverged from PCM at frame {played}"
    );
}

async fn recover(
    player: &OfflinePlayer,
    id: TrackId,
    gate: &SegmentGateHandle,
    events: &mut Receiver<DeckEvent>,
    start: DeckEvent,
    origin: SlotMark,
    pcm: &mut Vec<f32>,
) -> usize {
    let DeckEvent::UnderrunStarted {
        item,
        slot: owner,
        at,
        position: Some(position),
    } = start
    else {
        panic!("unexpected first edge {start:?}");
    };
    assert_eq!(item, id);
    assert!(gate.requested() > 0);
    let starved = slot(player, id).expect("starved track");
    let mark = starved.mark.expect("starved track mark");
    let raw = mark.position.as_secs_f64() * f64::from(SAMPLE_RATE);
    assert!(
        (f64::from(HELD_FRAME - 2 * FLAC_PACKET)..=f64::from(HELD_FRAME) + 1.0).contains(&raw),
        "unexpected starvation frame {raw}"
    );
    let offset = at.frames_since(origin.session).expect("gap follows FLAC");
    let offset = usize::try_from(offset).expect("capture offset");
    assert!(offset >= READ_FRAMES_AFTER_SEEK);
    assert_progress(origin, starved, offset, player.deck_snapshot().sample_rate);
    let channels = usize::from(CHANNELS);
    pcm.extend_from_slice(&player.render(BLOCK).await);
    assert_eq!(
        slot(player, id)
            .expect("held track")
            .mark
            .expect("held mark")
            .position,
        mark.position
    );
    assert!((player.position() - position.as_secs_f64()).abs() <= 1.0 / f64::from(SAMPLE_RATE));
    let silent = pcm.len() / channels - offset;
    assert!((BLOCK..=2 * BLOCK).contains(&silent));
    assert!(pcm[offset * channels..].iter().all(|sample| *sample == 0.0));
    pcm.truncate(offset * channels);
    let mut audio = player.player().subscribe::<AudioEvent>();
    gate.release();
    assert!(
        refill(&mut audio, Duration::from_secs(1)).await,
        "FLAC did not resume"
    );
    pcm.extend_from_slice(&player.render(BLOCK).await);
    let end = events
        .try_recv()
        .expect("recovery edge on first ready block");
    let DeckEvent::UnderrunEnded {
        item,
        slot,
        at: ended,
        position: Some(resumed),
        frames,
        recovered: true,
    } = end
    else {
        panic!("unexpected recovery edge {end:?}");
    };
    assert_eq!((item, slot, resumed), (id, owner, position));
    assert_eq!(ended.frames_since(at), Some(u64::from(frames)));
    assert_eq!(usize::try_from(frames).expect("gap frames"), silent);
    offset
}

fn flac_start(
    after: SlotSnapshot,
    start_variant: usize,
    rate: u32,
    output: &[f32],
    pcm: &mut Vec<f32>,
) -> Option<SlotMark> {
    let source = after.source.expect("PCM source");
    if source.variant_index != Some(FLAC) {
        return None;
    }
    let mark = after.mark.expect("FLAC mark");
    let frame = if start_variant == FLAC {
        0
    } else {
        source.lane_frame
    };
    let lane = LaneFrame { frame, ..mark.lane };
    let frames = mark
        .lane
        .frame
        .checked_sub(frame)
        .expect("FLAC packet start");
    let frames = usize::try_from(frames).expect("FLAC frames");
    assert!(frames <= BLOCK);
    pcm.extend_from_slice(&output[(BLOCK - frames) * usize::from(CHANNELS)..]);
    Some(SlotMark {
        session: mark.session_at(lane).expect("FLAC session start"),
        lane,
        position: source.media_origin.expect("FLAC media origin")
            + Duration::from_secs_f64(frame.to_f64().expect("lane frame") / f64::from(rate)),
    })
}

#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn capture(
    player: &OfflinePlayer,
    id: TrackId,
    gate: &SegmentGateHandle,
    rate: u32,
    start_variant: usize,
) -> (LaneFrame, Vec<f32>) {
    let mut pcm = Vec::new();
    let mut recovered_at = None;
    let mut events = player.subscribe_underruns();
    let mut audio = player.player().subscribe::<AudioEvent>();
    let mut before = SlotSnapshot::default();
    let mut initial = None;
    loop {
        hang_tick!();
        let frontier = (before.frontier - before.position) * f64::from(rate);
        if before.mark.is_some() && frontier < 2.0 * BLOCK.to_f64().expect("block size") {
            let at_gate = recovered_at.is_none()
                && gate.requested() > 0
                && before.position * f64::from(SAMPLE_RATE)
                    >= f64::from(HELD_FRAME - 2 * FLAC_PACKET);
            let budget = if at_gate {
                Duration::from_millis(10)
            } else {
                __hang_detector.remaining()
            };
            assert!(
                refill(&mut audio, budget).await || at_gate,
                "producer stalled outside the held segment"
            );
        }
        audio = player.player().subscribe::<AudioEvent>();
        let output = player.render(BLOCK).await;
        let Some(mut after) =
            slot(player, id).filter(|s| s.mark.is_some_and(|mark| mark.lane.frame > 0))
        else {
            assert!(before.mark.is_none(), "track detached during playback");
            continue;
        };
        let mark = after.mark.expect("playback mark");
        if initial.is_some() {
            pcm.extend_from_slice(&output);
        } else {
            if let Some(previous) = before.mark {
                assert_eq!(mark.lane.segment, previous.lane.segment);
                assert_eq!(
                    mark.lane.frame.checked_sub(previous.lane.frame),
                    BLOCK.to_u64()
                );
            } else {
                assert!(mark.lane.frame <= BLOCK.to_u64().expect("block frames"));
                let abr = player.player().current_abr_handle().expect("HLS ABR");
                assert_eq!(abr.current_variant_index(), Some(start_variant));
                if start_variant != FLAC {
                    abr.set_mode(AbrMode::manual(FLAC)).expect("switch to FLAC");
                }
            }
            initial = flac_start(after, start_variant, rate, &output, &mut pcm);
        }
        match events.try_recv() {
            Ok(start) => {
                let origin = initial.expect("FLAC must play before starvation");
                assert!(recovered_at.is_none(), "second underrun {start:?}");
                recovered_at =
                    Some(recover(player, id, gate, &mut events, start, origin, &mut pcm).await);
                after = slot(player, id).expect("recovered track");
            }
            Err(TryRecvError::Empty) => {}
            Err(error) => panic!("lost underrun event {error}"),
        }
        if let Some(origin) = initial {
            let played = pcm.len() / usize::from(CHANNELS);
            assert_progress(origin, after, played, rate);
            if recovered_at.is_some_and(|end| played >= end + RESUMED_FRAMES) {
                return (origin.lane, pcm);
            }
        }
        assert!(
            after.position * f64::from(SAMPLE_RATE) < f64::from(HELD_GUARD_FRAMES),
            "missing FLAC underrun or recovery"
        );
        if after.position > before.position {
            hang_reset!();
        }
        before = after;
    }
}

fn assert_phase(first: LaneFrame, pcm: &[f32], rate: u32) {
    let sine = SinePhaseSpec {
        sample_rate: rate,
        ..SinePhaseSpec::default_440()
    };
    let delta = sine.delta_rad_per_sample();
    let ahead = if rate == SAMPLE_RATE {
        TOLERANCE_SAMPLES
    } else {
        TOLERANCE_SAMPLES + TRUNCATED_DELAY_SAMPLES
    };
    let behind = TOLERANCE_SAMPLES;
    let first_frame = first.frame.to_f64().expect("first FLAC frame");
    let origin = first_frame * delta;
    for channel in 0..usize::from(CHANNELS) {
        let mono: Vec<f64> = pcm
            .iter()
            .skip(channel)
            .step_by(usize::from(CHANNELS))
            .copied()
            .map(f64::from)
            .collect();
        for (frame, sample) in mono.iter().copied().enumerate() {
            let phase = delta.mul_add(frame.to_f64().expect("capture frame"), origin);
            let expected = phase.sin();
            assert!(sample.is_finite());
            let turns = phase / std::f64::consts::PI;
            let to_next = (turns.ceil() - turns) * std::f64::consts::PI;
            let from_last = (turns - turns.floor()) * std::f64::consts::PI;
            if to_next > ahead * delta && from_last > behind * delta {
                assert!(
                    sample * expected > 0.0,
                    "FLAC polarity changed at frame {frame} on channel {channel}"
                );
            }
        }
        let steady = if first.frame == 0 { BLOCK } else { 0 };
        for (window, samples) in mono[steady..]
            .as_chunks::<READ_FRAMES_AFTER_SEEK>()
            .0
            .iter()
            .enumerate()
        {
            let (phase, amplitude) = measure_phase_rad_window(samples, delta);
            let frame = steady + window * READ_FRAMES_AFTER_SEEK;
            assert!(
                amplitude >= MIN_SIGNAL_AMP,
                "missing FLAC signal at {frame}"
            );
            let measured = (
                (first_frame + frame.to_f64().expect("capture frame")) / f64::from(rate),
                phase,
            );
            let jump = phase_jump_samples((0.0, 0.0), measured, sine);
            assert!(
                (-behind..=ahead).contains(&jump),
                "FLAC phase jump of {jump} samples at {frame}"
            );
        }
    }
}

#[kithara::test(tokio, multi_thread, timeout(Heavy), hang_timeout_secs(1))]
#[case::sustained_flac_symphonia(platform = not(android), FLAC, DecoderBackend::Symphonia, 44_100)]
#[case::sustained_flac_android(platform = android, FLAC, DecoderBackend::default(), 44_100)]
#[case::switch_to_flac_symphonia(platform = not(android), 0, DecoderBackend::Symphonia, 44_100)]
#[case::switch_to_flac_android(platform = android, 0, DecoderBackend::default(), 44_100)]
#[case::sustained_flac_symphonia_resamp(platform = not(android), FLAC, DecoderBackend::Symphonia, 48_000)]
#[case::sustained_flac_android_resamp(platform = android, FLAC, DecoderBackend::default(), 48_000)]
#[case::switch_to_flac_symphonia_resamp(platform = not(android), 0, DecoderBackend::Symphonia, 48_000)]
#[case::switch_to_flac_android_resamp(platform = android, 0, DecoderBackend::default(), 48_000)]
#[case::switch_to_flac_apple_resamp(platform = apple, 0, DecoderBackend::Apple, 48_000)]
async fn flac_realtime_player_continuity(
    #[case] initial: usize,
    #[case] backend: DecoderBackend,
    #[case] out_rate: u32,
    #[future(awt)] flac_source: (TestServerHelper, CreatedHls, SegmentGateHandle),
) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend).await;
    let (_helper, created, gate) = flac_source;
    let config: ResourceConfig<TestPools> = ResourceConfig::for_src(
        ResourceSrc::parse(created.master_url().as_str()).expect("master URL"),
    )
    .downloader(create_test_downloader())
    .store(memory_asset_store())
    .preload_chunks(NonZeroUsize::new(8).expect("preload"))
    .audio_buffer_chunks(NonZeroUsize::new(16).expect("ring capacity"))
    .decoder(AudioDecoderConfig::builder().backend(backend).build())
    .initial_abr_mode(AbrMode::manual(initial))
    .build();
    let player = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .crossfade_duration(0.0)
            .output_block_frames(
                NonZeroU32::new(u32::try_from(BLOCK).expect("block size")).expect("nonzero block"),
            )
            .build(),
        out_rate,
    )
    .await;
    let id = player.load_config(config).await;
    let (first, pcm) = capture(&player, id, &gate, out_rate, initial).await;
    let abr = player.player().current_abr_handle().expect("HLS ABR");
    assert_eq!(abr.current_variant_index(), Some(FLAC));
    assert_eq!(player.metrics().underruns(), 1);
    assert_eq!(player.metrics().event_overflows(), 0);
    assert_eq!(player.metrics().decode_errors(), 0);
    player.close().await;
    assert_phase(first, &pcm, out_rate);
}
