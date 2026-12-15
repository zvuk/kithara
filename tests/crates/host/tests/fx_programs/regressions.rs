use kithara::{
    host::DeckControl,
    platform::tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    play::{DeckEqChange, HostedDeck, Outbox, PlayWorker, ResourcePrep, TrackReceipt},
    queue::{Queue, QueueConfig},
};
use kithara_command::Outcome;
use kithara_integration_tests::{bufpool_ext::TestPools, memory_asset_store};
use kithara_render::{
    bridge::{DeckPart, Returned},
    rt::DeckMixerConfig,
};

use super::{fixture::*, *};

struct EqInbox {
    queue: Queue<TestPools>,
    changes: UnboundedReceiver<DeckEqChange>,
    returned: UnboundedSender<DeckParameter>,
}

impl EqInbox {
    fn apply_eq(&mut self, out: &mut Outbox<'_>) {
        while let Ok(change) = self.changes.try_recv() {
            out.eq_at(When::Next, vec![change])
                .expect("public EQ admission");
        }
    }
}

impl DeckControl for EqInbox {
    type Control = kithara::queue::QueueControl<TestPools>;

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
            if batch
                .commands
                .iter()
                .any(|part| matches!(part, DeckPart::Eq(DeckEqChange::Gain { .. })))
            {
                assert!(
                    matches!(outcome, Outcome::Applied { .. }),
                    "EQ gain admission remains applied"
                );
            }
            for part in &batch.commands {
                if let DeckPart::Returned(Returned::Program(program)) = part {
                    let _ = self.returned.send(program.parameter());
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

#[kithara::test(tokio, platform = all)]
#[case::route(FxTarget::Route)]
#[case::parameter(FxTarget::Param(0))]
async fn invalid_eq_gain_preserves_fx_programs_and_other_deck(#[case] target: FxTarget) {
    let harness = prepared_with(64, tone, RouteKnob::DEFAULT).await;
    let mut decks = Vec::new();
    for _ in 0..2 {
        let (changes, inbox) = unbounded_channel();
        let (returned, receipts) = unbounded_channel();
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
        let (member, snapshot) = harness
            .host()
            .insert_observed(EqInbox {
                queue,
                changes: inbox,
                returned,
            })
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
    // Past the EQ bands lie the deck's one unit's route, then its parameters.
    let band = DeckMixerConfig::default().eq_bands() + usize::from(target != FxTarget::Route);
    decks[0]
        .2
        .send(DeckEqChange::Gain {
            band,
            gain: kithara::effects::GainDb::from(-3.0),
        })
        .expect("raw EQ command");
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
    decks[0]
        .2
        .send(DeckEqChange::Gain {
            band: 0,
            gain: kithara::effects::GainDb::from(-3.0),
        })
        .expect("valid EQ command");
    let _ = render(&harness, 128, 64).await;
    assert_eq!(
        decks[0].3.try_recv().expect("valid EQ returns its program"),
        addresses[0][2]
    );
    assert_eq!(
        decks[0]
            .1
            .lock()
            .parameter(addresses[0][2])
            .expect("EQ field")
            .program(),
        None
    );
    assert_eq!(
        decks[1]
            .1
            .lock()
            .parameter(addresses[1][2])
            .expect("other EQ field")
            .program(),
        owners[1][2].0
    );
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
    use kithara::{
        effects::FxSlotParam, host::HostConfig, play::FxSlotChange, queue::QueueControl,
    };
    use kithara_integration_tests::{bufpool_ext::pools, offline::fx_slot_with_params};
    let empty = OfflinePlayer::new(HostConfig::offline(pools()).build()).await;
    empty.render(64).await;
    assert!(empty.deck_snapshot().fx.is_empty());
    empty.close().await;

    let mut tp = Vec::new();
    for (d, v) in tone().parameters().iter().cloned().zip([1.0, 1.0, 0.0]) {
        tp.push(FxSlotParam::checked(d, v).expect("tone"));
    }
    let player = OfflinePlayer::with_fx_rack(
        vec![
            fx_slot_with_params(tp, tone),
            fx_slot(|| Box::new(Curve(|x| x * x))),
        ],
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
    let half = vec![FxSlotChange::new(0, 0, 0.5)];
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
