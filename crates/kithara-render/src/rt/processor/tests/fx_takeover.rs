use super::{
    super::{OutputContext, Returned, SmootherConfig, takeover::check_shared_batch},
    A, BLOCK, CurveShape, DeckFxChange, DeckPart, DeckRefusal, FxParamChange, FxParamDescriptor,
    FxParamMapping, FxParamUnit, FxRackSnapshot, FxSlotChange, FxSlotParam, FxSlotStore, N,
    Outcome, Probe, ProcBuffers, ROUTE, Rack, Rejection, SessionEpoch, TestMixer, ToPrimitive,
    assert_applied_at, at, deck, doubled, frame_at, kithara, outcome_of, param, rates, receipts,
    render, render_frames, route_to, send, shape, slot_sequence, start_dc, unowned,
};
use crate::bridge::ProgramVerdict;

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
    mixer.inbox.0.drain();
    let level = mixer.inbox.0.scope(mixer.mixer.scope);
    mixer.mixer.render_block_with_fx(
        level,
        super::super::super::core::BlockTurn {
            context: Some(&context),
            fx_slots: Some(store),
            start: frame_at(start),
            frames: BLOCK,
        },
        &mut ProcBuffers {
            inputs: &[],
            outputs: &mut [&mut [0.0; BLOCK], &mut [0.0; BLOCK]],
        },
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
    let end = (END, 0.25, CurveShape::HOLD);
    let sweep = [(START, 1.0, CurveShape::LINEAR), end];
    let held = [(START, 1.0, CurveShape::HOLD), end];
    let param_program = unowned(&mut ends, param(0, 0), &sweep);
    let route_program = unowned(&mut ends, ROUTE, &held);
    let programmed = send(&mut ends, at(START), vec![param_program, route_program]);
    render(&mut mixer, START);
    let started = ends.deck.snapshot.read();
    let started_param = started.parameter(param(0, 0)).expect("param");
    let started_route = started.parameter(ROUTE).expect("route");
    assert_eq!(started_param.program(), Some(programmed));
    assert_eq!(
        (started_route.program(), started_route.value()),
        (Some(programmed), Some(1.0))
    );
    let slot_seq = slot_sequence();
    store.begin_block();
    store.record_change(0, slot_seq, edit);
    block_with_store(&mut mixer, &store, TAKEOVER);
    let taken = ends.deck.snapshot.read();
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
    let done = ends.deck.snapshot.read();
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
    check_shared_batch(&replies[0].2);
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
