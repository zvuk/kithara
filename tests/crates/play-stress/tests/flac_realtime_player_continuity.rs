#![forbid(unsafe_code)]

use std::{
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara::{
    abr::AbrMode,
    audio::AudioDecoderConfig,
    decode::DecoderBackend,
    events::TrackId,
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
    usdt_trace,
};
use num_traits::ToPrimitive;

use crate::bufpool_ext::TestPools;

const FLAC: usize = 2;
const SEGMENT_FRAMES: u32 = 92_160;
const AAC_PREFIX_SEGMENTS: u32 = 2;
const AAC_GATE_SEGMENT: usize = AAC_PREFIX_SEGMENTS as usize;
const HELD_SEGMENT: usize = AAC_GATE_SEGMENT + 1;
const AAC_PREFIX_FRAMES: u32 = AAC_PREFIX_SEGMENTS * SEGMENT_FRAMES;
const HELD_FRAME: u32 = AAC_PREFIX_FRAMES + SEGMENT_FRAMES;
const HELD_GUARD_MARGIN_FRAMES: u32 = 18_090;
const SWITCH_GUARD_FRAMES: u32 = AAC_PREFIX_FRAMES + HELD_GUARD_MARGIN_FRAMES;
const HELD_GUARD_FRAMES: u32 = HELD_FRAME + HELD_GUARD_MARGIN_FRAMES;
const FLAC_PACKET: u32 = 4608;
const BLOCK: usize = 512;
const RESUMED_FRAMES: usize = 8192;
const TRUNCATED_DELAY_SAMPLES: f64 = 1.0;
const JOIN_BOUND_MICROS: u64 = 40_000;
const JOIN_STEP_BOUND: f64 = 0.25;
const JOIN_AMPLITUDE_BOUND: f64 = 2.0;
const PRE_JOIN_FRAMES: usize = 256;
const MAX_JOIN_FRAMES: usize = 2048;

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

struct OutgoingGate(SegmentGateHandle);

impl Drop for OutgoingGate {
    fn drop(&mut self) {
        self.0.release();
    }
}

struct Admission<'a> {
    trace: &'a usdt_trace::Scope,
    outgoing: Option<OutgoingGate>,
}

impl Admission<'_> {
    async fn ready(&mut self, lane: LaneFrame, budget: Duration) -> bool {
        let end = lane
            .frame
            .saturating_add(BLOCK.to_u64().expect("block frames"));
        let admitted = |events: &[usdt_trace::ProbeEvent]| {
            events.iter().rev().any(|event| {
                event.probe == "chunk_admitted"
                    && event.field("segment") == Some(lane.segment.get())
                    && event
                        .field("lane_frame")
                        .zip(event.field("frames"))
                        .is_some_and(|(start, frames)| start.saturating_add(frames) >= end)
            })
        };
        timeout(budget, async {
            if self.outgoing.is_some() {
                let mut covered = false;
                self.trace
                    .wait_for(|events| {
                        covered = events.iter().rev().any(|event| {
                            event.probe == "incoming_frontier_covered"
                                && event.field("variant") == FLAC.to_u64()
                        });
                        covered || admitted(events)
                    })
                    .await;
                if !covered {
                    return;
                }
                drop(self.outgoing.take());
            }
            self.trace.wait_for(admitted).await;
        })
        .await
        .is_ok()
    }
}

struct AdmittedSpan {
    physical: Range<u64>,
    lane: Range<u64>,
    unit: u64,
}

struct JoinPlan {
    mixed: Range<usize>,
    start_lane: u64,
    frames: u64,
}

fn admitted_spans(segment: u64, out_rate: u32) -> Vec<AdmittedSpan> {
    let mut pending = None;
    let mut spans = Vec::new();
    for event in usdt_trace::events() {
        match event.probe {
            "warp_output_mapped" => {
                assert!(pending.is_none(), "unpaired Warp output");
                pending = Some(event);
            }
            "chunk_admitted" => {
                let frames = event.field("frames").expect("admitted frames");
                if frames == 0 {
                    continue;
                }
                let map = pending.take().expect("admission without Warp map");
                assert_eq!(map.field("published_start"), event.field("frame_offset"));
                assert_eq!(map.field("frames"), Some(frames));
                assert_eq!(map.field("sample_rate"), Some(u64::from(out_rate)));
                let unit = map
                    .field("unit_geometry")
                    .expect("the admitted map must report its geometry");
                if event.field("segment") == Some(segment)
                    && event.field("variant") == Some(u64::try_from(FLAC).expect("FLAC variant"))
                {
                    let physical = map.field("physical_start").expect("physical start");
                    let lane = event.field("lane_frame").expect("lane start");
                    spans.push(AdmittedSpan {
                        physical: physical..physical.checked_add(frames).expect("physical end"),
                        lane: lane..lane.checked_add(frames).expect("lane end"),
                        unit,
                    });
                }
            }
            _ => {}
        }
    }
    spans
}

fn join_bounds(spans: &[AdmittedSpan]) -> Option<(u64, u64, u64)> {
    let joins = usdt_trace::events_of("audio_join_processed");
    if joins.is_empty() {
        return None;
    }
    let mut cursor = None;
    let mut processed = 0u64;
    for event in &joins {
        let start = event.field("source_start").expect("join source start");
        let frames = event.field("frames").expect("join frames");
        if let Some(expected) = cursor {
            assert_eq!(
                start, expected,
                "observed join events must stay contiguous in output frames"
            );
        }
        cursor = Some(start.saturating_add(frames));
        processed = processed.saturating_add(frames);
    }
    let start_out = joins
        .first()
        .expect("join events")
        .field("source_start")
        .expect("join source start");
    let end_out = cursor.expect("join cursor");
    assert_eq!(
        end_out.checked_sub(start_out),
        Some(processed),
        "the observed join must cover exactly its processed output frames"
    );
    assert_eq!(
        joins
            .last()
            .expect("join events")
            .field("remaining")
            .expect("join remaining"),
        0,
        "the observed join must complete before the pure oracle runs"
    );
    let mut physical_cursor = start_out;
    let mut start_lane = None;
    let mut lane_cursor = None;
    for span in spans {
        let lo = start_out.max(span.physical.start);
        let hi = end_out.min(span.physical.end);
        if lo < hi {
            assert_eq!(
                span.unit, 1,
                "every intersected physical span must keep unit geometry"
            );
            let lane_lo = span
                .lane
                .start
                .checked_add(lo - span.physical.start)
                .expect("join lane start");
            let lane_hi = span
                .lane
                .start
                .checked_add(hi - span.physical.start)
                .expect("join lane end");
            assert_eq!(
                lo, physical_cursor,
                "admitted spans must cover the join without gaps"
            );
            if let Some(previous) = lane_cursor {
                assert_eq!(
                    lane_lo, previous,
                    "admitted lane spans must stay contiguous across the join"
                );
            }
            start_lane.get_or_insert(lane_lo);
            physical_cursor = hi;
            lane_cursor = Some(lane_hi);
        }
    }
    assert_eq!(
        physical_cursor, end_out,
        "the observed join must be fully covered by admitted spans"
    );
    let start = start_lane.expect("admitted join start");
    let end = lane_cursor.expect("admitted join end");
    assert_eq!(
        end.checked_sub(start),
        Some(processed),
        "the mapped join must keep its processed length"
    );
    Some((start, end, processed))
}

fn join_plan(first: LaneFrame, out_rate: u32) -> Option<JoinPlan> {
    let spans = admitted_spans(first.segment.get(), out_rate);
    assert!(!spans.is_empty(), "missing admitted geometry");
    let (start, end, processed) = join_bounds(&spans)?;
    assert!(start <= end, "observed join boundaries must be ordered");
    let bound = JOIN_BOUND_MICROS.saturating_mul(u64::from(out_rate)) / 1_000_000;
    assert!(
        processed <= bound,
        "observed join of {processed} output frames exceeds the {bound} frame contract"
    );
    let start_index =
        usize::try_from(start.saturating_sub(first.frame)).expect("join start capture index");
    let end_index =
        usize::try_from(end.saturating_sub(first.frame)).expect("join end capture index");
    Some(JoinPlan {
        mixed: start_index..end_index,
        start_lane: start,
        frames: processed,
    })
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

struct Recovery<'a> {
    player: &'a OfflinePlayer,
    id: TrackId,
    gate: &'a SegmentGateHandle,
    admission: Admission<'a>,
}

async fn recover(
    recovery: &mut Recovery<'_>,
    events: &mut Receiver<DeckEvent>,
    start: DeckEvent,
    origin: SlotMark,
    pcm: &mut Vec<f32>,
) -> usize {
    let player = recovery.player;
    let id = recovery.id;
    let gate = recovery.gate;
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
    gate.release();
    let held = slot(player, id)
        .expect("held track")
        .mark
        .expect("held mark");
    assert!(
        recovery
            .admission
            .ready(held.lane, Duration::from_secs(1))
            .await,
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

fn source_config(
    created: &CreatedHls,
    backend: DecoderBackend,
    initial: usize,
) -> ResourceConfig<TestPools> {
    ResourceConfig::for_src(ResourceSrc::parse(created.master_url().as_str()).expect("master URL"))
        .downloader(create_test_downloader())
        .store(memory_asset_store())
        .preload_chunks(NonZeroUsize::new(8).expect("preload"))
        .audio_buffer_chunks(NonZeroUsize::new(16).expect("ring capacity"))
        .decoder(AudioDecoderConfig::builder().backend(backend).build())
        .initial_abr_mode(AbrMode::manual(initial))
        .build()
}

async fn offline_player(out_rate: u32) -> OfflinePlayer {
    OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .crossfade_duration(0.0)
            .output_block_frames(
                NonZeroU32::new(u32::try_from(BLOCK).expect("block size")).expect("nonzero block"),
            )
            .build(),
        out_rate,
    )
    .await
}

#[derive(Clone, Copy)]
enum CaptureGoal {
    FlacRecovery,
    AacReference { end: u64 },
}

#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn capture(
    player: &OfflinePlayer,
    id: TrackId,
    gate: &SegmentGateHandle,
    rate: u32,
    start_variant: usize,
    admission: Admission<'_>,
    goal: CaptureGoal,
) -> (LaneFrame, Vec<f32>, Vec<f32>) {
    let mut pcm = Vec::new();
    let mut tail: Vec<f32> = Vec::new();
    let mut recovered_at = None;
    let mut events = player.subscribe_underruns();
    let mut before = SlotSnapshot::default();
    let mut initial = None;
    let mut recovery = Recovery {
        player,
        id,
        gate,
        admission,
    };
    loop {
        hang_tick!();
        let frontier = (before.frontier - before.position) * f64::from(rate);
        if let Some(mark) = before.mark
            && frontier < 2.0 * BLOCK.to_f64().expect("block size")
        {
            let at_gate = matches!(goal, CaptureGoal::FlacRecovery)
                && recovered_at.is_none()
                && gate.requested() > 0
                && before.position * f64::from(SAMPLE_RATE)
                    >= f64::from(HELD_FRAME - 2 * FLAC_PACKET);
            let budget = if at_gate {
                Duration::from_millis(10)
            } else {
                __hang_detector.remaining()
            };
            assert!(
                recovery.admission.ready(mark.lane, budget).await || at_gate,
                "producer stalled outside the held segment"
            );
        }
        let output = player.render(BLOCK).await;
        if initial.is_none() && matches!(goal, CaptureGoal::FlacRecovery) {
            tail.extend_from_slice(&output);
            let keep = (MAX_JOIN_FRAMES + PRE_JOIN_FRAMES + BLOCK) * usize::from(CHANNELS);
            if tail.len() > keep {
                let excess = tail.len() - keep;
                tail.drain(..excess);
            }
        }
        let Some(mut after) =
            slot(player, id).filter(|s| s.mark.is_some_and(|mark| mark.lane.frame > 0))
        else {
            assert!(before.mark.is_none(), "track detached during playback");
            continue;
        };
        let mark = after.mark.expect("playback mark");
        if let CaptureGoal::AacReference { end } = goal {
            let source = after.source.expect("AAC source");
            assert_eq!(source.variant_index, Some(start_variant));
            let previous = before.mark.map_or(0, |previous| previous.lane.frame);
            if let Some(previous_mark) = before.mark {
                assert_eq!(mark.lane.segment, previous_mark.lane.segment);
                assert_eq!(mark.lane.frame.checked_sub(previous), BLOCK.to_u64());
            }
            let frames = mark
                .lane
                .frame
                .checked_sub(previous)
                .expect("AAC reference progress");
            let frames = usize::try_from(frames).expect("AAC block frames");
            assert!((1..=BLOCK).contains(&frames));
            pcm.extend_from_slice(&output[(BLOCK - frames) * usize::from(CHANNELS)..]);
            assert_eq!(
                (pcm.len() / usize::from(CHANNELS)).to_u64(),
                Some(mark.lane.frame)
            );
            assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
            if mark.lane.frame >= end {
                let origin = LaneFrame {
                    frame: 0,
                    ..mark.lane
                };
                return (origin, pcm, Vec::new());
            }
            hang_reset!();
            before = after;
            continue;
        }
        if initial.is_some() {
            pcm.extend_from_slice(&output);
        } else {
            assert!(
                after.position * f64::from(SAMPLE_RATE) < f64::from(SWITCH_GUARD_FRAMES),
                "missing switch to FLAC"
            );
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
            let before_len = pcm.len();
            initial = flac_start(after, start_variant, rate, &output, &mut pcm);
            let appended = pcm.len() - before_len;
            let keep = tail.len().saturating_sub(appended);
            tail.truncate(keep);
        }
        match events.try_recv() {
            Ok(start) => {
                let origin = initial.expect("FLAC must play before starvation");
                assert!(recovered_at.is_none(), "second underrun {start:?}");
                recovered_at =
                    Some(recover(&mut recovery, &mut events, start, origin, &mut pcm).await);
                after = slot(player, id).expect("recovered track");
            }
            Err(TryRecvError::Empty) => {}
            Err(error) => panic!("lost underrun event {error}"),
        }
        if let Some(origin) = initial {
            let played = pcm.len() / usize::from(CHANNELS);
            assert_progress(origin, after, played, rate);
            if recovered_at.is_some_and(|end| played >= end + RESUMED_FRAMES) {
                return (origin.lane, pcm, tail);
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

async fn outgoing_reference(
    created: &CreatedHls,
    gate: &SegmentGateHandle,
    backend: DecoderBackend,
    rate: u32,
    initial: usize,
    plan: &JoinPlan,
) -> Vec<f32> {
    let end = plan
        .start_lane
        .checked_add(plan.frames)
        .expect("AAC reference end");
    let player = offline_player(rate).await;
    let trace = usdt_trace::scope();
    let id = player
        .load_config(source_config(created, backend, initial))
        .await;
    let (_, pcm, _) = capture(
        &player,
        id,
        gate,
        rate,
        initial,
        Admission {
            trace: &trace,
            outgoing: None,
        },
        CaptureGoal::AacReference { end },
    )
    .await;
    assert_eq!(player.metrics().underruns(), 0);
    assert_eq!(player.metrics().event_overflows(), 0);
    assert_eq!(player.metrics().decode_errors(), 0);
    player.close().await;
    pcm
}

struct JoinView<'a> {
    combined: &'a [f64],
    outgoing: &'a [f64],
    base: usize,
    plan: &'a JoinPlan,
    first: LaneFrame,
    channel: usize,
    delta: f64,
    sine: SinePhaseSpec,
    behind: f64,
    ahead: f64,
}

struct JoinPhase<'a> {
    join: &'a [f64],
    view: &'a JoinView<'a>,
    out_phase: f64,
    out_amp: f64,
    in_phase: f64,
    in_amp: f64,
    window: i128,
    half: i128,
}

fn fitted_join_reference(phase: &JoinPhase<'_>, offset: usize) -> f64 {
    let delta = phase.view.delta;
    let frames = phase.view.plan.frames.to_f64().expect("join frames");
    let start = usize::try_from(phase.view.plan.start_lane).expect("AAC reference start");
    let reference: [f64; READ_FRAMES_AFTER_SEEK] = std::array::from_fn(|index| {
        let frame = offset + index;
        let position = frame.to_f64().expect("join position");
        let weight = position / frames;
        let outgoing = phase.view.outgoing[start + frame];
        let incoming = phase.in_amp * delta.mul_add(position - frames, phase.in_phase).sin();
        (1.0 - weight).mul_add(outgoing, weight * incoming)
    });
    measure_phase_rad_window(&reference, delta).0
}

fn assert_join_phase(phase: &JoinPhase<'_>) {
    let JoinPhase {
        join,
        view,
        out_phase,
        out_amp,
        in_phase,
        in_amp,
        window,
        half,
    } = *phase;
    let channel = view.channel;
    let delta = view.delta;
    let sine = view.sine;
    let behind = view.behind;
    let ahead = view.ahead;
    let frames_f64 = view.plan.frames.to_f64().expect("join frames fit f64");
    let window_f64 = window.to_f64().expect("fit window fits f64");
    let windows = join.as_chunks::<READ_FRAMES_AFTER_SEEK>().0;
    let check = |offset: usize| {
        let end = offset + READ_FRAMES_AFTER_SEEK;
        let (actual_phase, amplitude) = measure_phase_rad_window(&join[offset..end], delta);
        assert!(
            amplitude >= MIN_SIGNAL_AMP,
            "join PCM must keep the fitted fundamental at {offset} on channel {channel}"
        );
        let position = i128::try_from(offset).expect("window offset") + half;
        let position_f64 = position.to_f64().expect("window position fits f64");
        let weight = position_f64 / frames_f64;
        let out_shift = position_f64 + window_f64;
        let in_shift = position_f64 - frames_f64;
        let phi_out = delta.mul_add(out_shift, out_phase);
        let phi_in = delta.mul_add(in_shift, in_phase);
        let out_re = (1.0 - weight) * (out_amp * phi_out.cos());
        let in_re = weight * (in_amp * phi_in.cos());
        let re = out_re + in_re;
        let out_im = (1.0 - weight) * (out_amp * phi_out.sin());
        let in_im = weight * (in_amp * phi_in.sin());
        let im = out_im + in_im;
        let reference_amp = re.hypot(im);
        if reference_amp >= MIN_SIGNAL_AMP {
            let reference_phase = fitted_join_reference(phase, offset);
            let jump = phase_jump_samples((0.0, reference_phase), (0.0, actual_phase), sine);
            assert!(
                (-behind..=ahead).contains(&jump),
                "mixed phase error of {jump} samples at {offset} on channel {channel}, \
                 start_lane={}, first={}, frames={}, out=({out_phase}, {out_amp}), \
                 in=({in_phase}, {in_amp}), actual={actual_phase}, \
                 reference={reference_phase}, amplitude={amplitude}",
                view.plan.start_lane,
                view.first.frame,
                view.plan.frames,
            );
        }
    };
    for window in 0..windows.len() {
        check(window * READ_FRAMES_AFTER_SEEK);
    }
    if !windows.is_empty() {
        check(join.len() - READ_FRAMES_AFTER_SEEK);
    }
}

fn assert_join(view: &JoinView<'_>) {
    let JoinView {
        combined,
        base,
        plan,
        first,
        channel,
        delta,
        ..
    } = *view;
    let displacement = i128::from(plan.start_lane) - i128::from(first.frame);
    let frames = i128::from(plan.frames);
    let window = i128::try_from(READ_FRAMES_AFTER_SEEK).expect("fit window");
    let half = i128::try_from(READ_FRAMES_AFTER_SEEK / 2).expect("half window");
    let at = |relative: i128| -> usize {
        let index = relative + i128::try_from(base).expect("history base");
        assert!(
            index >= 0,
            "the retained history must cover the join on channel {channel}"
        );
        usize::try_from(index).expect("combined index")
    };
    let out_from = at(displacement - window);
    let join_from = at(displacement);
    let join_to = at(displacement + frames);
    let in_to = at(displacement + frames + window);
    assert!(
        out_from < join_from,
        "the outgoing window must precede the join on channel {channel}"
    );
    assert!(
        join_from < join_to,
        "the observed join must span output frames on channel {channel}"
    );
    assert!(
        join_from >= 1,
        "the retained history must precede the join on channel {channel}"
    );
    assert!(
        join_to <= combined.len(),
        "the retained history must cover the join on channel {channel}"
    );
    assert!(
        in_to <= combined.len(),
        "the capture must retain a pure window after the join on channel {channel}"
    );
    let join = &combined[join_from..join_to];
    assert!(
        join.iter().all(|sample| sample.is_finite()),
        "join PCM must stay finite on channel {channel}"
    );
    assert!(
        join.iter()
            .all(|sample| sample.abs() <= JOIN_AMPLITUDE_BOUND),
        "join PCM must stay bounded on channel {channel}"
    );
    let windows = join.as_chunks::<READ_FRAMES_AFTER_SEEK>().0;
    for window in windows {
        let (_, amplitude) = measure_phase_rad_window(window, delta);
        assert!(
            amplitude >= MIN_SIGNAL_AMP,
            "join PCM must keep the fitted fundamental on channel {channel}"
        );
    }
    if windows.is_empty() {
        assert!(
            join.iter().any(|sample| sample.abs() >= MIN_SIGNAL_AMP),
            "join PCM must not fall silent on channel {channel}"
        );
    } else {
        let tail = &join[join.len() - READ_FRAMES_AFTER_SEEK..];
        let (_, amplitude) = measure_phase_rad_window(tail, delta);
        assert!(
            amplitude >= MIN_SIGNAL_AMP,
            "join PCM must keep the fitted fundamental at its end on channel {channel}"
        );
    }
    let mut steps: Vec<f64> = join
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .collect();
    steps.push((combined[join_from] - combined[join_from - 1]).abs());
    if join_to < combined.len() {
        steps.push((combined[join_to] - combined[join_to - 1]).abs());
    }
    assert!(
        steps.iter().all(|step| *step <= JOIN_STEP_BOUND),
        "join PCM must not step on channel {channel}"
    );
    let (out_phase, out_amp) = measure_phase_rad_window(&combined[out_from..join_from], delta);
    let (in_phase, in_amp) = measure_phase_rad_window(&combined[join_to..in_to], delta);
    let reference_start = usize::try_from(plan.start_lane).expect("AAC reference start");
    let reference_end = reference_start
        .checked_add(usize::try_from(plan.frames).expect("join frames"))
        .expect("AAC reference end");
    assert!(reference_end <= view.outgoing.len());
    let reference_from = reference_start
        .checked_sub(READ_FRAMES_AFTER_SEEK)
        .expect("AAC reference history");
    let (reference_phase, reference_amp) =
        measure_phase_rad_window(&view.outgoing[reference_from..reference_start], delta);
    assert!(reference_amp >= MIN_SIGNAL_AMP);
    let reference_jump = phase_jump_samples((0.0, reference_phase), (0.0, out_phase), view.sine);
    assert!(
        (-TOLERANCE_SAMPLES..=TOLERANCE_SAMPLES).contains(&reference_jump),
        "AAC reference phase error of {reference_jump} samples on channel {channel}"
    );
    assert_join_phase(&JoinPhase {
        join,
        view,
        out_phase,
        out_amp,
        in_phase,
        in_amp,
        window,
        half,
    });
}

fn assert_phase(
    first: LaneFrame,
    pcm: &[f32],
    rate: u32,
    plan: Option<&JoinPlan>,
    pre_join: &[f32],
    outgoing: &[f32],
) {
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
        let pre_mono: Vec<f64> = pre_join
            .iter()
            .skip(channel)
            .step_by(usize::from(CHANNELS))
            .copied()
            .map(f64::from)
            .collect();
        for (frame, sample) in mono.iter().copied().enumerate() {
            if let Some(plan) = plan
                && plan.mixed.contains(&frame)
            {
                continue;
            }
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
        let join_start = plan.map_or(0, |plan| plan.mixed.start.min(mono.len()));
        let join_end = plan.map_or(0, |plan| plan.mixed.end.min(mono.len()));
        let joined = join_start < join_end;
        if let Some(plan) = plan {
            let combined: Vec<f64> = pre_mono
                .iter()
                .copied()
                .chain(mono.iter().copied())
                .collect();
            let reference: Vec<f64> = outgoing
                .iter()
                .skip(channel)
                .step_by(usize::from(CHANNELS))
                .copied()
                .map(f64::from)
                .collect();
            assert_join(&JoinView {
                combined: &combined,
                outgoing: &reference,
                base: pre_mono.len(),
                plan,
                first,
                channel,
                delta,
                sine,
                behind,
                ahead,
            });
        }
        let oracle = |samples: &[f64], frame: usize| {
            let (phase, amplitude) = measure_phase_rad_window(samples, delta);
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
        };
        let steady = if first.frame == 0 { BLOCK } else { 0 };
        for (window, samples) in mono[steady..]
            .as_chunks::<READ_FRAMES_AFTER_SEEK>()
            .0
            .iter()
            .enumerate()
        {
            let start = steady + window * READ_FRAMES_AFTER_SEEK;
            let end = start + READ_FRAMES_AFTER_SEEK;
            if !joined || end <= join_start || start >= join_end {
                oracle(samples, start);
            }
        }
        if joined {
            if join_start >= steady + READ_FRAMES_AFTER_SEEK
                && !(join_start - steady).is_multiple_of(READ_FRAMES_AFTER_SEEK)
            {
                let start = join_start - READ_FRAMES_AFTER_SEEK;
                oracle(&mono[start..join_start], start);
            }
            let start = join_end.max(steady);
            if mono.len() - start >= READ_FRAMES_AFTER_SEEK
                && !(start - steady).is_multiple_of(READ_FRAMES_AFTER_SEEK)
            {
                oracle(&mono[start..start + READ_FRAMES_AFTER_SEEK], start);
            }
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
    let (helper, created, gate) = flac_source;
    let outgoing = (initial != FLAC).then(|| {
        OutgoingGate(helper.register_segment_gate(created.token(), initial, AAC_GATE_SEGMENT))
    });
    let config = source_config(&created, backend, initial);
    let player = offline_player(out_rate).await;
    let trace = usdt_trace::scope();
    let id = player.load_config(config).await;
    let (first, pcm, pre_join) = capture(
        &player,
        id,
        &gate,
        out_rate,
        initial,
        Admission {
            trace: &trace,
            outgoing,
        },
        CaptureGoal::FlacRecovery,
    )
    .await;
    let abr = player.player().current_abr_handle().expect("HLS ABR");
    assert_eq!(abr.current_variant_index(), Some(FLAC));
    assert_eq!(player.metrics().underruns(), 1);
    assert_eq!(player.metrics().event_overflows(), 0);
    assert_eq!(player.metrics().decode_errors(), 0);
    player.close().await;
    let plan = join_plan(first, out_rate);
    drop(trace);
    let outgoing = match plan.as_ref() {
        Some(plan) => outgoing_reference(&created, &gate, backend, out_rate, initial, plan).await,
        None => Vec::new(),
    };
    assert_phase(first, &pcm, out_rate, plan.as_ref(), &pre_join, &outgoing);
}
