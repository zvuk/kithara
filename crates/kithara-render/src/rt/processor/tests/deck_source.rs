use std::{
    num::NonZeroUsize,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use firewheel::{
    dsp::{buffer::ConstSequentialBuffer, declick::DeclickValues},
    log::{RealtimeLoggerConfig, realtime_logger},
    node::{
        AudioNode, AudioNodeProcessor, EmptyConfig, NUM_SCRATCH_BUFFERS, ProcExtra, ProcessStatus,
    },
};
use kithara_command::Protocol;
use kithara_effects::{DeckEffect, filter::FilterKnob};
use kithara_signal::{FaderValue, FrameCount};
use kithara_warp::RenderContext;

use super::{
    A, B, BLOCK, Batch, DeckEqChange, DeckEvent, DeckMixerConfig, DeckPart, DeckRefusal, Fade,
    GainDb, InstantSamples, LEVEL, NonZeroU32, Outcome, OutputContext, ProcBuffers, ProcStore,
    Rejection, Returned, SegmentId, SessionEpoch, SessionFrame, SessionInbox, Slot, TestEnds,
    TestMixer, When, at, dc_start, filter::bits, frame_at, kithara, mixer, mixer_with_config,
    mixer_with_shape, outcome_of, pcm_samples, pools, proc_info, receipts, render, render_frames,
    render_realtime, send, send_on, shape, start_dc,
};
use crate::{
    PlayerNode,
    bridge::{
        CrossfaderGain, CurveShape, DeckMixSettingsChange, DeckParameter, DeckProgram,
        DeckProtocol, ParameterKnot, RouteKnob, SlotSnapshot, SourceGeneration, Trim,
    },
    rt::{
        DeckSource, MixerInputs, PreparedSource, SourceLayout, SourceSwap,
        test_effects::{Scaled, TRANSITION as N, feedback_delay, heard},
    },
};

const DC: f32 = 1.0;
const OLD: f32 = 0.25;
const NEW: f32 = 0.75;

struct FixtureSource {
    start: usize,
    end: usize,
    dry: [f32; 2],
    bypass: [f32; 2],
    drops: Option<Arc<AtomicUsize>>,
}

impl Drop for FixtureSource {
    fn drop(&mut self) {
        if let Some(drops) = &self.drops {
            drops.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl DeckSource for FixtureSource {
    fn release_notes(&mut self, _at: SessionFrame) {}

    fn render_stereo(
        &mut self,
        bus: [&mut [f32]; 2],
        range: Range<usize>,
        context: Option<&RenderContext<'_>>,
        mut bypass: Option<[&mut [f32]; 2]>,
    ) -> bool {
        let origin = context.map_or(0, |context| {
            usize::try_from(i64::from(context.output_frames().start)).unwrap_or(0)
        });
        let [left, right] = bus;
        let mut sounded = false;
        for index in range {
            let frame = origin.saturating_add(index);
            if frame >= self.start && frame < self.end {
                left[index] = self.dry[0];
                right[index] = self.dry[1];
                sounded |= self.dry != [0.0; 2];
            }
            if let Some([bypass_left, bypass_right]) = bypass.as_mut() {
                bypass_left[index] = self.bypass[0];
                bypass_right[index] = self.bypass[1];
            }
        }
        sounded
    }
}

fn source(start: usize, end: usize, dry: [f32; 2], bypass: [f32; 2]) -> FixtureSource {
    FixtureSource {
        start,
        end,
        dry,
        bypass,
        drops: None,
    }
}

fn dc_source(value: f32) -> FixtureSource {
    source(0, usize::MAX, [value; 2], [0.0; 2])
}

fn prepared(source: FixtureSource, bypass: bool) -> PreparedSource {
    PreparedSource {
        layout: SourceLayout {
            bypass,
            latency_frames: FrameCount::new(0),
        },
        source: Box::new(source),
    }
}

fn deck(
    config: DeckMixerConfig,
    fx: Vec<Box<dyn DeckEffect>>,
    source: Option<PreparedSource>,
    events: usize,
) -> (TestMixer, TestEnds) {
    let (mut ring, inbox) = kithara_command::scoped_channel(
        kithara_command::ScopedConfig::builder()
            .scope(
                kithara_command::ChannelConfig::builder()
                    .targets(config.slots().get())
                    .capacity(NonZeroUsize::new(64).expect("capacity"))
                    .build(),
            )
            .build(),
    );
    let scope = ring.open(config.slots().get()).expect("deck scope");
    let (deck, mut inputs) = MixerInputs::new(scope, config, fx);
    for _ in 0..events {
        crate::mock::report(
            &mut inputs,
            DeckEvent::Ended {
                slot: A,
                at: frame_at(0),
            },
        )
        .expect("event ring");
    }
    let inputs = match source {
        Some(source) => inputs.with_source(source),
        None => inputs,
    };
    let mixer = crate::rt::DeckMixer::new(inputs, shape(), &pools()).expect("mixer pools");
    (
        TestMixer {
            mixer,
            inbox: crate::mock::TestSessionInbox(inbox),
        },
        TestEnds { ring, deck },
    )
}

fn swap_part(expected: SourceGeneration, value: f32, config: DeckMixerConfig) -> DeckPart {
    DeckPart::SwapSource {
        expected,
        next: expected.checked_next().expect("next generation"),
        prepared: SourceSwap::prepare(
            Some(prepared(dc_source(value), false)),
            config,
            shape(),
            &pools(),
            FrameCount::new(0),
        )
        .expect("swap pools"),
    }
}

fn planes(mixer: &mut TestMixer, start: usize, frames: usize, count: usize) -> Vec<Vec<f32>> {
    let mut channels = vec![vec![0.0; frames]; count];
    let inputs: [&[f32]; 0] = [];
    let mut outputs: Vec<&mut [f32]> = channels.iter_mut().map(Vec::as_mut_slice).collect();
    let mut buffers = ProcBuffers {
        inputs: &inputs,
        outputs: &mut outputs,
    };
    mixer.inbox.0.drain();
    render_realtime(mixer, SessionEpoch::new(0), start, frames, &mut buffers);
    channels
}

fn route(unit: usize, value: f32) -> DeckPart {
    DeckPart::Fx(crate::bridge::DeckFxChange::Route {
        unit,
        value: RouteKnob::checked(value).expect("route"),
    })
}

fn refused(outcome: &Outcome<DeckProtocol>) -> bool {
    matches!(
        outcome,
        Outcome::Rejected(Rejection::Refused(DeckRefusal::StaleGeneration))
    )
}

fn same(left: &[Vec<f32>], right: &[Vec<f32>]) {
    for (left, right) in left.iter().zip(right) {
        assert_eq!(bits(left), bits(right));
    }
}

fn send_strip(ends: &mut TestEnds) {
    let layout = ends.deck.snapshot.read().eq.layout().expect("EQ layout");
    let strip = vec![
        DeckPart::Mix(DeckMixSettingsChange::Trim(
            Trim::checked(0.8).expect("trim"),
        )),
        DeckPart::Mix(DeckMixSettingsChange::Volume(FaderValue::from(0.9))),
        DeckPart::Mix(DeckMixSettingsChange::Crossfader(
            CrossfaderGain::checked(0.5).expect("crossfader"),
        )),
        DeckPart::Mix(DeckMixSettingsChange::Filter(FilterKnob::DEFAULT)),
        DeckPart::Eq(DeckEqChange::Gain {
            band: 0,
            layout,
            gain: GainDb::checked(-3.0).expect("eq"),
        }),
        route(0, 0.5),
        route(1, -0.6),
    ];
    send(ends, When::Next, strip);
}

fn trim_program(ends: &mut TestEnds, start: usize, end: usize, right: f64) -> DeckPart {
    let snapshot = ends.deck.snapshot.read();
    DeckPart::Program {
        epoch: snapshot.epoch.expect("axis"),
        authority: snapshot
            .parameter(DeckParameter::Trim)
            .and_then(|field| field.authority()),
        program: DeckProgram::new(
            DeckParameter::Trim,
            vec![
                ParameterKnot::new(frame_at(start), 1.0, CurveShape::LINEAR).expect("left"),
                ParameterKnot::new(frame_at(end), right, CurveShape::HOLD).expect("right"),
            ],
        )
        .expect("trim"),
    }
}

fn attach(slot: Slot) -> DeckPart {
    DeckPart::Attach {
        item_id: kithara_events::TrackId::allocate(),
        slot,
        pcm: pcm_samples(1.0, &[LEVEL; 8192], false),
        segment: SegmentId::FIRST,
    }
}

fn process(mut mixer: TestMixer, start: usize, channels: &mut [Vec<f32>]) -> ProcessStatus {
    mixer.inbox.0.drain();
    let TestMixer {
        mixer: mut deck,
        mut inbox,
    } = mixer;
    inbox.0.drain();
    let mut info = proc_info();
    info.frames = channels[0].len();
    info.clock_samples = InstantSamples(i64::try_from(start).expect("start"));
    let (logger, _logger) = realtime_logger(RealtimeLoggerConfig::default());
    let mut store = ProcStore::with_capacity(4);
    super::super::super::install_render_context(&mut store, 65).expect("context slot");
    super::super::super::publish_render_context(
        &mut store,
        OutputContext::new(
            frame_at(start)..frame_at(start + info.frames),
            info.sample_rate,
            SessionEpoch::new(0),
            None,
        )
        .expect("range"),
        &[],
    )
    .expect("published context");
    assert!(store.insert(inbox).is_ok(), "session inbox fits the store");
    let mut extra = ProcExtra {
        logger,
        store,
        scratch_buffers: ConstSequentialBuffer::<f32, NUM_SCRATCH_BUFFERS>::new(info.frames),
        declick_values: DeclickValues::new(NonZeroU32::new(16).expect("declick")),
    };
    let inputs: [&[f32]; 0] = [];
    let mut outputs: Vec<&mut [f32]> = channels.iter_mut().map(Vec::as_mut_slice).collect();
    deck.process(
        &info,
        ProcBuffers {
            inputs: &inputs,
            outputs: &mut outputs,
        },
        &mut extra,
    )
}

#[kithara::test]
fn zero_slots_prepare_and_render_offline() {
    let config = DeckMixerConfig::builder().slots(0usize).build();
    let (mut mixer, mut ends) = deck(config, Vec::new(), None, 16);
    let _ = render(&mut mixer, 0);
    assert_eq!(config.slots().get(), 0);
    assert!(ends.deck.snapshot.read().slots.is_empty());
    assert!(
        crate::bridge::DeckSnapshot::new(0usize, config.eq_bands())
            .slots
            .is_empty()
    );
    assert_eq!(ends.events.drain().count(), 16);
}

#[kithara::test]
fn instrument_and_player_have_identical_strip_pcm() {
    let config = DeckMixerConfig::default();
    let units = || vec![Scaled::boxed(1.0, &heard()), Scaled::boxed(1.0, &heard())];
    let (mut player, mut player_ends) = mixer_with_shape(config, units(), 64, shape());
    let (mut instrument, mut instrument_ends) =
        deck(config, units(), Some(prepared(dc_source(DC), false)), 0);
    send_strip(&mut player_ends);
    send_strip(&mut instrument_ends);
    send(&mut player_ends, When::Next, dc_start(&[A]));
    render(&mut player, 0);
    render(&mut instrument, 0);
    drop((receipts(&mut player_ends), receipts(&mut instrument_ends)));
    for block in 1..4 {
        same(
            &planes(&mut player, block * BLOCK, BLOCK, 6),
            &planes(&mut instrument, block * BLOCK, BLOCK, 6),
        );
    }
    for offset in (0..BLOCK).step_by(37) {
        let frames = 37.min(BLOCK - offset);
        same(
            &planes(&mut player, 4 * BLOCK + offset, frames, 6),
            &planes(&mut instrument, 4 * BLOCK + offset, frames, 6),
        );
    }
}

#[kithara::test]
fn dry_silence_finishes_tails_and_route_ramps() {
    let (mut mixer, mut ends) = deck(
        DeckMixerConfig::default(),
        vec![feedback_delay(64, 0.5)],
        Some(prepared(source(0, 2 * BLOCK, [DC; 2], [0.0; 2]), false)),
        0,
    );
    send(&mut ends, When::Next, vec![route(0, 0.8)]);
    render(&mut mixer, 0);
    render(&mut mixer, BLOCK);
    assert!(
        render(&mut mixer, 2 * BLOCK)
            .iter()
            .any(|sample| *sample != 0.0)
    );
    assert!(mixer.mixer.deck.render.has_tail());
    send(&mut ends, at(3 * BLOCK), vec![route(0, 0.0)]);
    render_frames(&mut mixer, 3 * BLOCK, N);
    assert_eq!(ends.deck.snapshot.read().fx[0].route.value(), Some(0.0));
}

#[kithara::test]
fn missing_context_advances_strip_without_consuming_player_pcm() {
    let (mut mixer, mut ends) = mixer();
    start_dc(&mut mixer, &mut ends, &[A]);
    let program = trim_program(&mut ends, BLOCK, 4 * BLOCK, 0.25);
    send(&mut ends, When::Next, vec![program]);
    render(&mut mixer, BLOCK);
    drop(receipts(&mut ends));
    let before = mixer.track(A).expect("track").position();
    let mut left = vec![0.0; BLOCK];
    let mut right = vec![0.0; BLOCK];
    let mut outputs = [&mut left[..], &mut right[..]];
    let mut buffers = ProcBuffers {
        inputs: &[],
        outputs: &mut outputs,
    };
    mixer.inbox.0.drain();
    let level = mixer.inbox.scope(mixer.mixer.scope).expect("live scope");
    mixer
        .mixer
        .render_block(Some(level), None, frame_at(2 * BLOCK), &mut buffers, BLOCK);
    assert_eq!(mixer.track(A).expect("track").position(), before);
    let snapshot = ends.deck.snapshot.read();
    assert_eq!(snapshot.blocks, 3);
    assert!(
        snapshot
            .parameter(DeckParameter::Trim)
            .and_then(|field| field.program())
            .is_some()
    );
}

#[kithara::test]
fn short_outputs_do_not_consume_or_publish_partial_audio() {
    let (mut mixer, mut ends) = mixer();
    start_dc(&mut mixer, &mut ends, &[A]);
    let before = mixer.track(A).expect("track").position();
    let mut left = [7.0; 8];
    let mut right = [7.0; 8];
    let mut outputs = [&mut left[..], &mut right[..]];
    let mut buffers = ProcBuffers {
        inputs: &[],
        outputs: &mut outputs,
    };
    mixer.inbox.0.drain();
    let level = mixer.inbox.scope(mixer.mixer.scope).expect("live scope");
    let context = OutputContext::new(
        frame_at(BLOCK)..frame_at(2 * BLOCK),
        shape().sample_rate,
        SessionEpoch::new(0),
        None,
    )
    .expect("range");
    mixer.mixer.render_block(
        Some(level),
        Some(&RenderContext::new(context, &[]).expect("context")),
        frame_at(BLOCK),
        &mut buffers,
        BLOCK,
    );
    assert_eq!(mixer.track(A).expect("track").position(), before);
    assert_eq!(ends.deck.snapshot.read().slots[0].position, before);
    assert!(
        left.iter()
            .chain(&right)
            .all(|sample| sample.to_bits() != DC.to_bits())
    );
}

#[kithara::test]
fn bypass_only_audio_survives_silent_dry_status() {
    let (mut mixer, mut ends) = deck(
        DeckMixerConfig::default(),
        vec![Scaled::boxed(1.0, &heard())],
        Some(prepared(source(0, usize::MAX, [0.0; 2], [0.3, 0.4]), true)),
        0,
    );
    send(&mut ends, When::Next, vec![route(0, -0.5)]);
    render(&mut mixer, 0);
    drop(receipts(&mut ends));
    let mut channels = vec![vec![0.0; BLOCK]; 6];
    let status = process(mixer, BLOCK, &mut channels);
    assert!(!matches!(status, ProcessStatus::ClearAllOutputs));
    assert!(channels[..4].iter().flatten().all(|sample| *sample == 0.0));
    assert!(
        channels[4]
            .iter()
            .all(|sample| sample.to_bits() == 0.3f32.to_bits())
    );
    assert!(
        channels[5]
            .iter()
            .all(|sample| sample.to_bits() == 0.4f32.to_bits())
    );
}

#[kithara::test]
fn bypass_pair_follows_all_sends_and_respects_channel_limit() {
    const UNITS: usize = 2;
    let config = DeckMixerConfig::default();
    let (mut mixer, mut ends) = deck(
        config,
        (0..UNITS).map(|_| Scaled::boxed(1.0, &heard())).collect(),
        Some(prepared(source(0, usize::MAX, [DC; 2], [0.3, 0.4]), true)),
        0,
    );
    send(&mut ends, When::Next, vec![route(0, -0.5), route(1, -0.5)]);
    render(&mut mixer, 0);
    let rendered = planes(&mut mixer, BLOCK, BLOCK, 2 * (UNITS + 2));
    let bypass = 2 * (UNITS + 1);
    assert!(
        rendered[bypass]
            .iter()
            .all(|sample| sample.to_bits() == 0.3f32.to_bits())
    );
    assert!(
        rendered[bypass + 1]
            .iter()
            .all(|sample| sample.to_bits() == 0.4f32.to_bits())
    );
    let (mut ring, _inbox) = kithara_command::scoped_channel::<DeckProtocol, DeckProtocol>(
        kithara_command::ScopedConfig::builder()
            .scope(kithara_command::ChannelConfig::builder().targets(4).build())
            .build(),
    );
    let scope = ring.open(4).expect("deck scope");
    let crowded = (0..crate::MAX_FX_UNITS)
        .map(|_| Scaled::boxed(1.0, &heard()))
        .collect();
    let (_ends, inputs) = MixerInputs::new(scope, config, crowded);
    let node = PlayerNode::<crate::test_pools::TestPools, crate::mock::TestSessionInbox>::new(
        inputs.with_source(prepared(dc_source(DC), true)),
        pools(),
    );
    let error = node.info(&EmptyConfig).expect_err("channel limit");
    assert!(error.0.to_string().contains("need more send outputs"));
}

#[kithara::test]
#[case::interior(2 * BLOCK + 32)]
#[case::boundary(2 * BLOCK)]
#[case::next(2 * BLOCK + 1)]
fn swap_changes_only_the_dry_source_at_the_applied_frame(#[case] at_frame: usize) {
    let config = DeckMixerConfig::default();
    let (mut mixer, mut ends) = deck(config, Vec::new(), Some(prepared(dc_source(OLD), false)), 0);
    render(&mut mixer, 0);
    let previous = render(&mut mixer, BLOCK);
    send(
        &mut ends,
        at(at_frame),
        vec![swap_part(SourceGeneration::INITIAL, NEW, config)],
    );
    let block = render(&mut mixer, 2 * BLOCK);
    let cut = at_frame - 2 * BLOCK;
    assert!(
        block[..cut]
            .iter()
            .all(|sample| sample.to_bits() == previous[0].to_bits())
    );
    assert!(
        block[cut..]
            .iter()
            .all(|sample| sample.to_bits() == block[cut.min(BLOCK - 1)].to_bits())
    );
    assert_ne!(previous[0].to_bits(), block[BLOCK - 1].to_bits());
}

#[kithara::test]
fn retired_source_returns_in_the_original_receipt() {
    let drops = Arc::new(AtomicUsize::new(0));
    let mut retired = dc_source(OLD);
    retired.drops = Some(Arc::clone(&drops));
    let config = DeckMixerConfig::default();
    let (mut mixer, mut ends) = deck(config, Vec::new(), Some(prepared(retired, false)), 0);
    render(&mut mixer, 0);
    let seq = send(
        &mut ends,
        at(BLOCK),
        vec![swap_part(SourceGeneration::INITIAL, NEW, config)],
    );
    render(&mut mixer, BLOCK);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    let replies = receipts(&mut ends);
    assert!(replies.iter().any(|(answered, _, parts)| {
        *answered == seq
            && parts
                .iter()
                .any(|part| matches!(part, DeckPart::Returned(Returned::Source(_))))
    }));
    drop(replies);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[kithara::test]
fn rejected_swap_returns_candidate_and_preserves_incumbent() {
    let config = DeckMixerConfig::default();
    let (mut mixer, mut ends) = deck(config, Vec::new(), Some(prepared(dc_source(OLD), false)), 0);
    render(&mut mixer, 0);
    send(
        &mut ends,
        at(BLOCK),
        vec![swap_part(SourceGeneration::INITIAL, NEW, config)],
    );
    let incumbent = render(&mut mixer, BLOCK);
    drop(receipts(&mut ends));
    let live = SourceGeneration::INITIAL
        .checked_next()
        .expect("generation");
    let seq = send(
        &mut ends,
        at(2 * BLOCK),
        vec![DeckPart::SwapSource {
            expected: SourceGeneration::INITIAL,
            next: live.checked_next().expect("next"),
            prepared: SourceSwap::prepare(
                Some(prepared(dc_source(DC), false)),
                config,
                shape(),
                &pools(),
                FrameCount::new(0),
            )
            .expect("swap pools"),
        }],
    );
    let after = render(&mut mixer, 2 * BLOCK);
    let replies = receipts(&mut ends);
    assert!(refused(outcome_of(&replies, seq)));
    assert!(replies.iter().any(|(answered, _, parts)| {
        *answered == seq
            && parts
                .iter()
                .any(|part| matches!(part, DeckPart::SwapSource { .. }))
    }));
    assert_eq!(bits(&after), bits(&incumbent));
    assert_eq!(mixer.mixer.deck.generation, live);
}

#[kithara::test]
fn stale_attach_start_and_deferred_work_cannot_cross_a_swap() {
    let config = DeckMixerConfig::default();
    let (mut mixer, mut ends) = mixer_with_config(config, 64);
    start_dc(&mut mixer, &mut ends, &[A]);
    send(&mut ends, When::Next, vec![attach(B)]);
    render(&mut mixer, BLOCK);
    drop(receipts(&mut ends));
    let chain = send_on(
        &mut ends,
        When::Deferred,
        &[(B, None)],
        vec![DeckPart::Chain { from: A, to: B }],
    );
    render(&mut mixer, 2 * BLOCK);
    send(
        &mut ends,
        at(3 * BLOCK),
        vec![swap_part(SourceGeneration::INITIAL, NEW, config)],
    );
    render(&mut mixer, 3 * BLOCK);
    let stale_attach = send(&mut ends, When::Next, vec![attach(A)]);
    let start = send(
        &mut ends,
        When::Next,
        vec![DeckPart::Start {
            slot: A,
            fade: Fade::Declick,
        }],
    );
    render(&mut mixer, 4 * BLOCK);
    let replies = receipts(&mut ends);
    assert!(refused(outcome_of(&replies, chain)));
    assert!(refused(outcome_of(&replies, stale_attach)));
    assert!(refused(outcome_of(&replies, start)));
    assert!(
        ends.deck
            .snapshot
            .read()
            .slots
            .iter()
            .all(|slot| *slot == SlotSnapshot::default())
    );
}

#[kithara::test]
fn stale_starts_cannot_supersede_the_new_generation() {
    let (mut sender, _inbox) = kithara_command::channel::<DeckProtocol>(
        kithara_command::ChannelConfig::builder().targets(1).build(),
    );
    let guarded = |generation| Batch {
        basis: Vec::new(),
        commands: vec![
            DeckPart::Start {
                slot: A,
                fade: Fade::Declick,
            },
            DeckPart::SourceGuard(generation),
        ],
    };
    let next = SourceGeneration::INITIAL
        .checked_next()
        .expect("generation");
    let first = sender
        .send(When::Next, guarded(SourceGeneration::INITIAL))
        .expect("seq");
    let second = sender.send(When::Next, guarded(next)).expect("seq");
    let earlier = guarded(SourceGeneration::INITIAL);
    let later = guarded(next);
    assert!(!<DeckProtocol as Protocol>::replaces(
        (second, When::Next, &later),
        (first, When::Next, &earlier)
    ));
    let swapped = Batch {
        basis: Vec::new(),
        commands: vec![
            DeckPart::Start {
                slot: A,
                fade: Fade::Declick,
            },
            swap_part(SourceGeneration::INITIAL, NEW, DeckMixerConfig::default()),
        ],
    };
    let third = sender
        .send(
            When::Next,
            Batch {
                basis: Vec::new(),
                commands: vec![DeckPart::Start {
                    slot: A,
                    fade: Fade::Declick,
                }],
            },
        )
        .expect("seq");
    assert!(!<DeckProtocol as Protocol>::replaces(
        (third, When::Next, &swapped),
        (first, When::Next, &earlier)
    ));
}

#[kithara::test]
fn source_swap_preserves_running_strip_programs_and_returns() {
    let config = DeckMixerConfig::default();
    let make = || {
        deck(
            config,
            vec![feedback_delay(64, 0.5)],
            Some(prepared(dc_source(DC), false)),
            0,
        )
    };
    let (mut swapped, mut swapped_ends) = make();
    let (mut held, mut held_ends) = make();
    send(&mut swapped_ends, When::Next, vec![route(0, -0.7)]);
    send(&mut held_ends, When::Next, vec![route(0, -0.7)]);
    render(&mut swapped, 0);
    render(&mut held, 0);
    drop((receipts(&mut swapped_ends), receipts(&mut held_ends)));
    let swapped_program = trim_program(&mut swapped_ends, BLOCK, 3 * BLOCK, 0.4);
    send(&mut swapped_ends, at(BLOCK), vec![swapped_program]);
    let held_program = trim_program(&mut held_ends, BLOCK, 3 * BLOCK, 0.4);
    send(&mut held_ends, at(BLOCK), vec![held_program]);
    send(
        &mut swapped_ends,
        at(BLOCK + 32),
        vec![swap_part(SourceGeneration::INITIAL, DC, config)],
    );
    same(
        &planes(&mut swapped, BLOCK, BLOCK, 4),
        &planes(&mut held, BLOCK, BLOCK, 4),
    );
    assert!(receipts(&mut swapped_ends).iter().any(|(_, _, parts)| {
        parts
            .iter()
            .any(|part| matches!(part, DeckPart::Returned(Returned::Source(_))))
    }));
}

#[kithara::test]
fn player_replacement_clears_obsolete_slot_snapshots() {
    let (mut mixer, mut ends) = mixer();
    start_dc(&mut mixer, &mut ends, &[A]);
    assert_ne!(ends.deck.snapshot.read().slots[0], SlotSnapshot::default());
    send(
        &mut ends,
        at(BLOCK),
        vec![swap_part(
            SourceGeneration::INITIAL,
            NEW,
            DeckMixerConfig::default(),
        )],
    );
    render(&mut mixer, BLOCK);
    assert!(
        ends.deck
            .snapshot
            .read()
            .slots
            .iter()
            .all(|slot| *slot == SlotSnapshot::default())
    );
}

#[kithara::test]
fn zero_slot_offline_prepare_runs_without_a_worker() {
    let config = DeckMixerConfig::builder().slots(0usize).build();
    let (mut sender, inbox) = kithara_command::scoped_channel(
        kithara_command::ScopedConfig::builder()
            .scope(
                kithara_command::ChannelConfig::builder()
                    .targets(config.slots().get())
                    .capacity(NonZeroUsize::new(64).expect("capacity"))
                    .build(),
            )
            .build(),
    );
    let scope = sender.open(config.slots().get()).expect("deck scope");
    let (mut ends, inputs) = MixerInputs::new(scope, config, Vec::new());
    let (node, mut offline) = PlayerNode::<
        crate::test_pools::TestPools,
        crate::mock::TestSessionInbox,
    >::offline(inputs, pools());
    let stream = shape();
    node.prepare_stream(stream).expect("offline stream");
    let info = firewheel::StreamInfo {
        sample_rate: stream.sample_rate,
        max_block_frames: stream.max_block_frames,
        ..firewheel::StreamInfo::default()
    };
    let _processor = node
        .construct_processor(
            &EmptyConfig,
            firewheel::node::ConstructProcessorContext::new(
                firewheel::node::NodeID::DANGLING,
                &info,
                &mut None,
            ),
        )
        .expect("offline processor");
    let mut inbox = crate::mock::TestSessionInbox(inbox);
    inbox.0.drain();
    let frames = 32;
    let prepared = offline
        .prepare(&mut inbox, SessionFrame::new(0), frames, stream.sample_rate)
        .expect("offline preparation");
    assert_eq!(prepared, frames);
    assert!(ends.snapshot.read().slots.is_empty());
}
