use std::ops::{Range, RangeInclusive};

use cochlea_features::{Audio as ProbeAudio, SegmentOpts, count_silent_segments};
use kithara::{
    assets::{AssetStore, StorageBackend},
    platform::{time::SystemTime, tokio::join},
    queue::ItemEvent,
};
use kithara_integration_tests::{
    CreatedHls, SegmentGateHandle, TestServerHelper,
    audio_artifact::{AudioArtifactSet, audio_artifact_path},
    fixture_protocol::{DelayRule, eval_delay},
};
use kithara_render::bridge::DeckSnapshot;

use super::*;
use crate::bufpool_ext::pools;

const TARGET_SEGMENT_DELAY_MS: u64 = 250;
const SLOW_TARGET_SEGMENT_DELAY_MS: u64 = 600;
const COLD_TARGET_SEGMENT_DELAY_MS: u64 = 300;
const OBSERVATION_FRAMES: usize = SAMPLE_RATE as usize * 2;
const CAPTURE_FRAME: usize = SAMPLE_RATE as usize;
/// The target segment the switch at [`CAPTURE_FRAME`] lands on.
const TARGET_SWITCH_SEGMENT: usize = 1;
const MAX_EXTRA_SILENT_FRAMES: usize = 2;

const AAC_TO_FLAC: Transition = Transition::new("aac-to-flac", AAC_HIGH, FLAC);

#[derive(Debug)]
struct Render {
    capture_frame: i64,
    samples: Vec<f32>,
    blocks: Vec<CaptureBlock>,
    /// Capture frames the variant transition owned, `None` without a switch.
    transition: Option<Range<usize>>,
}

/// What one paced capture observed.
struct PacedCapture {
    samples: Vec<f32>,
    decoder_events: Vec<DecoderObservation>,
    blocks: Vec<CaptureBlock>,
    /// Start of the first block after which the decoder announced a transition hold.
    hold_start: Option<usize>,
}

#[derive(Debug)]
struct CaptureBlock {
    capture: Range<usize>,
    output: Range<u64>,
    started: WallInstant,
    started_unix_micros: Option<u128>,
    before: DeckSnapshot,
    after: DeckSnapshot,
    item_events: Vec<ItemEvent>,
    event_error: Option<String>,
    refill_probes: Vec<kithara_test_utils::test::usdt::ProbeEvent>,
    /// The end of the last packet each segment admitted, read before `after`.
    admitted: Vec<(u64, u64)>,
}

impl CaptureBlock {
    /// `(lead, admitted end)` of each playing slot after this block: the
    /// frames rendered past the slot's read mark. The admitted end is read
    /// before the mark, so a lead is never overstated.
    fn leads(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.after.slots.iter().filter_map(|slot| {
            let mark = slot.mark?;
            let &(_, admitted) = self
                .admitted
                .iter()
                .find(|(segment, _)| *segment == mark.lane.segment.get())?;
            Some((admitted.saturating_sub(mark.lane.frame), admitted))
        })
    }

    fn diagnostic(&self) -> String {
        let lane_frames = self
            .before
            .slots
            .iter()
            .zip(&self.after.slots)
            .map(|(before, after)| {
                let before = before.mark?;
                let after = after.mark?;
                if before.lane.segment != after.lane.segment {
                    return None;
                }
                after.lane.frame.checked_sub(before.lane.frame)
            })
            .collect::<Vec<_>>();
        format!(
            "capture={:?} output={:?} started_unix_micros={:?} lane_frames={lane_frames:?} metrics_before={:?} metrics_after={:?} slots_before={:#?} slots_after={:#?} item_events={:?} event_error={:?} refill_probes={:?}",
            self.capture,
            self.output,
            self.started_unix_micros,
            self.before.metrics,
            self.after.metrics,
            self.before.slots,
            self.after.slots,
            self.item_events,
            self.event_error,
            self.refill_probes,
        )
    }
}

impl Render {
    fn capture_window(&self) -> RangeInclusive<WallInstant> {
        let mut times = self.blocks.iter().map(|block| block.started);
        let first = times.next().expect("capture has blocks");
        let last = times.fold(first, |previous, next| {
            assert!(
                previous <= next,
                "capture timestamps must not move backwards"
            );
            next
        });
        first..=last
    }

    fn silence_diagnostic(&self) -> String {
        let mut current = 0..0;
        let mut longest = 0..0;
        for (frame, samples) in self.samples.chunks_exact(usize::from(CHANNELS)).enumerate() {
            if samples
                .iter()
                .all(|sample| sample.abs() <= ACTIVE_SAMPLE_THRESHOLD)
            {
                if current.is_empty() {
                    current.start = frame;
                }
                current.end = frame + 1;
                if current.len() > longest.len() {
                    longest = current.clone();
                }
            } else {
                current = 0..0;
            }
        }
        let at = self.blocks.iter().position(|block| {
            block.capture.start <= longest.start && longest.start < block.capture.end
        });
        let around = at.map_or(0..0, |index| {
            index.saturating_sub(2)..(index + 3).min(self.blocks.len())
        });
        let nearby = self.blocks[around]
            .iter()
            .map(CaptureBlock::diagnostic)
            .collect::<Vec<_>>();
        let underruns = self
            .blocks
            .iter()
            .filter(|block| {
                block.after.metrics.underruns() > block.before.metrics.underruns()
                    || !block.item_events.is_empty()
                    || block.event_error.is_some()
            })
            .take(8)
            .map(CaptureBlock::diagnostic)
            .collect::<Vec<_>>();
        let output_silence = self.blocks.first().and_then(|block| {
            let start = block
                .output
                .start
                .checked_add(u64::try_from(longest.start).ok()?)?;
            let end = block
                .output
                .start
                .checked_add(u64::try_from(longest.end).ok()?)?;
            Some(start..end)
        });
        format!(
            "capture_source_frame={} longest_silence={longest:?} output_silence={output_silence:?} nearby=[{}] underrun_blocks_first_8=[{}]",
            self.capture_frame,
            nearby.join("\n"),
            underruns.join("\n"),
        )
    }
}

#[kithara::test]
fn capture_window_uses_monotonic_time_when_calendar_time_moves_backwards() {
    let started = WallInstant::now();
    let later = started + Duration::from_millis(1);
    let render = Render {
        capture_frame: 0,
        samples: Vec::new(),
        blocks: [(started, 2_000), (later, 1_000)]
            .into_iter()
            .map(|(started, unix_micros)| CaptureBlock {
                capture: 0..1,
                output: 0..1,
                started,
                started_unix_micros: Some(unix_micros),
                before: DeckSnapshot::default(),
                after: DeckSnapshot::default(),
                item_events: Vec::new(),
                event_error: None,
                refill_probes: Vec::new(),
                admitted: Vec::new(),
            })
            .collect(),
        transition: None,
    };
    assert!(render.blocks[0].started < render.blocks[1].started);
    assert!(render.blocks[0].started_unix_micros > render.blocks[1].started_unix_micros);
    let window = render.capture_window();
    assert_eq!(window, started..=later);
}

/// A steady capture of `frames` frames started at `started`, silent over `gap`.
fn steady_render(started: WallInstant, frames: usize, gap: Range<usize>) -> Render {
    let channels = usize::from(CHANNELS);
    let mut samples = vec![0.5; frames * channels];
    samples[gap.start * channels..gap.end * channels].fill(0.0);
    Render {
        capture_frame: 0,
        samples,
        blocks: vec![CaptureBlock {
            capture: 0..frames,
            output: 0..u64::try_from(frames).expect("frames fit u64"),
            started,
            started_unix_micros: None,
            before: DeckSnapshot::default(),
            after: DeckSnapshot::default(),
            item_events: Vec::new(),
            event_error: None,
            refill_probes: Vec::new(),
            admitted: Vec::new(),
        }],
        transition: None,
    }
}

#[kithara::test]
fn a_gap_inside_the_transition_window_fails_the_cold_switch_oracle() {
    let started = WallInstant::now();
    let control = steady_render(started, 8_192, 0..0);
    let switched = steady_render(started, 8_192, 2_048..3_072);
    let failures = cold_switch_failures(AAC_TO_FLAC, 1_024..4_096, &control, &switched);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contains("inserted an audible silent gap")),
        "a transition gap must fail the oracle: {failures:?}"
    );
}

#[kithara::test]
fn a_gap_outside_the_transition_window_is_not_charged_to_the_switch() {
    let started = WallInstant::now();
    let control = steady_render(started, 8_192, 0..0);
    let switched = steady_render(started, 8_192, 2_048..3_072);
    let failures = cold_switch_failures(AAC_TO_FLAC, 4_096..8_192, &control, &switched);
    assert!(
        failures.is_empty(),
        "silence the transition did not own must not fail the oracle: {failures:?}"
    );
}

fn target_rebuild_fixture(delay_ms: u64) -> HlsFixtureBuilder {
    fixture().delay_rules(vec![DelayRule {
        segment_eq: Some(TARGET_SWITCH_SEGMENT),
        segment_gte: None,
        variant: Some(FLAC),
        delay_ms,
    }])
}

/// Every segment of the target variant is slow, so the switch cannot be served
/// from anything the source variant already pulled: the transition has to plan,
/// fetch and prime the incoming variant over a link that never gets faster.
/// This is the shape a real switch has — the target is cold — whereas a rule
/// pinned to one segment index only bites when the switch happens to land on
/// exactly that segment.
fn cold_target_fixture(target: usize) -> HlsFixtureBuilder {
    fixture().delay_rules(vec![DelayRule {
        segment_eq: None,
        segment_gte: Some(0),
        variant: Some(target),
        delay_ms: COLD_TARGET_SEGMENT_DELAY_MS,
    }])
}

fn observe_cold_target(
    transition: Transition,
    server: &TestServerHelper,
    source: &CreatedHls,
) -> Vec<SegmentGateHandle> {
    let spec = source.spec();
    (0..spec.segments_per_variant)
        .map(|segment| {
            assert_eq!(
                eval_delay(&spec.delay_rules, transition.to, segment),
                COLD_TARGET_SEGMENT_DELAY_MS,
                "{} target variant {} segment {segment} must be delayed",
                transition.label,
                transition.to,
            );
            assert_eq!(
                eval_delay(&spec.delay_rules, transition.from, segment),
                0,
                "{} source variant {} segment {segment} must remain available",
                transition.label,
                transition.from,
            );
            let request = server.register_segment_gate(source.token(), transition.to, segment);
            request.release();
            request
        })
        .collect()
}

#[kithara::flash(true)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn prepare_paced_player(
    master_url: &url::Url,
    initial_variant: usize,
    backend: DecoderBackend,
    label: &str,
) -> PreparedPlayer {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend);

    let bus = EventBus::new(1_024);
    let mut events = bus.subscribe();
    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .cache_capacity(
            std::num::NonZeroUsize::new(switch::FIXTURE_RESOURCE_CAPACITY)
                .expect("fixture resources"),
        )
        .build();
    let downloader = TestServerHelper::new().await.modeled_downloader();
    let config =
        kithara::play::ResourceConfig::for_src(kithara::play::ResourceSrc::Url(master_url.clone()))
            .store(store)
            .downloader(downloader)
            .initial_abr_mode(AbrMode::manual(initial_variant))
            .decoder(
                kithara::audio::AudioDecoderConfig::builder()
                    .backend(backend)
                    .build(),
            )
            .events(bus)
            .build();
    let mut player = OfflinePlayer::new(
        HostConfig::offline(pools)
            .settings(
                HostSettings::builder()
                    .sample_rate(NonZeroU32::new(SAMPLE_RATE).expect("sample rate is non-zero"))
                    .build(),
            )
            .build(),
    )
    .await;
    let id = player.load_config(config).await;
    player
        .render_until_current(
            id,
            BLOCK_FRAMES,
            WallInstant::now() + kithara_integration_tests::offline::LOCAL_LOAD_DEADLINE,
        )
        .await;
    let abr = player
        .player()
        .current_abr_handle()
        .unwrap_or_else(|| panic!("{label} HLS audio must expose an ABR handle"));

    let mut pacer = Pacer::default();
    let deadline = WallInstant::now() + Duration::from_secs(15);
    let mut active_blocks = 0usize;
    let mut decoder_events = drain_decoder_events(&mut events, 0);
    loop {
        hang_tick!();
        let before = player.position();
        let block = render_paced(&player, &mut pacer, BLOCK_FRAMES).await;
        if player.position() > before {
            hang_reset!();
        }
        decoder_events.extend(drain_decoder_events(&mut events, 0));
        if block
            .iter()
            .any(|sample| sample.abs() > ACTIVE_SAMPLE_THRESHOLD)
        {
            active_blocks = active_blocks.saturating_add(1);
        } else {
            active_blocks = 0;
        }
        if abr.current_variant_index() == Some(initial_variant)
            && player.position() >= REQUEST_AT_SECS
            && active_blocks >= 2
        {
            break;
        }
        assert!(
            WallInstant::now() <= deadline,
            "timed out preparing {label}: initial={initial_variant}, current={:?}, position={:.3}",
            abr.current_variant_index(),
            player.position(),
        );
    }

    assert_initial_decoder(&decoder_events, initial_variant, backend, label);
    render_to_capture_frame(&mut player, &mut pacer, label).await;
    let capture_frame = source_frame(player.position(), label);
    PreparedPlayer {
        player,
        abr,
        events,
        pacer,
        capture_frame,
    }
}

#[kithara::flash(true)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn render_to_capture_frame(player: &mut OfflinePlayer, pacer: &mut Pacer, label: &str) {
    loop {
        hang_tick!();
        let current = usize::try_from(source_frame(player.position(), label))
            .unwrap_or_else(|_| panic!("{label} capture frame must be non-negative"));
        assert!(
            current <= CAPTURE_FRAME,
            "{label} passed fixed capture frame before the switch: current={current}, capture={CAPTURE_FRAME}",
        );
        let remaining = CAPTURE_FRAME.saturating_sub(current);
        if remaining == 0 {
            return;
        }
        let before = player.position();
        render_paced(player, pacer, remaining.min(BLOCK_FRAMES)).await;
        if player.position() > before {
            hang_reset!();
        }
    }
}

#[kithara::flash(true)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn capture_paced(prepared: &mut PreparedPlayer) -> PacedCapture {
    assert_eq!(
        kithara_test_utils::test::usdt::count("pcm_wait_started"),
        0,
        "device continuity setup must not wait for PCM"
    );
    let mut item_events = prepared.player.player().subscribe::<ItemEvent>();
    let mut blocks = Vec::with_capacity(OBSERVATION_FRAMES.div_ceil(BLOCK_FRAMES));
    let mut samples = Vec::with_capacity(OBSERVATION_FRAMES * usize::from(CHANNELS));
    let mut decoder_events = Vec::new();
    let mut hold_start = None;
    let mut refill_snapshots = 0usize;
    while samples.len() / usize::from(CHANNELS) < OBSERVATION_FRAMES {
        hang_tick!();
        let before = prepared.player.position();
        let frames = (OBSERVATION_FRAMES - samples.len() / usize::from(CHANNELS)).min(BLOCK_FRAMES);
        let capture_start = samples.len() / usize::from(CHANNELS);
        let output_start = prepared.player.host().position();
        let started = WallInstant::now();
        let started_unix_micros = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_micros());
        let snapshot_before = prepared.player.deck_snapshot();
        let block = render_paced(&prepared.player, &mut prepared.pacer, frames).await;
        let admitted_count = kithara_test_utils::test::usdt::count("chunk_admitted");
        let snapshot_after = prepared.player.deck_snapshot();
        let output_end = prepared.player.host().position();
        let short =
            snapshot_before
                .slots
                .iter()
                .zip(&snapshot_after.slots)
                .any(|(before, after)| {
                    before.mark.zip(after.mark).is_some_and(|(before, after)| {
                        before.lane.segment == after.lane.segment
                            && after.lane.frame.checked_sub(before.lane.frame).is_some_and(
                                |served| served < u64::try_from(frames).unwrap_or(u64::MAX),
                            )
                    })
                });
        let refill_probes = if short && refill_snapshots < 3 {
            refill_snapshots += 1;
            kithara_test_utils::test::usdt::events_of("feeder_refill_unavailable")
                .into_iter()
                .rev()
                .filter(|event| {
                    snapshot_after
                        .slots
                        .iter()
                        .filter_map(|slot| slot.mark)
                        .any(|mark| {
                            event.field("segment") == Some(mark.lane.segment.get())
                                && event.field("lane_frame") == Some(mark.lane.frame)
                        })
                })
                .take(8)
                .collect()
        } else {
            Vec::new()
        };
        let mut observed_events = Vec::new();
        let mut event_error = None;
        for _ in 0..32 {
            match item_events.try_recv() {
                Ok(envelope) => observed_events.push(envelope.event),
                Err(kithara::platform::tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(error) => {
                    event_error = Some(error.to_string());
                    break;
                }
            }
        }
        if observed_events.len() == 32 {
            event_error = Some("per-block ItemEvent capture reached 32 events".into());
        }
        blocks.push((
            CaptureBlock {
                capture: capture_start..capture_start + frames,
                output: output_start..output_end,
                started,
                started_unix_micros,
                before: snapshot_before,
                after: snapshot_after,
                item_events: observed_events,
                event_error,
                refill_probes,
                admitted: Vec::new(),
            },
            admitted_count,
        ));
        samples.extend_from_slice(&block);
        if prepared.player.position() > before {
            hang_reset!();
        }
        let lifecycle =
            drain_decoder_lifecycle(&mut prepared.events, samples.len() / usize::from(CHANNELS));
        if lifecycle.held {
            hold_start.get_or_insert(capture_start);
        }
        decoder_events.extend(lifecycle.changes);
    }
    assert_eq!(
        kithara_test_utils::test::usdt::count("pcm_wait_started"),
        0,
        "device continuity capture must not wait for PCM before or inside the graph"
    );
    let admissions = kithara_test_utils::test::usdt::events_of("chunk_admitted");
    assert!(
        !admissions.is_empty(),
        "paced capture must observe the lane packet admissions"
    );
    let mut through = 0;
    let mut ends = Vec::new();
    let blocks = blocks
        .into_iter()
        .map(|(mut block, count)| {
            extend_admitted_ends(&mut ends, &admissions[through..count]);
            through = count;
            block.admitted = ends.clone();
            block
        })
        .collect();
    PacedCapture {
        samples,
        decoder_events,
        blocks,
        hold_start,
    }
}

/// The end of the last packet each segment admitted so far.
fn extend_admitted_ends(
    ends: &mut Vec<(u64, u64)>,
    admissions: &[kithara_test_utils::test::usdt::ProbeEvent],
) {
    for event in admissions {
        let (Some(segment), Some(start), Some(frames)) = (
            event.field("segment"),
            event.field("lane_frame"),
            event.field("frames"),
        ) else {
            continue;
        };
        match ends.iter_mut().find(|(known, _)| *known == segment) {
            Some((_, end)) => *end = (*end).max(start + frames),
            None => ends.push((segment, start + frames)),
        }
    }
}

async fn capture_paced_control(mut prepared: PreparedPlayer, transition: Transition) -> Render {
    let label = format!("{}-control", transition.label);
    let PacedCapture {
        samples,
        decoder_events,
        blocks,
        hold_start,
    } = capture_paced(&mut prepared).await;
    assert_eq!(
        prepared.abr.current_variant_index(),
        Some(transition.from),
        "{label} must stay on the source variant",
    );
    assert!(
        decoder_events.is_empty(),
        "{label} must not recreate its decoder: {decoder_events:?}",
    );
    assert_eq!(
        hold_start, None,
        "{label} must not hold its decoder for a transition"
    );
    let result = Render {
        capture_frame: prepared.capture_frame,
        samples,
        blocks,
        transition: None,
    };
    prepared.close().await;
    result
}

async fn capture_paced_switch(mut prepared: PreparedPlayer, transition: Transition) -> Render {
    let label = format!("{}-switch", transition.label);
    prepared
        .abr
        .set_mode(AbrMode::manual(transition.to))
        .unwrap_or_else(|error| panic!("request {label}: {error}"));

    let PacedCapture {
        samples,
        decoder_events,
        blocks,
        hold_start,
    } = capture_paced(&mut prepared).await;
    assert_eq!(
        prepared.abr.current_variant_index(),
        Some(transition.to),
        "{label} must apply the target variant",
    );
    assert_eq!(
        decoder_events.len(),
        1,
        "{label} must recreate exactly one decoder: {decoder_events:?}",
    );
    let event = decoder_events[0];
    assert!(
        event.frame_end.saturating_add(heard_after_switch_frames()) <= OBSERVATION_FRAMES,
        "{label} switched too late to be heard: target_event_frame={}, window={OBSERVATION_FRAMES}",
        event.frame_end,
    );
    assert_eq!(
        event.cause,
        DecoderChangeCause::VariantSwitch,
        "{label} switch cause",
    );
    let expected_variant = u32::try_from(transition.to).expect("fixture variant fits u32");
    assert_eq!(
        event.variant,
        Some(expected_variant),
        "{label} target variant"
    );
    let transition_window = transition_window(&blocks, hold_start, &event, transition.to)
        .unwrap_or_else(|| {
            panic!(
                "{label} must hear the target variant after its transition began: hold_start={hold_start:?}, decoder_event={event:?}"
            )
        });
    let result = Render {
        capture_frame: prepared.capture_frame,
        samples,
        blocks,
        transition: Some(transition_window),
    };
    prepared.close().await;
    result
}

async fn capture_paced_cold_switch(
    prepared: PreparedPlayer,
    transition: Transition,
    requests: Vec<SegmentGateHandle>,
) -> Render {
    assert!(
        requests.iter().all(|request| request.requested() == 0),
        "{} target was already fetched before the switch",
        transition.label,
    );
    let render = capture_paced_switch(prepared, transition).await;
    assert!(
        requests.iter().any(|request| request.requested() > 0),
        "{} switch must request a delayed target segment",
        transition.label,
    );
    render
}

/// The capture frames a variant transition owns, read from the product's own
/// events: it opens on the block after which the decoder parked its playing
/// generation for the transition (or, when it never had to park, swapped the
/// decoder), and closes on the first block whose deck already played PCM of
/// the target variant. Silence outside it starved a decoder no transition was
/// holding, which a paced capture cannot tell from the host not scheduling it.
fn transition_window(
    blocks: &[CaptureBlock],
    hold_start: Option<usize>,
    decoder_change: &DecoderObservation,
    target: usize,
) -> Option<Range<usize>> {
    let change_start = blocks
        .iter()
        .find(|block| block.capture.end == decoder_change.frame_end)?
        .capture
        .start;
    let start = hold_start.map_or(change_start, |hold| hold.min(change_start));
    let end = blocks
        .iter()
        .find(|block| {
            block.after.slots.iter().any(|slot| {
                slot.source
                    .as_ref()
                    .is_some_and(|source| source.variant_index == Some(target))
            })
        })?
        .capture
        .end;
    (start < end).then_some(start..end)
}

fn cochlea_silent_buckets(samples: &[f32]) -> usize {
    let audio = ProbeAudio {
        samples: samples.to_vec(),
        channels: CHANNELS,
        sample_rate: SAMPLE_RATE,
    };
    count_silent_segments(
        &audio,
        &SegmentOpts::default().with_window_ms(COCHLEA_WINDOW_MS),
    )
}

#[kithara::test(
    tokio,
    multi_thread,
    native,
    serial,
    timeout(Long),
    hang_timeout_secs(3),
    tracing(
        "kithara_audio=debug,kithara_decode=debug,kithara_hls=debug,kithara_play=debug,render_refill=trace"
    )
)]
#[case::delayed_symphonia(platform = not(android), DecoderBackend::Symphonia, TARGET_SEGMENT_DELAY_MS, "delayed target rebuild" , target_source().await)]
#[case::delayed_android(platform = android, DecoderBackend::default(), TARGET_SEGMENT_DELAY_MS, "delayed target rebuild" , target_source().await)]
#[case::slow_symphonia(platform = not(android), DecoderBackend::Symphonia, SLOW_TARGET_SEGMENT_DELAY_MS, "manual AAC-to-FLAC switch" , slow_source().await)]
#[case::slow_android(platform = android, DecoderBackend::default(), SLOW_TARGET_SEGMENT_DELAY_MS, "manual AAC-to-FLAC switch" , slow_source().await)]
#[case::delayed_apple(platform = apple, DecoderBackend::Apple,
        TARGET_SEGMENT_DELAY_MS,
        "delayed target rebuild"
    , target_source().await)]
#[case::slow_apple(platform = apple, DecoderBackend::Apple,
        SLOW_TARGET_SEGMENT_DELAY_MS,
        "manual AAC-to-FLAC switch"
    , slow_source().await)]
async fn target_rebuild_keeps_player_output_continuous(
    #[case] backend: DecoderBackend,
    #[case] delay_ms: u64,
    #[case] label: &str,
    #[case] source: (TestServerHelper, CreatedHls),
) {
    let _refill_scope = kithara_test_utils::test::usdt::scope();
    let (_server, created) = source;
    let master_url = created.master_url();

    let (control, switched) = join!(
        prepare_paced_player(
            &master_url,
            AAC_TO_FLAC.from,
            backend,
            "target-rebuild-control"
        ),
        prepare_paced_player(
            &master_url,
            AAC_TO_FLAC.from,
            backend,
            "target-rebuild-switch"
        ),
    );
    let (control, switched) = join!(
        capture_paced_control(control, AAC_TO_FLAC),
        capture_paced_switch(switched, AAC_TO_FLAC),
    );
    assert_eq!(
        switched.capture_frame, control.capture_frame,
        "switch and no-switch control must start at the same source frame",
    );
    let control_silence = longest_silent_run(&control.samples);
    let switched_silence = longest_silent_run(&switched.samples);
    assert!(
        switched_silence <= control_silence.saturating_add(MAX_EXTRA_SILENT_FRAMES),
        "{label} inserted an audible silent gap: switched={switched_silence} frames, control={control_silence} frames, target_delay_ms={delay_ms}; switched: {}; control: {}",
        switched.silence_diagnostic(),
        control.silence_diagnostic(),
    );
    let control_buckets = cochlea_silent_buckets(&control.samples);
    let switched_buckets = cochlea_silent_buckets(&switched.samples);
    assert!(
        switched_buckets <= control_buckets,
        "Cochlea found switch-only silent buckets during {label}: switched={switched_buckets}, control={control_buckets}, target_delay_ms={delay_ms}",
    );
}

#[kithara::test(
    tokio,
    multi_thread,
    native,
    serial,
    timeout(Long),
    hang_timeout_secs(3),
    tracing(
        "kithara_audio=debug,kithara_decode=debug,kithara_hls=debug,kithara_play=debug,kithara_audio::pipeline::decode::transition=trace,kithara_audio::pipeline::source::variant=trace"
    )
)]
#[case::symphonia_pair_0(platform = not(android), DecoderBackend::Symphonia, cold_sources(0..2).await)]
#[case::symphonia_pair_1(platform = not(android), DecoderBackend::Symphonia, cold_sources(2..4).await)]
#[case::symphonia_pair_2(platform = not(android), DecoderBackend::Symphonia, cold_sources(4..6).await)]
#[case::android_pair_0(platform = android, DecoderBackend::default(), cold_sources(0..2).await)]
#[case::android_pair_1(platform = android, DecoderBackend::default(), cold_sources(2..4).await)]
#[case::android_pair_2(platform = android, DecoderBackend::default(), cold_sources(4..6).await)]
#[case::apple_pair_0(platform = apple, DecoderBackend::Apple, cold_sources(0..2).await)]
#[case::apple_pair_1(platform = apple, DecoderBackend::Apple, cold_sources(2..4).await)]
#[case::apple_pair_2(platform = apple, DecoderBackend::Apple, cold_sources(4..6).await)]
async fn cold_target_variant_switch_keeps_playback_uninterrupted(
    #[case] backend: DecoderBackend,
    #[case] sources: [(Transition, TestServerHelper, CreatedHls); 2],
) {
    let _refill_scope = kithara_test_utils::test::usdt::scope();
    let [
        (first, first_server, first_source),
        (second, second_server, second_source),
    ] = sources;
    let first_requests = observe_cold_target(first, &first_server, &first_source);
    let second_requests = observe_cold_target(second, &second_server, &second_source);
    let first_url = first_source.master_url();
    let second_url = second_source.master_url();
    let (first_control, second_control, first_switch, second_switch) = join!(
        prepare_paced_player(&first_url, first.from, backend, first.label),
        prepare_paced_player(&second_url, second.from, backend, second.label),
        prepare_paced_player(&first_url, first.from, backend, first.label),
        prepare_paced_player(&second_url, second.from, backend, second.label),
    );
    let (first_control, second_control, first_switched, second_switched) = join!(
        capture_paced_control(first_control, first),
        capture_paced_control(second_control, second),
        capture_paced_cold_switch(first_switch, first, first_requests),
        capture_paced_cold_switch(second_switch, second, second_requests),
    );
    let mut failures = Vec::new();
    for (transition, control, switched) in [
        (first, first_control, first_switched),
        (second, second_control, second_switched),
    ] {
        let window = switched
            .transition
            .clone()
            .expect("a switched capture records its transition window");
        failures.extend(cold_switch_failures(
            transition, window, &control, &switched,
        ));
    }
    if !failures.is_empty() {
        let (events, overflowed) = kithara_test_utils::test::usdt::recorded();
        let identity = [
            "NEXTEST_RUN_ID",
            "NEXTEST_BINARY_ID",
            "NEXTEST_TEST_NAME",
            "NEXTEST_ATTEMPT_ID",
            "NEXTEST_ATTEMPT",
            "NEXTEST_TOTAL_ATTEMPTS",
            "NEXTEST_STRESS_CURRENT",
        ]
        .map(|key| (key, std::env::var_os(key)));
        let evidence = format!(
            "case=cold_target_variant_switch_keeps_playback_uninterrupted backend={backend:?} pid={} overflowed={overflowed} nextest={identity:?}\n{events:#?}\n",
            std::process::id(),
        );
        let directory = std::env::var_os("KITHARA_HANG_DUMP_DIR")
            .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
        let written = std::path::absolute(directory)
            .and_then(|directory| {
                AudioArtifactSet::new(
                    &directory,
                    "cold-target-variant-switch",
                    SAMPLE_RATE,
                    CHANNELS,
                )
            })
            .and_then(|artifacts| {
                let history = artifacts.write_bytes("usdt-history.txt", evidence.as_bytes())?;
                audio_artifact_path(&history)
            });
        match written {
            Ok(path) => {
                tracing::error!(path = %path.display(), overflowed, "Cold-switch USDT history saved");
            }
            Err(error) => tracing::error!(%error, "Cold-switch USDT history export failed"),
        }
    }
    assert!(
        failures.is_empty(),
        "switching to a cold target variant interrupted playback (delay_ms={COLD_TARGET_SEGMENT_DELAY_MS}): {}",
        failures.join("; "),
    );
}

/// A deck renders full lane packets whatever the AAC decoder's chunking: FDK
/// splits each AAC frame into 363 and 661 frames, and a packet still carries
/// the render quantum, and the lead never passes the ring the product ships.
#[kithara::test(
    tokio,
    multi_thread,
    native,
    serial,
    timeout(Long),
    hang_timeout_secs(3)
)]
#[case::symphonia(platform = not(android), DecoderBackend::Symphonia)]
#[case::android(platform = android, DecoderBackend::default())]
#[case::apple(platform = apple, DecoderBackend::Apple)]
async fn aac_lane_packets_carry_the_render_quantum(
    #[case] backend: DecoderBackend,
    #[future(awt)] aac_source: (TestServerHelper, CreatedHls),
) {
    let _probe_scope = kithara_test_utils::test::usdt::scope();
    let (_server, created) = &aac_source;
    let prepared = prepare_paced_player(
        &created.master_url(),
        AAC_TO_FLAC.from,
        backend,
        "aac-packet-control",
    )
    .await;
    let control = capture_paced_control(prepared, AAC_TO_FLAC).await;

    let packets: Vec<(u64, u64, u64)> = kithara_test_utils::test::usdt::events_of("chunk_admitted")
        .iter()
        .filter_map(|event| {
            Some((
                event.field("segment")?,
                event.field("lane_frame")?,
                event.field("frames")?,
            ))
        })
        .filter(|&(_, _, frames)| frames > 0)
        .collect();
    assert!(
        packets.len() > OBSERVATION_FRAMES / BLOCK_FRAMES,
        "the deck admitted too few packets to judge: {packets:?}"
    );
    let packet = u64::try_from(BLOCK_FRAMES).expect("block fits u64");
    for pair in packets.windows(2) {
        let [(segment, start, frames), (next_segment, next_start, _)] = pair else {
            continue;
        };
        if segment != next_segment {
            continue;
        }
        assert_eq!(
            start + frames,
            *next_start,
            "lane packets in segment {segment} must be contiguous: {pair:?}"
        );
        assert_eq!(
            *frames, packet,
            "a lane packet that no cut ends carries the render quantum: {pair:?}"
        );
    }

    let horizon = (shipped_ring_chunks() + 1) * packet - 1;
    for block in &control.blocks {
        for (lead, admitted) in block.leads() {
            assert!(
                lead <= horizon,
                "the rendered lead {lead} passed the {horizon}-frame horizon (admitted end {admitted}): {}",
                block.diagnostic()
            );
        }
    }
}

/// The lane ring depth of a resource that leaves `audio_buffer_chunks` unset.
fn shipped_ring_chunks() -> u64 {
    let stream =
        kithara::file::FileConfig::for_src(kithara::file::FileSrc::Local("ring-depth.m4a".into()))
            .store(
                AssetStore::builder(pools())
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .build();
    let track = (
        kithara::audio::AudioConfig::<kithara::file::File<_>>::for_stream(stream).build(),
        kithara_render::TrackConfig::default(),
    );
    u64::try_from(track.1.audio_buffer_chunks().get()).expect("ring depth fits u64")
}

#[kithara::fixture]
async fn aac_source() -> (TestServerHelper, CreatedHls) {
    let server = TestServerHelper::new().await;
    let created = server
        .create_hls(cold_target_fixture(FLAC))
        .await
        .unwrap_or_else(|error| panic!("create AAC fixture: {error:?}"));
    (server, created)
}

/// The switched capture may not be quieter than the concurrent control over
/// `window`, the capture frames the transition owns.
fn cold_switch_failures(
    transition: Transition,
    window: Range<usize>,
    control: &Render,
    switched: &Render,
) -> Vec<String> {
    assert_eq!(
        switched.capture_frame, control.capture_frame,
        "{} switch and no-switch control must start at the same source frame",
        transition.label,
    );
    let control_window = control.capture_window();
    let switch_window = switched.capture_window();
    assert!(
        control_window.start() <= switch_window.end()
            && switch_window.start() <= control_window.end(),
        "{} must compare concurrent captures: control={control_window:?}, switch={switch_window:?}",
        transition.label,
    );
    let samples = window.start * usize::from(CHANNELS)..window.end * usize::from(CHANNELS);
    let control_samples = &control.samples[samples.clone()];
    let switched_samples = &switched.samples[samples];
    let mut failures = Vec::new();
    let control_silence = longest_silent_run(control_samples);
    let switched_silence = longest_silent_run(switched_samples);
    if switched_silence > control_silence.saturating_add(MAX_EXTRA_SILENT_FRAMES) {
        failures.push(format!(
            "{} inserted an audible silent gap in transition frames {window:?}: switched={switched_silence} frames, control={control_silence} frames; switched {}; control {}",
            transition.label,
            switched.silence_diagnostic(),
            control.silence_diagnostic(),
        ));
    }
    let control_buckets = cochlea_silent_buckets(control_samples);
    let switched_buckets = cochlea_silent_buckets(switched_samples);
    if switched_buckets > control_buckets {
        failures.push(format!(
            "{} produced switch-only silent buckets in transition frames {window:?}: switched={switched_buckets}, control={control_buckets}; switched {}; control {}",
            transition.label,
            switched.silence_diagnostic(),
            control.silence_diagnostic(),
        ));
    }
    failures
}

#[kithara::test(tokio, multi_thread, native, serial, platform = all, timeout(Long))]
async fn device_capture_exposes_a_starved_producer_as_missing_pcm() {
    let trace = kithara_test_utils::test::usdt::scope();
    let server = TestServerHelper::new().await;
    let control_source = server.create_hls(fixture()).await.expect("control HLS");
    let starved_source = server
        .create_hls(fixture().delay_rules(vec![DelayRule {
            segment_eq: None,
            segment_gte: Some(3),
            variant: None,
            delay_ms: 5_000,
        }]))
        .await
        .expect("starved HLS");
    let control_url = control_source.master_url();
    let starved_url = starved_source.master_url();
    let (control, starved) = join!(
        prepare_paced_player(&control_url, AAC_HIGH, DecoderBackend::default(), "control"),
        prepare_paced_player(&starved_url, AAC_HIGH, DecoderBackend::default(), "starved"),
    );
    let (control, starved) = join!(
        capture_paced_control(control, AAC_TO_FLAC),
        capture_paced_control(starved, AAC_TO_FLAC),
    );
    assert!(
        trace.events_of("pcm_wait_started").is_empty(),
        "device capture must not wait for PCM before or inside the graph"
    );
    drop(trace);
    assert!(
        control
            .samples
            .iter()
            .any(|sample| sample.abs() > ACTIVE_SAMPLE_THRESHOLD),
        "the undelayed control must contain the fixture signal: {}",
        control.silence_diagnostic(),
    );
    assert!(
        starved
            .blocks
            .iter()
            .any(|block| block.after.metrics.underruns() > block.before.metrics.underruns()),
        "the device must expose producer starvation as an underrun",
    );
    let failures = cold_switch_failures(AAC_TO_FLAC, 0..OBSERVATION_FRAMES, &control, &starved);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contains("inserted an audible silent gap")),
        "the unchanged PCM oracle must reject the starved capture: {failures:?}",
    );
}

async fn rebuild_source(delay_ms: u64) -> (TestServerHelper, CreatedHls) {
    let server = TestServerHelper::new().await;
    let created = server
        .create_hls(target_rebuild_fixture(delay_ms))
        .await
        .unwrap_or_else(|error| panic!("create target-rebuild fixture: {error}"));
    (server, created)
}

#[kithara::fixture]
async fn slow_source() -> (TestServerHelper, CreatedHls) {
    rebuild_source(SLOW_TARGET_SEGMENT_DELAY_MS).await
}

#[kithara::fixture]
async fn target_source() -> (TestServerHelper, CreatedHls) {
    rebuild_source(TARGET_SEGMENT_DELAY_MS).await
}

async fn cold_sources(
    transitions: Range<usize>,
) -> [(Transition, TestServerHelper, CreatedHls); 2] {
    let &[first, second] = &TRANSITIONS[transitions] else {
        panic!("one case covers exactly two cold transitions");
    };
    let (first, second) = join!(cold_source(first), cold_source(second));
    [first, second]
}

async fn cold_source(transition: Transition) -> (Transition, TestServerHelper, CreatedHls) {
    let server = TestServerHelper::new().await;
    let created = server
        .create_hls(cold_target_fixture(transition.to))
        .await
        .unwrap_or_else(|error| {
            panic!(
                "create cold-target fixture for {}: {error:?}",
                transition.label
            )
        });
    (transition, server, created)
}
