use kithara::{
    command::{Outcome, Rejection},
    host::DeckControl,
    platform::tokio::sync::{
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
        oneshot,
    },
    play::{
        DeckEqChange, DeckFxChange, FxSlotAddress::Rack, FxSlotChange, HostedDeck, Outbox,
        PlayWorker, ProgramVerdict, ResourcePrep, TrackReceipt,
    },
    queue::{Queue, QueueConfig, QueueControl},
    render::{
        bridge::{DeckPart, Returned},
        rt::DeckMixerConfig,
    },
};
use kithara_integration_tests::{bufpool_ext::TestPools, memory_asset_store};

use super::{
    Curve, CurveShape, DeckEffect, DeckParameter, DeckProgram, DeckRefusal, FxParamChange,
    FxParamDescriptor, FxParamMapping, FxParamUnit, FxTarget, NonZeroU32, OfflinePlayer,
    OfflinePlayerOptions, ParameterKnot, PlayError, RouteKnob, SessionFrame, ToPrimitive, When,
    asset_source, assets,
    fixture::{
        CAPTURE, INPUT, SAMPLE_RATE, WARM, after, fx, long, prepared_with, render, test_slot, tone,
    },
    fx_slot, load_source, route_to,
};

pub(crate) type EqRequest = (
    When<SessionFrame>,
    DeckEqChange,
    Option<oneshot::Sender<Result<(), PlayError>>>,
);

pub(crate) type ProgramReceipts = UnboundedReceiver<(DeckParameter, ProgramVerdict)>;

pub(crate) struct EqInbox {
    queue: Queue<TestPools>,
    changes: UnboundedReceiver<EqRequest>,
    returned: UnboundedSender<(DeckParameter, ProgramVerdict)>,
}

impl EqInbox {
    pub(crate) fn new(
        queue: Queue<TestPools>,
    ) -> (Self, UnboundedSender<EqRequest>, ProgramReceipts) {
        let (sender, changes) = unbounded_channel();
        let (returned, receipts) = unbounded_channel();
        (
            Self {
                queue,
                changes,
                returned,
            },
            sender,
            receipts,
        )
    }

    fn apply_eq(&mut self, out: &mut Outbox<'_>) {
        while let Ok((at, change, reply)) = self.changes.try_recv() {
            let result = out.eq_at(at, vec![change]).map(|_| ());
            if let Some(reply) = reply {
                let _ = reply.send(result);
            } else {
                result.expect("public EQ admission");
            }
        }
    }
}

impl DeckControl for EqInbox {
    type Control = QueueControl<TestPools>;

    fn control(&self) -> Self::Control {
        self.queue.control()
    }
}

impl HostedDeck<TestPools> for EqInbox {
    fn drain(&mut self, pass: kithara::play::DeckPass<'_>, out: &mut Outbox<'_>) {
        self.apply_eq(out);
        self.queue.drain(pass, out);
    }

    fn settle(
        &mut self,
        receipt: TrackReceipt<'_>,
        pass: kithara::play::DeckPass<'_>,
        out: &mut Outbox<'_>,
    ) {
        if let TrackReceipt::Deck { outcome, batch, .. } = &receipt {
            for part in &batch.commands {
                if let DeckPart::Eq(DeckEqChange::Gain { band, .. }) = part {
                    if *band < pass.deck.eq.bands() {
                        assert!(matches!(outcome, Outcome::Applied { .. }));
                    } else {
                        assert!(matches!(
                            outcome,
                            Outcome::Rejected(Rejection::Refused(DeckRefusal::ParameterUnavailable {
                                parameter: DeckParameter::EqBand { band: rejected, .. },
                            })) if rejected == band
                        ));
                    }
                }
                if let DeckPart::Returned(Returned::Program(program)) = part {
                    let _ = self.returned.send((program.parameter(), program.verdict()));
                }
            }
        }
        self.queue.settle(receipt, pass, out);
    }

    fn tick(&mut self, pass: kithara::play::DeckPass<'_>, out: &mut Outbox<'_>) {
        self.apply_eq(out);
        self.queue.tick(pass, out);
    }

    delegate::delegate! {
        to self.queue {
            fn wants_output(&self) -> bool;
            fn worker(&self) -> Option<&PlayWorker<TestPools>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn hold(&mut self, waker: std::task::Waker);
            fn release(&mut self);
        }
    }
}

async fn change_deck_and_unrelated_rack(
    harness: &OfflinePlayer,
    control: &QueueControl<TestPools>,
) {
    let change = DeckFxChange::Param {
        unit: 0,
        change: FxParamChange {
            index: 0,
            value: 1.5,
        },
    };
    harness
        .run(control, move |queue| queue.fx(When::Next, vec![change]))
        .await
        .expect("deck parameter");
    let _ = render(harness, WARM, 64).await;
    harness
        .host()
        .fx(When::Next, vec![FxSlotChange::new(Rack(1), 0, 1.25)])
        .await
        .expect("unrelated rack change");
    let _ = render(harness, 128, 64).await;
    let rack = harness.host().fx_snapshot().await;
    assert_eq!(rack.value(Rack(1), 0), Some(1.25));
    assert_eq!(rack.value(Rack(0), 0), Some(1.0));
}

#[kithara::test(tokio, platform = all)]
#[case::route(FxTarget::Route)]
#[case::parameter(FxTarget::Param(0))]
async fn eq_and_fx_takeovers_change_only_the_addressed_field_and_deck(#[case] target: FxTarget) {
    let harness = prepared_with(64, tone, RouteKnob::DEFAULT).await;
    let mut decks = Vec::new();
    for _ in 0..2 {
        let queue = Queue::new(
            QueueConfig::builder()
                .store(memory_asset_store())
                .prep(
                    ResourcePrep::builder()
                        .worker(harness.worker().clone())
                        .build(),
                )
                .build(),
        );
        let (inbox, changes, receipts) = EqInbox::new(queue);
        let (member, snapshot) = harness
            .host()
            .insert_observed(inbox)
            .await
            .expect("resident queue");
        let control = member.control().clone();
        harness
            .run(&control, |queue| {
                queue.fx(When::Next, route_to(0, RouteKnob::MAX))
            })
            .await
            .expect("open the declared effect");
        decks.push((member, snapshot, changes, receipts));
    }
    let _ = render(&harness, 64, 64).await;
    let start = after(harness.deck_snapshot().at, 64);
    let mut addresses = Vec::new();
    for (member, snapshot, _, _) in &decks {
        let snapshot = snapshot.lock().clone();
        let parameters = vec![
            (fx(0, FxTarget::Route), [0.25, 0.75]),
            (fx(0, FxTarget::Param(0)), [0.5, 1.0]),
            (
                DeckParameter::EqBand {
                    band: 0,
                    layout: snapshot.eq.layout().expect("EQ scope"),
                },
                [0.0, -6.0],
            ),
        ];
        for &(parameter, values) in &parameters {
            let program = long(parameter, start, values);
            harness
                .run(member.control(), move |queue| {
                    queue.deck_programs(vec![program])
                })
                .await
                .expect("one owned program batch");
        }
        addresses.push(
            parameters
                .into_iter()
                .map(|(parameter, _)| parameter)
                .collect::<Vec<_>>(),
        );
    }
    let _ = render(&harness, 256, 64).await;
    let owners: Vec<_> = decks
        .iter()
        .zip(&addresses)
        .map(|((_, snapshot, _, _), parameters)| {
            parameters
                .iter()
                .map(|&parameter| {
                    let field = snapshot.lock().parameter(parameter).expect("parameter");
                    assert!(field.program().is_some());
                    (field.program(), field.authority())
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let layout = decks[0].1.lock().eq.layout().expect("first deck layout");
    let band = DeckMixerConfig::default().eq_bands() + usize::from(target != FxTarget::Route);
    let write = |band| {
        let gain = kithara::effects::GainDb::from(-3.0);
        (When::Next, DeckEqChange::Gain { band, layout, gain }, None)
    };
    decks[0].2.send(write(band)).expect("raw EQ command");
    let _ = render(&harness, 128, 64).await;
    for (deck, ((_, snapshot, _, returned), parameters)) in
        decks.iter_mut().zip(&addresses).enumerate()
    {
        assert!(
            returned.try_recv().is_err(),
            "invalid EQ gain returned a program from deck {deck}"
        );
        for (index, &parameter) in parameters.iter().enumerate() {
            let field = snapshot.lock().parameter(parameter).expect("same address");
            assert_eq!(
                (field.program(), field.authority()),
                owners[deck][index],
                "deck {deck}, {parameter:?}"
            );
        }
    }
    decks[0].2.send(write(0)).expect("valid EQ command");
    let _ = render(&harness, 128, 64).await;
    assert_eq!(
        decks[0].3.try_recv().expect("valid EQ returns its program"),
        (addresses[0][2], ProgramVerdict::Superseded)
    );
    for (deck, expected) in [None, owners[1][2].0].into_iter().enumerate() {
        let eq = decks[deck]
            .1
            .lock()
            .parameter(addresses[deck][2])
            .expect("EQ field");
        assert_eq!(eq.program(), expected);
    }
    change_deck_and_unrelated_rack(&harness, decks[0].0.control()).await;
    assert_eq!(
        decks[0].3.try_recv().expect("one parameter"),
        (addresses[0][1], ProgramVerdict::Superseded)
    );
    assert!(decks[0].3.try_recv().is_err());
    assert!(decks[1].3.try_recv().is_err());
    for (deck, (_, snapshot, _, _)) in decks.iter().enumerate() {
        let snapshot = snapshot.lock();
        let route = snapshot.parameter(addresses[deck][0]).expect("route");
        let param = snapshot.parameter(addresses[deck][1]).expect("parameter");
        drop(snapshot);
        assert_eq!((route.program(), route.authority()), owners[deck][0]);
        if deck == 0 {
            assert_eq!((param.program(), param.value()), (None, Some(1.5)));
            assert!(param.authority().is_some());
        } else {
            assert_eq!((param.program(), param.authority()), owners[deck][1]);
            assert!(param.value().is_some_and(|value| value < 1.0));
        }
    }
    drop(decks);
    harness.close().await;
}

struct Extreme {
    domain: [FxParamDescriptor; 1],
    value: f64,
}

impl DeckEffect for Extreme {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.domain
    }

    fn process(&mut self, input: [&[f32]; 2], output: [&mut [f32]; 2]) {
        for (input, output) in input.into_iter().zip(output) {
            for (input, output) in input.iter().zip(output) {
                *output = (f64::from(*input) * (self.value / 1.0e308))
                    .to_f32()
                    .expect("bounded normalized gain");
            }
        }
    }

    fn reset(&mut self) {}

    fn set(&mut self, change: FxParamChange) {
        assert!(
            self.domain[change.index].contains(change.value),
            "effect received invalid native value {}",
            change.value
        );
        self.value = change.value;
    }

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

fn extreme() -> Box<dyn DeckEffect> {
    Box::new(Extreme {
        domain: [FxParamDescriptor::checked(
            -1.0e308..=1.0e308,
            FxParamUnit::Ratio,
            Some(FxParamMapping::Linear),
        )
        .expect("finite domain")],
        value: 1.0e308,
    })
}

#[kithara::test(tokio, platform = all)]
async fn finite_extreme_program_values_stay_inside_the_effect_descriptor() {
    let harness = prepared_with(64, extreme, RouteKnob::MAX).await;
    let parameter = fx(0, FxTarget::Param(0));
    let start = after(harness.deck_snapshot().at, 64);
    let program = DeckProgram::new(
        parameter,
        vec![
            ParameterKnot::new(start, -1.0e308, CurveShape::LINEAR).expect("finite first"),
            ParameterKnot::new(after(start, 128), 1.0e308, CurveShape::HOLD).expect("finite last"),
        ],
    )
    .expect("valid native program");
    harness
        .with_queue(move |queue| queue.deck_programs(vec![program]))
        .await
        .expect("admit finite endpoints");
    let take = render(&harness, CAPTURE, 64).await;
    assert!(take.iter().all(|sample| sample.is_finite()));
    assert_eq!(
        harness
            .deck_snapshot()
            .parameter(parameter)
            .expect("endpoint")
            .value()
            .expect("delivered")
            .to_bits(),
        1.0e308_f64.to_bits()
    );
    harness.close().await;
}

#[kithara::test(tokio, platform = all)]
async fn session_rack_supplies_deck_slots_in_order() {
    use kithara::host::HostConfig;
    use kithara_integration_tests::bufpool_ext::pools;
    let empty = OfflinePlayer::new(HostConfig::offline(pools()).build()).await;
    empty.render(64).await;
    assert!(empty.deck_snapshot().fx.is_empty());
    empty.close().await;

    let player = OfflinePlayer::with_fx_rack(
        vec![test_slot(tone), fx_slot(|| Box::new(Curve(|x| x * x)))],
        OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .build(),
        SAMPLE_RATE,
    )
    .await;
    let player = load_source(
        player,
        asset_source(&assets::fixed_constant_wav_cd_half_44100()).into(),
    )
    .await;
    player
        .with_queue(move |queue| queue.fx(When::Next, crate::deck_fx::wet_units(2)))
        .await
        .expect("open both inserts");
    let half = vec![FxSlotChange::new(Rack(0), 0, 0.5)];
    player.host().fx(When::Next, half).await.expect("halve");
    let expected = (INPUT * 0.5).powi(2);
    let warm = render(&player, WARM, 64).await;
    assert!((warm[warm.len() - 1] - expected).abs() <= f32::EPSILON);
    let queue = Queue::new(
        QueueConfig::builder()
            .prep(
                ResourcePrep::builder()
                    .worker(player.worker().clone())
                    .build(),
            )
            .build(),
    );
    let (later, observed) = player
        .host()
        .insert_observed(queue)
        .await
        .expect("later deck");
    let _ = render(&player, 64, 64).await;
    player
        .run(later.control(), QueueControl::tick)
        .await
        .expect("t");
    let p0 = fx(0, FxTarget::Param(0));
    let seeded = observed.lock().parameter(p0).expect("seeded");
    assert_eq!(seeded.value(), Some(0.5));
    let knot = ParameterKnot::new(after(observed.lock().at, 64), 1.5, CurveShape::HOLD).expect("k");
    let prog = DeckProgram::new(p0, vec![knot]).expect("override");
    player
        .run(later.control(), move |queue| {
            queue.deck_programs(vec![prog])
        })
        .await
        .expect("later deck programs its own insert tone");
    let pcm = render(&player, WARM, 64).await;
    player
        .run(later.control(), QueueControl::tick)
        .await
        .expect("t");
    assert!(
        (pcm[pcm.len() - 1] - expected).abs() <= f32::EPSILON,
        "the later deck's insert program must not change the first processor"
    );
    assert_eq!(
        observed
            .lock()
            .parameter(fx(0, FxTarget::Param(0)))
            .expect("later tone")
            .value(),
        Some(1.5)
    );
    player.close().await;
}
