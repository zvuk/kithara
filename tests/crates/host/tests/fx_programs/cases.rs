use super::{fixture::*, *};

#[kithara::test(tokio, platform = all)]
async fn a_route_program_on_a_missing_unit_refuses_its_whole_batch() {
    let harness = prepared(64).await;
    let start = after(harness.deck_snapshot().at, 64);
    let programs = vec![
        long(DeckParameter::Trim, start, [1.0, 0.5]),
        long(route(2), start, [0.0, 1.0]),
    ];
    let sent = harness
        .with_queue(move |queue| queue.deck_programs(programs))
        .await;
    assert!(
        matches!(
            sent,
            Err(QueueError::Play(PlayError::Deck(
                DeckRefusal::ParameterUnavailable { parameter }
            ))) if parameter == route(2)
        ),
        "the deck has no unit 2 to program: {sent:?}"
    );
    let take = render(&harness, 1024, 64).await;
    assert!(
        take.iter()
            .all(|sample| sample.to_bits() == INPUT.to_bits()),
        "no part of the refused batch sounds"
    );
    let snapshot = harness.deck_snapshot();
    let trim = snapshot.parameter(DeckParameter::Trim).expect("trim");
    assert_eq!(trim.program(), None);
    assert_eq!(trim.value(), Some(1.0));
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
}

/// What unit 0 sounds under programs moving its linear parameter from 1 to
/// 0.5 and its logarithmic one from 1 to 2 over the same frames, called back
/// `callback` frames at a time. The product stays under the session limiter.
async fn parameter_take(callback: usize) -> Vec<f32> {
    let harness = prepared_with(callback, tone, RouteKnob::MAX).await;
    let start = harness.host().position();
    let first = frame(start + u64::try_from(FIRST).expect("offset fits u64"));
    let last = after(first, i64::try_from(SEGMENT).expect("segment fits i64"));
    let moving = |index: usize, to: f64| {
        DeckProgram::new(
            fx(0, FxTarget::Param(index)),
            vec![
                ParameterKnot::new(first, 1.0, CurveShape::LINEAR).expect("first knot"),
                ParameterKnot::new(last, to, CurveShape::HOLD).expect("last knot"),
            ],
        )
        .expect("an effect parameter program")
    };
    let programs = vec![moving(0, 0.5), moving(1, 2.0)];
    harness
        .with_queue(move |queue| queue.deck_programs(programs))
        .await
        .expect("the deck takes the effect parameter programs");
    let take = render(&harness, CAPTURE, callback).await;
    for (offset, channels) in take.as_chunks::<CHANNELS>().0.iter().enumerate() {
        let progress = offset
            .saturating_sub(FIRST)
            .min(SEGMENT)
            .to_f64()
            .expect("local frame")
            / SEGMENT.to_f64().expect("segment");
        let expected = f64::from(INPUT) * (1.0 - 0.5 * progress) * 2.0_f64.powf(progress);
        for sample in channels {
            let sample = f64::from(*sample);
            assert!(
                (sample - expected).abs() <= expected * 1e-6,
                "frame {offset}, callback {callback}: {sample} against {expected}"
            );
        }
    }
    let snapshot = harness.deck_snapshot();
    for (index, value) in [(0, 0.5), (1, 2.0)] {
        let applied = snapshot
            .parameter(fx(0, FxTarget::Param(index)))
            .expect("the unit's effect parameter");
        assert!(
            (applied.value().expect("delivered parameter value") - value).abs() <= 1e-9,
            "the last knot holds"
        );
        assert!(applied.program().is_some());
    }
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
    take
}

#[kithara::test(tokio, platform = all)]
async fn effect_parameter_programs_apply_on_their_frames_under_two_partitions() {
    let regular = parameter_take(64).await;
    let prime = parameter_take(13).await;
    assert!(
        regular
            .iter()
            .map(|sample| sample.to_bits())
            .eq(prime.iter().map(|sample| sample.to_bits())),
        "the callback partition changes no output bit"
    );
}

#[kithara::test(tokio, platform = all)]
async fn an_effect_parameter_program_delivers_zero_as_its_first_value() {
    let harness = prepared_with(64, tone, RouteKnob::MAX).await;
    let parameter = fx(0, FxTarget::Param(0));
    let seeded = harness
        .deck_snapshot()
        .parameter(parameter)
        .expect("parameter metadata");
    assert_eq!(seeded.value(), Some(1.0));
    assert_eq!(seeded.program(), None);
    assert_eq!(seeded.authority(), None, "no change has claimed it yet");
    assert_eq!(
        harness
            .deck_snapshot()
            .parameter(fx(0, FxTarget::Param(1)))
            .expect("positive native domain")
            .value(),
        Some(1.0)
    );
    let first = frame(harness.host().position() + u64::try_from(FIRST).expect("offset"));
    let program = DeckProgram::new(
        parameter,
        vec![ParameterKnot::new(first, 0.0, CurveShape::HOLD).expect("zero knot")],
    )
    .expect("a zero-valued parameter program");
    harness
        .with_queue(move |queue| queue.deck_programs(vec![program]))
        .await
        .expect("the deck takes the zero-valued program");
    let take = render(&harness, CAPTURE, 64).await;
    for (frame, channels) in take.as_chunks::<CHANNELS>().0.iter().enumerate() {
        let expected = if frame < FIRST { INPUT } else { 0.0 };
        assert!(
            channels.iter().all(|sample| *sample == expected),
            "frame {frame}: {channels:?} against {expected}"
        );
    }
    let delivered = harness
        .deck_snapshot()
        .parameter(parameter)
        .expect("delivered metadata");
    assert_eq!(delivered.value(), Some(0.0));
    assert!(delivered.program().is_some());
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
#[case::undeclared_index(0, FxTarget::Param(3), [1.0, 2.0], false)]
#[case::out_of_range_knot(0, FxTarget::Param(0), [1.0, 3.0], true)]
#[case::stepped_parameter(0, FxTarget::Param(2), [0.0, 3.0], true)]
#[case::missing_unit(2, FxTarget::Param(0), [1.0, 2.0], false)]
async fn an_effect_parameter_program_the_unit_cannot_take_refuses_its_whole_batch(
    #[case] unit: usize,
    #[case] target: FxTarget,
    #[case] knots: [f64; 2],
    #[case] declared: bool,
) {
    let harness = prepared_with(64, tone, RouteKnob::MAX).await;
    let start = after(harness.deck_snapshot().at, 64);
    let refused = fx(unit, target);
    let programs = vec![
        long(DeckParameter::Trim, start, [1.0, 0.5]),
        long(refused, start, knots),
    ];
    let sent = harness
        .with_queue(move |queue| queue.deck_programs(programs))
        .await;
    if declared {
        sent.expect("a declared parameter's batch reaches the deck");
    } else {
        assert!(
            matches!(
                sent,
                Err(QueueError::Play(PlayError::Deck(
                    DeckRefusal::ParameterUnavailable { parameter }
                ))) if parameter == refused
            ),
            "a parameter the deck's effects do not declare is refused as unavailable: {sent:?}"
        );
    }
    let take = render(&harness, 1024, 64).await;
    assert!(
        take.iter()
            .all(|sample| (sample - INPUT).abs() <= f32::EPSILON),
        "no part of the refused batch sounds"
    );
    let snapshot = harness.deck_snapshot();
    let trim = snapshot.parameter(DeckParameter::Trim).expect("trim");
    assert_eq!(trim.program(), None);
    assert_eq!(trim.value(), Some(1.0));
    assert_eq!(snapshot.parameter(refused).and_then(|p| p.program()), None);
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn a_program_on_every_deck_and_effect_parameter_is_admitted_at_once() {
    let harness = prepared_with(64, tone, RouteKnob::MAX).await;
    let start = after(harness.deck_snapshot().at, 64);
    let eq = harness
        .deck_snapshot()
        .eq
        .layout()
        .expect("observed EQ layout");
    let mut parameters = vec![
        (DeckParameter::Trim, [1.0, 0.5]),
        (DeckParameter::Volume, [1.0, 0.625]),
        (DeckParameter::Crossfader, [1.0, 0.75]),
        (DeckParameter::Filter, [0.0, 0.25]),
        (route(0), [1.0, 0.875]),
        (route(1), [-1.0, 0.5]),
        (fx(0, FxTarget::Param(0)), [1.0, 2.0]),
        (fx(0, FxTarget::Param(1)), [1.0, 16.0]),
        (fx(1, FxTarget::Param(0)), [1.0, 0.5]),
        (fx(1, FxTarget::Param(1)), [16.0, 1.0]),
    ];
    let snapshot = harness.deck_snapshot();
    for band in 0..snapshot.eq.bands() {
        let target = -(band + 1).to_f64().expect("band");
        parameters.push((DeckParameter::EqBand { band, layout: eq }, [0.0, target]));
    }
    let programs = parameters
        .iter()
        .map(|(parameter, knots)| long(*parameter, start, *knots))
        .collect::<Vec<_>>();
    harness
        .with_queue(move |queue| queue.deck_programs(programs))
        .await
        .expect("the deck takes a program on every parameter");
    let _ = render(&harness, 256, 64).await;
    let snapshot = harness.deck_snapshot();
    assert_eq!(snapshot.at, after(start, 192));
    let progress = 191.0 / LONG.to_f64().expect("duration");
    for (parameter, [from, to]) in parameters {
        let applied = snapshot
            .parameter(parameter)
            .expect("an observed parameter");
        let value = match parameter {
            DeckParameter::Fx {
                target: FxTarget::Param(1),
                ..
            } => (from.ln() + (to.ln() - from.ln()) * progress).exp(),
            _ => from + (to - from) * progress,
        };
        let expected = match parameter {
            DeckParameter::Trim
            | DeckParameter::Volume
            | DeckParameter::Crossfader
            | DeckParameter::EqBand { .. } => f64::from(value.to_f32().expect("control")),
            _ => value,
        };
        assert_eq!(applied.value(), Some(expected), "{parameter:?}");
        assert!(
            applied.program().is_some(),
            "{parameter:?} runs its program"
        );
    }
    assert_eq!(harness.metrics().underruns(), 0);
    harness.close().await;
}
