use kithara_effects::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxSlot, FxSlotParam,
    MasterFx, MasterSlot, tone::ToneConfig,
};
use kithara_platform::sync::{Arc, Mutex};

use super::{
    A, BLOCK, Batch, CrossfadeCurve, CrossfadeSettings, DeckEqChange, DeckMixerConfig, DeckPart,
    DeckRefusal, Fade, GainDb, NonZeroU32, Outcome, OutputContext, ProcBuffers, Rejection,
    Returned, Seconds, SegmentId, SessionEpoch, SmootherConfig, StreamShape, TestEnds, TestMixer,
    ToPrimitive, When, assert_applied_at, at, dc_start, filter::bits, frame_at, kithara,
    outcome_of, pcm_samples, pcm_start, pools, receipts, render, render_frames, send, shape,
    start_dc,
};
use crate::{
    bridge::{
        CurveShape, DeckFxChange, DeckParameter, DeckProgram, DeckProtocol, FxCellChange,
        FxRackSnapshot,
        FxSlotAddress::{Master, Rack},
        FxSlotChange, FxSlotRefusal, FxTarget, ParameterCurveError, ParameterKnot, ProgramVerdict,
        RouteKnob,
    },
    mock::mixer_with_shape,
    rt::{
        DeckMixer, FxSlotStore, MixerInputs,
        test_effects::{Scaled, TRANSITION as N, feedback_delay, heard},
    },
};

struct Probe {
    parameters: Vec<FxParamDescriptor>,
    line: Vec<f32>,
    cursor: usize,
    gain: f32,
    rates: Arc<Mutex<Vec<u32>>>,
}

impl Probe {
    fn boxed(parameters: usize, delay: usize, rates: &Arc<Mutex<Vec<u32>>>) -> Box<dyn DeckEffect> {
        let descriptor =
            FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, Some(FxParamMapping::Linear))
                .expect("a finite test domain");
        Box::new(Self {
            parameters: vec![descriptor; parameters],
            line: vec![0.0; delay],
            cursor: 0,
            gain: 1.0,
            rates: Arc::clone(rates),
        })
    }
}

impl DeckEffect for Probe {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, [left, right]: [&[f32]; 2], [wet_left, wet_right]: [&mut [f32]; 2]) {
        for frame in 0..left.len() {
            let late = self
                .line
                .get_mut(self.cursor)
                .map_or(left[frame], |slot| std::mem::replace(slot, left[frame]));
            self.cursor = (self.cursor + 1) % self.line.len().max(1);
            wet_left[frame] = late * self.gain;
            wet_right[frame] = (late + right[frame] - left[frame]) * self.gain;
        }
    }

    fn reset(&mut self) {
        self.line.fill(0.0);
    }

    fn set(&mut self, change: FxParamChange) {
        if change.index == 0 {
            self.gain = change.value.to_f32().expect("a bounded gain");
        }
    }

    fn tail_exhausted(&self) -> bool {
        self.line.iter().all(|sample| *sample == 0.0)
    }

    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        self.rates.lock().push(sample_rate.get());
    }
}

fn rates() -> Arc<Mutex<Vec<u32>>> {
    Arc::new(Mutex::new(Vec::new()))
}

fn shape_at(hz: u32) -> StreamShape {
    StreamShape::new(
        NonZeroU32::new(512).expect("block"),
        NonZeroU32::new(hz).expect("rate"),
    )
}

fn route_to(unit: usize, value: f32) -> DeckPart {
    DeckPart::Fx(DeckFxChange::Route {
        unit,
        value: RouteKnob::checked(value).expect("a route"),
    })
}

const ROUTE: DeckParameter = DeckParameter::Fx {
    unit: 0,
    target: FxTarget::Route,
};

fn doubled() -> Vec<Box<dyn DeckEffect>> {
    vec![Scaled::boxed(2.0, &heard())]
}

const fn param(unit: usize, index: usize) -> DeckParameter {
    DeckParameter::Fx {
        unit,
        target: FxTarget::Param(index),
    }
}

fn deck(fx: Vec<Box<dyn DeckEffect>>) -> (TestMixer, TestEnds) {
    mixer_with_shape(DeckMixerConfig::default(), fx, 64, shape())
}

fn live_epoch(ends: &mut TestEnds) -> SessionEpoch {
    ends.deck.snapshot.read().epoch.expect("live axis")
}

fn unowned(
    ends: &mut TestEnds,
    parameter: DeckParameter,
    knots: &[(usize, f64, CurveShape)],
) -> DeckPart {
    let knots = knots
        .iter()
        .map(|&(frame, value, shape)| {
            ParameterKnot::new(frame_at(frame), value, shape).expect("a knot")
        })
        .collect();
    DeckPart::Program {
        epoch: live_epoch(ends),
        authority: None,
        program: DeckProgram::new(parameter, knots).expect("a program"),
    }
}

#[kithara::test]
fn a_repeated_prepare_keeps_the_effects_and_assemble_retunes_them_once() {
    let config = DeckMixerConfig::default();
    let (mut sender, _inbox) = kithara_command::scoped_channel::<DeckProtocol, DeckProtocol>(
        kithara_command::ScopedConfig::builder()
            .scope(
                kithara_command::ChannelConfig::builder()
                    .targets(config.slots().get())
                    .build(),
            )
            .build(),
    );
    let scope = sender.open(config.slots().get()).expect("deck scope");
    let tuned = rates();
    let (_ends, inputs) = MixerInputs::new(
        scope,
        config,
        vec![Probe::boxed(1, 0, &tuned), Probe::boxed(4, 0, &tuned)],
    );
    let first =
        DeckMixer::<crate::mock::TestSessionInbox>::prepare(&inputs, shape_at(48_000), &pools())
            .expect("first preparation");
    drop(first);
    let prepared =
        DeckMixer::<crate::mock::TestSessionInbox>::prepare(&inputs, shape_at(96_000), &pools())
            .expect("repeated preparation");
    assert!(
        tuned.lock().is_empty(),
        "preparation leaves the effects alone"
    );
    let mixer = DeckMixer::<crate::mock::TestSessionInbox>::assemble(inputs, prepared);
    assert_eq!(
        mixer.deck.render.fx_units(),
        2,
        "both effects reach the deck"
    );
    assert_eq!(
        *tuned.lock(),
        [96_000, 96_000],
        "each is tuned to the stream once"
    );
}

#[kithara::test]
fn two_decks_built_with_the_same_effect_kind_keep_separate_instances() {
    const DELAY: usize = 64;
    const IMPULSE: usize = 2 * BLOCK;
    let deck = |impulse: bool| {
        let mut samples = vec![0.0; 8192];
        if impulse {
            samples[IMPULSE * 2..IMPULSE * 2 + 2].fill(1.0);
        }
        let (mut mixer, mut ends) = deck(vec![Probe::boxed(0, DELAY, &rates())]);
        send(
            &mut ends,
            When::Next,
            vec![
                DeckPart::Attach {
                    item_id: kithara_events::TrackId::allocate(),
                    slot: A,
                    pcm: pcm_samples(1.0, &samples, false),
                    segment: SegmentId::FIRST,
                },
                DeckPart::Start {
                    slot: A,
                    fade: Fade::Crossfade(crate::mock::envelope(
                        CrossfadeSettings::new(Seconds(0.0), CrossfadeCurve::Linear, 1.0, 0.5)
                            .expect("instant start"),
                    )),
                },
            ],
        );
        render(&mut mixer, 0);
        send(&mut ends, at(BLOCK), vec![route_to(0, 0.5)]);
        (mixer, ends)
    };
    let (mut fed, _fed_ends) = deck(true);
    let (mut silent, _silent_ends) = deck(false);
    let mut heard = Vec::new();
    for block in 1..4 {
        heard.extend(render(&mut fed, block * BLOCK));
        let other = render(&mut silent, block * BLOCK);
        assert!(
            other
                .iter()
                .all(|sample| sample.to_bits() == 0.0_f32.to_bits()),
            "block {block}: the silent deck's delay hears only its own silence"
        );
    }
    let impulse = heard
        .iter()
        .position(|sample| *sample != 0.0)
        .expect("the fed deck sounds its impulse");
    assert!(
        heard[impulse + 1..impulse + DELAY]
            .iter()
            .all(|sample| *sample == 0.0),
        "nothing sounds between the impulse and its echo"
    );
    assert!(
        heard[impulse + DELAY] != 0.0,
        "the fed deck's own delay echoes its impulse {DELAY} frames later"
    );
}

#[kithara::test]
fn units_with_one_and_four_parameters_take_changes_and_programs_on_each() {
    let lin = Some(FxParamMapping::Linear);
    let d = FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, lin).expect("domain");
    let sp = || FxSlotParam::checked(d.clone(), 1.0).expect("initial");
    let rack = FxRackSnapshot::new([vec![sp()], vec![sp(), sp(), sp(), sp()]], []);
    let r0 = rack.resolve(&[FxSlotChange::new(Rack(0), 1, 1.0)]);
    let invalid = FxSlotRefusal::InvalidParam {
        slot: Rack(0),
        index: 1,
    };
    assert_eq!(r0, Err(invalid));
    let r1 = rack.resolve(&[FxSlotChange::new(Rack(2), 0, 1.0)]);
    assert_eq!(r1, Err(FxSlotRefusal::MissingSlot { slot: Rack(2) }));
    let edit = rack.resolve(&[FxSlotChange::new(Rack(1), 3, 1.5)]);
    let [edit] = edit.expect("a declared edit")[..] else {
        panic!("one edit resolves to one cell");
    };

    let mut store = FxSlotStore::new(&rack, 8);
    let (mut mixer, mut ends) = deck(vec![
        Probe::boxed(1, 0, &rates()),
        Probe::boxed(4, 0, &rates()),
    ]);
    let init = ends.deck.snapshot.read().clone();
    assert_eq!((init.fx[0].params.len(), init.fx[1].params.len()), (1, 4));
    start_dc(&mut mixer, &mut ends, &[A]);
    let held = unowned(&mut ends, param(1, 3), &[(BLOCK, 0.5, CurveShape::HOLD)]);
    let owner = send(&mut ends, at(BLOCK), vec![held]);
    render_frames(&mut mixer, BLOCK, 1);
    let before = ends.deck.snapshot.read().clone();
    let field = before.parameter(param(1, 3)).expect("held parameter");
    assert_eq!((field.value(), field.program()), (Some(0.5), Some(owner)));
    let cfg = kithara_command::ChannelConfig::builder().build();
    let empty = Batch {
        basis: Vec::new(),
        commands: Vec::new(),
    };
    let slot_seq = kithara_command::channel::<DeckProtocol>(cfg)
        .0
        .send(When::Next, empty)
        .expect("seq");
    store.begin_block();
    store.record_change(0, slot_seq, edit);
    let mut chans = [[0.0_f32; BLOCK]; 6];
    let mut outputs: Vec<&mut [f32]> = chans.iter_mut().map(<[f32; BLOCK]>::as_mut_slice).collect();
    let mut buffers = ProcBuffers {
        inputs: &[],
        outputs: &mut outputs,
    };
    mixer.inbox.0.drain();
    let (level, fx_slots) = (mixer.inbox.0.scope(mixer.mixer.scope), Some(&store));
    let start = frame_at(BLOCK + 1);
    let turn = super::super::core::BlockTurn {
        context: None,
        fx_slots,
        start,
        frames: BLOCK - 1,
    };
    mixer.mixer.render_block_with_fx(level, turn, &mut buffers);
    let snap = ends.deck.snapshot.read().clone();
    let p13 = snap.parameter(param(1, 3)).expect("p13");
    assert_eq!(p13.value(), Some(1.5));
    assert_eq!((p13.authority(), p13.program()), (Some(slot_seq), None));
    assert_eq!(snap.parameter(param(1, 1)).expect("p11").value(), Some(1.0));

    let epoch = live_epoch(&mut ends);
    let k0 = ParameterKnot::new(frame_at(2 * BLOCK), 0.5, CurveShape::LINEAR).expect("s");
    let k1 = ParameterKnot::new(frame_at(4 * BLOCK), 0.5, CurveShape::HOLD).expect("e");
    let programs = [param(0, 0), param(1, 0), param(1, 3)]
        .into_iter()
        .map(|p| DeckPart::Program {
            epoch,
            authority: snap.parameter(p).and_then(|f| f.authority()),
            program: DeckProgram::new(p, vec![k0, k1]).expect("program"),
        })
        .collect();
    let programmed = send(&mut ends, at(2 * BLOCK), programs);
    render(&mut mixer, 2 * BLOCK);
    let s2 = ends.deck.snapshot.read().clone();
    for (unit, index) in [(0, 0), (1, 0), (1, 3)] {
        let f = s2.parameter(param(unit, index)).expect("a record");
        assert_eq!((f.value(), f.program()), (Some(0.5), Some(programmed)));
    }
    assert_eq!(
        (
            s2.parameter(param(0, 1)),
            s2.parameter(param(1, 1)).expect("p").value()
        ),
        (None, Some(1.0))
    );
}

#[kithara::test]
fn negotiated_defaults_must_restate_the_declared_schema() {
    let linear = Some(FxParamMapping::Linear);
    let declared =
        FxParamDescriptor::checked(0.0..=1.0, FxParamUnit::Ratio, linear).expect("declared");
    let wider = FxParamDescriptor::checked(0.0..=10.0, FxParamUnit::Ratio, linear).expect("wider");
    let narrower =
        FxParamDescriptor::checked(0.25..=1.0, FxParamUnit::Ratio, linear).expect("narrower");
    let slot = |domain: &FxParamDescriptor, initial| {
        vec![FxSlotParam::checked(domain.clone(), initial).expect("initial")]
    };
    let rack = FxRackSnapshot::new([slot(&declared, 0.5)], []);
    let mismatch = Err(FxSlotRefusal::NegotiatedMismatch { slot: Rack(0) });

    let restated = FxRackSnapshot::new([slot(&declared, 0.25)], []);
    assert!(rack.validate_defaults(&restated).is_ok());

    let widened = FxRackSnapshot::new([slot(&wider, 2.0)], []);
    assert_eq!(rack.validate_defaults(&widened), mismatch);

    let renamed = FxRackSnapshot::new([slot(&narrower, 0.5)], []);
    assert_eq!(
        rack.validate_defaults(&renamed),
        mismatch,
        "an in-domain starting value under another descriptor"
    );

    let shorter = FxRackSnapshot::new([vec![]], []);
    assert_eq!(rack.validate_defaults(&shorter), mismatch);

    let mut escaped = restated;
    escaped.apply(FxCellChange::new(Rack(0), 0, 2.0), None);
    assert_eq!(rack.validate_defaults(&escaped), mismatch);

    assert_eq!(rack.validate_defaults(&FxRackSnapshot::default()), mismatch);
    let extra = FxRackSnapshot::new([slot(&declared, 0.25), slot(&declared, 0.25)], []);
    assert_eq!(
        rack.validate_defaults(&extra),
        Err(FxSlotRefusal::NegotiatedMismatch { slot: Rack(1) })
    );

    let menu = |[first, second]: [MasterFx; 2]| {
        let tone = || ToneConfig::default();
        let slot = MasterSlot::<()>::new(first).offer(first, tone());
        let slot = slot.offer(second, tone());
        FxRackSnapshot::new([], [(FxSlot::parameters(&slot), slot.choices())])
    };
    let reordered = menu([MasterFx::Glue, MasterFx::Drive])
        .validate_defaults(&menu([MasterFx::Drive, MasterFx::Glue]));
    assert_eq!(
        reordered,
        Err(FxSlotRefusal::NegotiatedMismatch { slot: Master(0) }),
        "the same cells for another menu"
    );
}

#[kithara::test]
fn a_programmed_route_mixes_while_positive_and_closes_the_gate_from_its_crossing() {
    const START: usize = 2 * BLOCK;
    const SPAN: usize = 2 * N - 1;
    let heard = heard();
    let (mut mixer, mut ends) = deck(vec![Scaled::boxed(2.0, &heard)]);
    start_dc(&mut mixer, &mut ends, &[A]);
    send(&mut ends, at(BLOCK), vec![route_to(0, 0.5)]);
    render(&mut mixer, BLOCK);
    let knot = |at: usize, value: f64, shape| {
        ParameterKnot::new(frame_at(at), value, shape).expect("a route knot")
    };
    assert_eq!(
        DeckProgram::new(ROUTE, vec![knot(START, -1.5, CurveShape::HOLD)]).err(),
        Some(ParameterCurveError::Range),
        "a route program stays inside -1..=1"
    );
    let snapshot = ends.deck.snapshot.read().clone();
    let program = DeckProgram::new(
        ROUTE,
        vec![
            knot(START, 0.5, CurveShape::LINEAR),
            knot(START + SPAN, -0.5, CurveShape::HOLD),
        ],
    )
    .expect("a route program across zero");
    let programmed = send(
        &mut ends,
        at(START),
        vec![DeckPart::Program {
            epoch: snapshot.epoch.expect("live axis"),
            authority: snapshot
                .parameter(ROUTE)
                .and_then(|field| field.authority()),
            program,
        }],
    );
    let output = render(&mut mixer, START);
    let heard = heard.lock().clone();
    let input = heard[START - BLOCK - 1];
    for (offset, sample) in output.iter().enumerate().take(N) {
        let value = 0.5 - offset.to_f32().expect("offset") / SPAN.to_f32().expect("span");
        let expected = input * (1.0 + value);
        assert!(
            (sample - expected).abs() <= 1e-5,
            "frame {offset}: {sample} against {expected} while the route is positive"
        );
    }
    assert!(
        output[N..]
            .iter()
            .all(|sample| (sample - input).abs() <= 1e-6),
        "from the crossing the slot passes its input"
    );
    for k in 1..=N {
        let gate = 1.0 - k.to_f32().expect("k") / N.to_f32().expect("N");
        let actual = heard[START - BLOCK + N + k - 1];
        assert!(
            (actual - input * gate).abs() <= 1e-5,
            "gate frame {k}: the effect hears {actual} against {}",
            input * gate
        );
    }
    assert_eq!(
        heard.len(),
        START + 2 * N - BLOCK,
        "the closed slot stops calling its effect once the gate closes"
    );
    render(&mut mixer, START + BLOCK);
    let field = ends
        .deck
        .snapshot
        .read()
        .parameter(ROUTE)
        .expect("a route record");
    assert_eq!(
        field.value(),
        Some(-0.5),
        "the snapshot reports the signed value"
    );
    assert_eq!(field.program(), Some(programmed));
}

#[kithara::test]
fn the_snapshot_reports_a_manual_route_as_set() {
    let (mut mixer, mut ends) = deck(doubled());
    start_dc(&mut mixer, &mut ends, &[A]);
    let value = |ends: &mut TestEnds| {
        let field = ends
            .deck
            .snapshot
            .read()
            .parameter(ROUTE)
            .expect("a route record");
        assert_eq!(field.program(), None, "a manual owner");
        field.value()
    };
    send(&mut ends, at(BLOCK), vec![route_to(0, -0.65)]);
    render(&mut mixer, BLOCK);
    assert_eq!(value(&mut ends), Some(f64::from(-0.65_f32)));
    send(&mut ends, at(3 * BLOCK - 100), vec![route_to(0, 0.8)]);
    render(&mut mixer, 2 * BLOCK);
    assert_eq!(value(&mut ends), Some(f64::from(0.8_f32)), "mid-transition");
}

#[kithara::test]
fn a_route_sent_with_the_first_track_fades_in_from_frame_zero() {
    let take = |parts: Vec<DeckPart>| {
        let (mut mixer, mut ends) = deck(doubled());
        send(&mut ends, When::Next, parts);
        render_frames(&mut mixer, 0, N + 1)
    };
    let dry = take(dc_start(&[A]));
    let mut opened = dc_start(&[A]);
    opened.push(route_to(0, 1.0));
    let wet = take(opened);
    for (k, (dry, wet)) in (1..).zip(dry.iter().zip(&wet)) {
        let step = k.min(N).to_f32().expect("k") / N.to_f32().expect("N");
        let expected = dry * (1.0 - step + 2.0 * step * step);
        assert!(
            (wet - expected).abs() <= 1e-6,
            "frame {k}: {wet} against {expected}"
        );
    }
}

#[kithara::test]
fn a_route_programmed_open_on_a_silent_deck_fades_its_gate_in_from_the_crossing_frame() {
    const FRAMES: usize = 16;
    let take = |source: usize| {
        let (mut mixer, mut ends) = deck(doubled());
        render_frames(&mut mixer, 0, 1);
        let program = unowned(&mut ends, ROUTE, &[(1, 1.0, CurveShape::HOLD)]);
        send(&mut ends, at(1), vec![program]);
        send(&mut ends, at(source), dc_start(&[A]));
        render_frames(&mut mixer, 1, FRAMES)
    };
    let sounding = take(1);
    for (k, sample) in (1..).zip(&sounding) {
        let gate = k.to_f32().expect("k") / N.to_f32().expect("N");
        assert!(
            (sample - 2.0 * gate).abs() <= 1e-6,
            "frame {k}: {sample} against {}",
            2.0 * gate
        );
    }
    let late = take(2);
    assert_eq!(late[0], 0.0, "nothing sounds before the track");
    assert_eq!(
        bits(&late[1..]),
        bits(&sounding[1..]),
        "the gate ran on the silent frame"
    );
}

#[kithara::test]
fn a_closed_slot_on_an_idle_deck_takes_the_latest_value_before_processing() {
    struct Logged([FxParamDescriptor; 1], Arc<Mutex<Vec<f64>>>);

    impl DeckEffect for Logged {
        fn process(&mut self, _: [&[f32]; 2], wet: [&mut [f32]; 2]) {
            let held = self
                .1
                .lock()
                .last()
                .copied()
                .expect("a value before processing");
            for channel in wet {
                channel.fill(held.to_f32().expect("a bounded gain"));
            }
        }

        fn parameters(&self) -> &[FxParamDescriptor] {
            &self.0
        }

        fn reset(&mut self) {}

        fn set(&mut self, change: FxParamChange) {
            self.1.lock().push(change.value);
        }

        fn tail_exhausted(&self) -> bool {
            true
        }

        fn update_sample_rate(&mut self, _: NonZeroU32) {}
    }
    let set = Arc::new(Mutex::new(Vec::new()));
    let descriptor =
        FxParamDescriptor::checked(0.0..=1.0, FxParamUnit::Ratio, Some(FxParamMapping::Linear))
            .expect("a finite test domain");
    let (mut mixer, mut ends) = deck(vec![Box::new(Logged([descriptor], Arc::clone(&set)))]);
    render_frames(&mut mixer, 0, 1);
    let program = unowned(
        &mut ends,
        param(0, 0),
        &[(1, 0.0, CurveShape::LINEAR), (5, 1.0, CurveShape::HOLD)],
    );
    send(&mut ends, at(1), vec![program]);
    assert_eq!(render_frames(&mut mixer, 1, 5), vec![0.0; 5]);
    assert_eq!(
        *set.lock(),
        [1.0],
        "only the latest value of the idle block"
    );

    send(&mut ends, at(6), vec![route_to(0, 1.0)]);
    let first = render_frames(&mut mixer, 6, 1);
    assert_eq!(first, vec![1.0 / N.to_f32().expect("transition length")]);
    assert_eq!(
        *set.lock(),
        [1.0],
        "the opened effect already holds the value"
    );
}

#[kithara::test]
fn an_earlier_tail_feeds_the_next_slot_after_the_track_stops() {
    let take = |block| {
        let (mut mixer, mut ends) = deck(vec![feedback_delay(100, 0.0), feedback_delay(200, 0.0)]);
        send(&mut ends, at(0), vec![route_to(0, 1.0), route_to(1, 1.0)]);
        render_frames(&mut mixer, 0, N);
        send(&mut ends, at(N), pcm_start(&[A], &[1.0; 2], true));
        (0..BLOCK)
            .step_by(block)
            .flat_map(|frame| render_frames(&mut mixer, N + frame, block.min(BLOCK - frame)))
            .collect::<Vec<_>>()
    };
    let mut expected = vec![0; BLOCK];
    expected[300] = 1.0_f32.to_bits();
    for block in [1, 13, BLOCK] {
        assert_eq!(bits(&take(block)), expected);
    }
}

#[kithara::test]
fn closing_without_a_track_keeps_the_delay_on_audio_time() {
    const DELAY: usize = 1000;
    for block in [1, 13, BLOCK] {
        let (mut mixer, mut ends) = deck(vec![feedback_delay(DELAY, 0.0)]);
        send(&mut ends, at(0), vec![route_to(0, 1.0)]);
        render_frames(&mut mixer, 0, N);
        send(&mut ends, at(N), pcm_start(&[A], &[1.0; 2], true));
        send(&mut ends, at(N + 1), vec![route_to(0, 0.0)]);
        send(&mut ends, at(N + 350), vec![route_to(0, 1.0)]);
        let mut expected = vec![0; 2 * BLOCK];
        expected[DELAY] = 1.0_f32.to_bits();
        let actual: Vec<_> = (0..2 * BLOCK)
            .step_by(block)
            .flat_map(|frame| render_frames(&mut mixer, N + frame, block.min(2 * BLOCK - frame)))
            .map(f32::to_bits)
            .collect();
        assert_eq!(actual, expected);
    }
}

#[kithara::test]
fn delay_time_and_route_programs_publish_their_own_values_and_keep_other_slots_closed() {
    let take = |block| {
        let (mut mixer, mut ends) = deck(vec![feedback_delay(300, 0.0), feedback_delay(400, 0.0)]);
        start_dc(&mut mixer, &mut ends, &[A]);
        let programs =
            [(ROUTE, 0.5, -0.5), (param(0, 0), 300.0, 100.0)].map(|(parameter, a, b)| {
                let program = unowned(
                    &mut ends,
                    parameter,
                    &[
                        (BLOCK, a, CurveShape::LINEAR),
                        (2 * BLOCK, b, CurveShape::HOLD),
                    ],
                );
                let seq = send(&mut ends, at(BLOCK), vec![program]);
                (parameter, a, b, seq)
            });
        (0..2 * BLOCK)
            .step_by(block)
            .flat_map(|offset| {
                let pcm = render_frames(&mut mixer, BLOCK + offset, block);
                let snapshot = ends.deck.snapshot.read();
                assert_eq!(snapshot.at, frame_at(BLOCK + offset + block));
                for (parameter, a, b, seq) in programs {
                    let fraction = (offset + block - 1).min(BLOCK).to_f64().expect("frame") / 512.0;
                    let entry = snapshot.parameter(parameter).expect("published parameter");
                    assert_eq!(entry.value(), Some(a + (b - a) * fraction));
                    assert_eq!(entry.program(), Some(seq));
                }
                assert_eq!(snapshot.fx[1].route.value(), Some(0.0));
                assert_eq!(snapshot.fx[1].params[0].value(), None);
                pcm.into_iter().map(f32::to_bits)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(take(8), take(128));
}

#[kithara::test]
fn trim_after_an_idle_fx_transition_is_frame_exact() {
    use crate::bridge::{DeckMixSettingsChange, Trim};

    let take = |block| {
        let (mut mixer, mut ends) = deck(doubled());
        render_frames(&mut mixer, 0, 1);
        let trim = DeckPart::Mix(DeckMixSettingsChange::Trim(
            Trim::checked(0.25).expect("trim"),
        ));
        send(&mut ends, at(1), vec![route_to(0, 1.0), trim]);
        for frame in (1..=BLOCK).step_by(block) {
            render_frames(&mut mixer, frame, block);
        }
        send(&mut ends, at(BLOCK + 1), dc_start(&[A]));
        render_frames(&mut mixer, BLOCK + 1, 10)
    };
    assert_eq!((take(1), take(BLOCK)), (vec![0.5; 10], vec![0.5; 10]));
}

#[kithara::test]
fn the_eq_alone_does_not_hold_the_deck_after_eof() {
    let config = DeckMixerConfig::builder().eq_bands(3).build();
    let (mut mixer, mut ends) =
        mixer_with_shape(config, vec![feedback_delay(100, 0.0)], 64, shape());
    let layout = ends.deck.snapshot.read().eq.layout().expect("EQ layout");
    send(
        &mut ends,
        at(0),
        vec![DeckPart::Eq(DeckEqChange::Gain {
            band: 0,
            layout,
            gain: GainDb::MIN,
        })],
    );
    render_frames(&mut mixer, 0, BLOCK);
    send(&mut ends, at(BLOCK), pcm_start(&[A], &[1.0; 2], true));
    let impulse = render_frames(&mut mixer, BLOCK, 1);
    assert!(
        impulse[0] > 0.0 && impulse[0] < 1.0,
        "the impulse excites the EQ"
    );
    assert_eq!(
        render_frames(&mut mixer, BLOCK + 1, BLOCK),
        vec![0.0; BLOCK]
    );
    assert!(!mixer.mixer.deck.render.has_tail());
}

#[kithara::test]
fn same_frame_open_and_close_leaves_the_envelopes_settled() {
    let calls = heard();
    let config = DeckMixerConfig::builder().eq_bands(0).build();
    let (mut mixer, mut ends) =
        mixer_with_shape(config, vec![Scaled::boxed(2.0, &calls)], 64, shape());
    start_dc(&mut mixer, &mut ends, &[A]);
    send(
        &mut ends,
        at(BLOCK),
        vec![route_to(0, 1.0), route_to(0, 0.0)],
    );
    render_frames(&mut mixer, BLOCK, 1);
    let moving = mixer.mixer.deck.render.route_transition(None, 1);
    render_frames(&mut mixer, BLOCK + 1, 300);
    assert_eq!((moving, calls.lock().len()), (false, 0));
}

#[kithara::test]
fn an_unadmitted_fx_request_refuses_the_whole_batch_before_the_deck_changes() {
    let tuned = rates();
    let (mut mixer, mut ends) = deck(vec![Probe::boxed(1, 0, &tuned), Probe::boxed(1, 0, &tuned)]);
    start_dc(&mut mixer, &mut ends, &[A]);
    let set_p0 = unowned(&mut ends, param(0, 0), &[(BLOCK, 1.0, CurveShape::HOLD)]);
    let opened = send(
        &mut ends,
        at(BLOCK),
        vec![route_to(0, 0.5), route_to(1, -0.65), set_p0],
    );
    render(&mut mixer, BLOCK);
    assert_applied_at(outcome_of(&receipts(&mut ends), opened), BLOCK);
    let level = render(&mut mixer, 2 * BLOCK);
    assert!(
        level.iter().any(|sample| *sample != 0.0),
        "the deck is sounding"
    );
    let (insert, send_route, gain) = {
        let snapshot = ends.deck.snapshot.read();
        (
            snapshot.fx[0].route.value(),
            snapshot.fx[1].route.value(),
            snapshot.fx[0].params[0].value(),
        )
    };
    assert_eq!(gain, Some(1.0), "the declared parameter is set");
    assert!(
        insert.is_some_and(|value| value > 0.0) && send_route.is_some_and(|value| value < 0.0),
        "the insert is open and the send is carrying"
    );

    let ok_p0 = unowned(
        &mut ends,
        param(0, 0),
        &[(3 * BLOCK, 0.25, CurveShape::HOLD)],
    );
    let bad_p1 = unowned(
        &mut ends,
        param(0, 1),
        &[(3 * BLOCK, 1.0, CurveShape::HOLD)],
    );
    let mixed = send(&mut ends, at(3 * BLOCK), vec![ok_p0, bad_p1]);
    let after_param = render(&mut mixer, 3 * BLOCK);
    let param_replies = receipts(&mut ends);
    assert_eq!(param_replies.len(), 1, "the mixed batch has one verdict");
    assert!(matches!(
        outcome_of(&param_replies, mixed),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::ParameterUnavailable { parameter }))
            if *parameter == param(0, 1)
    ));
    let next_p0 = unowned(
        &mut ends,
        param(0, 0),
        &[(4 * BLOCK, 0.25, CurveShape::HOLD)],
    );
    let missing = send(
        &mut ends,
        at(4 * BLOCK),
        vec![
            next_p0,
            route_to(1, 0.0),
            route_to(mixer.mixer.deck.render.fx_units(), 1.0),
        ],
    );
    let after_unit = render(&mut mixer, 4 * BLOCK);
    let unit_replies = receipts(&mut ends);
    assert_eq!(unit_replies.len(), 1, "the missing unit has one verdict");
    assert!(matches!(
        outcome_of(&unit_replies, missing),
        Outcome::Rejected(Rejection::Refused(DeckRefusal::MissingFxUnit { unit: 2 }))
    ));

    let snapshot = ends.deck.snapshot.read();
    assert_eq!(
        snapshot.fx[0].params[0].value(),
        gain,
        "the declared parameter stays where the refused batches found it"
    );
    assert_eq!(
        (snapshot.fx[0].route.value(), snapshot.fx[1].route.value()),
        (insert, send_route),
        "the insert and the send stay where they were"
    );
    assert_eq!(
        (after_param, after_unit),
        (level.clone(), level),
        "a refused batch leaves the running level"
    );
}

#[kithara::test]
fn invalid_scoped_fx_writes_keep_the_running_program_and_route() {
    let descriptor = |mapping| {
        FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, mapping).expect("domain")
    };
    let probe = Probe {
        parameters: vec![descriptor(Some(FxParamMapping::Linear)), descriptor(None)],
        line: Vec::new(),
        cursor: 0,
        gain: 1.0,
        rates: rates(),
    };
    let (mut mixer, mut ends) = deck(vec![Box::new(probe)]);
    start_dc(&mut mixer, &mut ends, &[A]);
    let program = unowned(
        &mut ends,
        param(0, 0),
        &[
            (BLOCK, 0.5, CurveShape::HOLD),
            (BLOCK + 64, 1.0, CurveShape::HOLD),
        ],
    );
    let owner = send(&mut ends, at(BLOCK), vec![program]);
    render_frames(&mut mixer, BLOCK, 1);
    let writes = [(0, f64::NAN), (0, 2.5), (1, 1.0), (2, 1.0)];
    for (offset, (index, value)) in writes.into_iter().enumerate() {
        let start = BLOCK + 1 + offset;
        let part = DeckPart::Fx(DeckFxChange::Param {
            unit: 0,
            change: FxParamChange { index, value },
        });
        let seq = send(&mut ends, at(start), vec![route_to(0, 1.0), part]);
        render_frames(&mut mixer, start, 1);
        let replies = receipts(&mut ends);
        assert_eq!(replies.len(), 1);
        assert!(matches!(
            outcome_of(&replies, seq),
            Outcome::Rejected(Rejection::Refused(DeckRefusal::ParameterUnavailable { parameter }))
                if *parameter == param(0, index)
        ));
        let snapshot = ends.deck.snapshot.read();
        let gain = snapshot.parameter(param(0, 0)).expect("gain");
        assert_eq!((gain.program(), gain.value()), (Some(owner), Some(0.5)));
        assert_eq!(snapshot.fx[0].route.authority(), None);
    }
}

fn block_with_store(mixer: &mut TestMixer, store: &FxSlotStore, start: usize) {
    let output = OutputContext::new(
        frame_at(start)..frame_at(start + BLOCK),
        shape().sample_rate,
        SessionEpoch::new(0),
        None,
    )
    .expect("block clock");
    let context = kithara_warp::RenderContext::new(output, &[]).expect("physical context");
    let mut chans = [[0.0_f32; BLOCK]; 2];
    let mut outputs: Vec<&mut [f32]> = chans.iter_mut().map(<[f32; BLOCK]>::as_mut_slice).collect();
    let mut buffers = ProcBuffers {
        inputs: &[],
        outputs: &mut outputs,
    };
    mixer.inbox.0.drain();
    let level = mixer.inbox.0.scope(mixer.mixer.scope);
    mixer.mixer.render_block_with_fx(
        level,
        super::super::core::BlockTurn {
            context: Some(&context),
            fx_slots: Some(store),
            start: frame_at(start),
            frames: BLOCK,
        },
        &mut buffers,
    );
}

#[kithara::test]
fn manual_fx_parameter_takeover_keeps_the_dry_wet_program_running() {
    const START: usize = BLOCK;
    const TAKEOVER: usize = 2 * BLOCK;
    const END: usize = 4 * BLOCK;
    let lin = Some(FxParamMapping::Linear);
    let domain = FxParamDescriptor::checked(0.0..=2.0, FxParamUnit::Ratio, lin).expect("domain");
    let rack = FxRackSnapshot::new(
        [vec![FxSlotParam::checked(domain, 1.0).expect("initial")]],
        [],
    );
    let edit = rack.resolve(&[FxSlotChange::new(Rack(0), 0, 1.5)]);
    let [edit] = edit.expect("a declared edit")[..] else {
        panic!("one edit resolves to one cell");
    };
    let mut store = FxSlotStore::new(&rack, 8);
    let (mut mixer, mut ends) = deck(vec![Probe::boxed(1, 0, &rates())]);
    start_dc(&mut mixer, &mut ends, &[A]);
    let param_program = unowned(
        &mut ends,
        param(0, 0),
        &[
            (START, 1.0, CurveShape::LINEAR),
            (END, 0.25, CurveShape::HOLD),
        ],
    );
    let route_program = unowned(
        &mut ends,
        ROUTE,
        &[
            (START, 1.0, CurveShape::HOLD),
            (END, 0.25, CurveShape::HOLD),
        ],
    );
    let programmed = send(&mut ends, at(START), vec![param_program, route_program]);
    render(&mut mixer, START);
    let started = ends.deck.snapshot.read().clone();
    let started_param = started.parameter(param(0, 0)).expect("param");
    let started_route = started.parameter(ROUTE).expect("route");
    assert_eq!(started_param.program(), Some(programmed));
    assert_eq!(
        (started_route.program(), started_route.value()),
        (Some(programmed), Some(1.0))
    );
    let cfg = kithara_command::ChannelConfig::builder().build();
    let empty = Batch {
        basis: Vec::new(),
        commands: Vec::new(),
    };
    let slot_seq = kithara_command::channel::<DeckProtocol>(cfg)
        .0
        .send(When::Next, empty)
        .expect("seq");
    store.begin_block();
    store.record_change(0, slot_seq, edit);
    block_with_store(&mut mixer, &store, TAKEOVER);
    let taken = ends.deck.snapshot.read().clone();
    let wet = taken.parameter(param(0, 0)).expect("param");
    assert_eq!((wet.authority(), wet.program()), (Some(slot_seq), None));
    let mut ramp = kithara_dsp::param::SmoothedParam64::new(
        0.0,
        1.0,
        SmootherConfig::default(),
        shape().sample_rate,
    );
    ramp.set_value(1.0);
    for _ in 0..BLOCK {
        ramp.next_smoothed();
        ramp.settle();
    }
    let mut expected = [ramp.current_value()];
    CurveShape::LINEAR.process(&mut expected, [0.75, 1.5]);
    assert_eq!(wet.value(), Some(expected[0]));
    let route = taken.parameter(ROUTE).expect("route");
    assert_eq!(
        (route.program(), route.value()),
        (Some(programmed), Some(1.0))
    );
    assert!(
        receipts(&mut ends).is_empty(),
        "the dry/wet program keeps the shared batch open"
    );
    for block in 3..9 {
        render(&mut mixer, block * BLOCK);
    }
    let done = ends.deck.snapshot.read().clone();
    assert_eq!(
        done.parameter(ROUTE).expect("route").value(),
        Some(0.25),
        "the dry/wet program still reaches its last knot"
    );
    let done_param = done.parameter(param(0, 0)).expect("param");
    assert_eq!(
        (done_param.value(), done_param.program()),
        (Some(1.5), None)
    );
    let replies = receipts(&mut ends);
    assert_eq!(replies.len(), 1);
    assert_applied_at(outcome_of(&replies, programmed), START);
    let verdicts: Vec<_> = replies[0]
        .2
        .iter()
        .filter_map(|part| match part {
            DeckPart::Returned(Returned::Program(program)) => Some(program.verdict()),
            _ => None,
        })
        .collect();
    assert_eq!(
        verdicts,
        [ProgramVerdict::Superseded, ProgramVerdict::Completed]
    );
}

#[kithara::test]
fn manual_insert_mix_ramps_from_the_evaluated_route() {
    let (mut mixer, mut ends) = deck(doubled());
    start_dc(&mut mixer, &mut ends, &[A]);
    let start = 2 * BLOCK;
    let sweep = unowned(
        &mut ends,
        ROUTE,
        &[
            (BLOCK, 0.25, CurveShape::HOLD),
            (start, 0.25, CurveShape::LINEAR),
            (start + 16, 0.75, CurveShape::HOLD),
        ],
    );
    let old = send(&mut ends, at(BLOCK), vec![sweep]);
    render(&mut mixer, BLOCK);
    let owner = send(&mut ends, at(start + 8), vec![route_to(0, 1.0)]);
    let pcm = render(&mut mixer, start);
    let steps = N.to_f32().expect("transition length");
    for (offset, sample) in pcm[8..].iter().enumerate() {
        let step = (offset + 1).min(N).to_f32().expect("transition step");
        let expected = 1.5 + 0.5 * (step / steps);
        assert!((sample - expected).abs() <= 1e-6);
    }
    let field = ends.deck.snapshot.read().parameter(ROUTE).expect("route");
    assert_eq!((field.authority(), field.program()), (Some(owner), None));
    let replies = receipts(&mut ends);
    assert!(replies.iter().any(|(seq, _, parts)| {
        *seq == old
            && matches!(parts.as_slice(), [DeckPart::Returned(Returned::Program(program))]
                if program.verdict() == ProgramVerdict::Superseded)
    }));
}
