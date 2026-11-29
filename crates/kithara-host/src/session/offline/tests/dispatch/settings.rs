use kithara_effects::LimiterConfig;
use kithara_play::{CrossfaderGain, DeckMixSettings, DeckMixSettingsChange, DeckMixerConfig};
use kithara_test_utils::off_thread::OffThread;
use ringbuf::traits::Consumer;

use super::*;

#[kithara::test]
fn each_tap_takes_one_group_and_idle_teardown_clears_both() {
    route_loss(RouteLossProbe::reset);

    let mut state = test_state(start_route_loss_stream);
    let id = insert(&mut state);

    let drops = Arc::new(AtomicU64::new(0));
    let mut outputs = OutputGroup::new();
    outputs.push(mix_tap_writer(&drops));
    outputs.push(mix_tap_writer(&drops));
    assert!(matches!(
        ask(
            &mut state,
            HostCommand::AttachOutputs {
                tap: Tap::Master,
                outputs,
            }
        ),
        Ok(())
    ));
    assert!(
        matches!(state.taps.slot(Tap::Master), Some(TapSlot::Installed(_))),
        "a tap armed on a running session reaches the graph at once"
    );

    let mut second = OutputGroup::new();
    second.push(mix_tap_writer(&drops));
    assert!(
        matches!(
            ask(
                &mut state,
                HostCommand::AttachOutputs {
                    tap: Tap::Master,
                    outputs: second,
                }
            ),
            Err(PlayError::Session(SessionError::TapActive))
        ),
        "a second consumer must be rejected instead of silently replacing the first"
    );

    let mut beside = OutputGroup::new();
    beside.push(mix_tap_writer(&drops));
    assert!(
        matches!(
            ask(
                &mut state,
                HostCommand::AttachOutputs {
                    tap: Tap::Output,
                    outputs: beside,
                }
            ),
            Ok(())
        ),
        "the output tap takes its own group beside the master tap"
    );

    remove(&mut state, id);
    assert!(state.session_limiter_node_id.is_none());
    assert!(
        state.taps.slot(Tap::Master).is_none() && state.taps.slot(Tap::Output).is_none(),
        "idle teardown must clear both taps with the context they lived in"
    );
}

#[kithara::test]
fn a_metronome_change_in_flight_at_an_idle_teardown_sounds_in_the_next_stream() {
    route_loss(RouteLossProbe::reset);

    let mut state = test_state(start_route_loss_stream);
    let id = insert(&mut state);
    assert!(matches!(
        ask(
            &mut state,
            HostCommand::Configure(
                HostSettingsChange::Metronome(MetronomeConfigChange::Enabled(true)),
                When::Next
            )
        ),
        Ok(())
    ));
    assert!(
        !state.settings.config().metronome().enabled(),
        "the change waits for a block that never renders"
    );

    remove(&mut state, id);
    assert!(
        state.settings.config().metronome().enabled(),
        "the teardown folds the change in flight into the settings"
    );

    insert(&mut state);
    let block = render_block(&mut state, 0);
    assert!(
        block.iter().any(|sample| sample.abs() > 0.1),
        "the first block of the next stream clicks session beat 0"
    );
}

#[kithara::test]
fn changes_past_the_queue_capacity_flow_while_blocks_render_without_a_tick() {
    route_loss(RouteLossProbe::reset);

    let mut state = test_state(start_route_loss_stream);
    insert(&mut state);
    let mut clock = 0;
    let initial = state.settings.config().metronome().level();
    // A change for the next moment lands one block of delivery after its
    // pass, so the block after the next one applies it.
    let mut applied = [initial, initial];
    for step in 0..2 * host_queue_capacity() {
        let (level, change) = level_change(step);
        assert!(
            matches!(configure_next(&mut state, change), Ok(())),
            "change {step} goes out"
        );
        assert_eq!(
            state.settings.config().metronome().level(),
            applied[0],
            "the Host reads the change the last block applied"
        );
        render_left(&mut state, &mut clock, 1);
        applied = [applied[1], level];
    }
}

#[kithara::test]
fn a_full_queue_refuses_a_change_until_a_block_answers_the_ones_in_flight() {
    route_loss(RouteLossProbe::reset);

    let mut state = test_state(start_route_loss_stream);
    insert(&mut state);
    let capacity = host_queue_capacity();
    for step in 0..capacity {
        assert!(
            matches!(configure_next(&mut state, level_change(step).1), Ok(())),
            "change {step} fits the queue"
        );
    }
    let before = *state.settings.config();

    assert!(matches!(
        configure_next(&mut state, level_change(capacity).1),
        Err(PlayError::Session(SessionError::HostQueueFull))
    ));
    assert_eq!(
        *state.settings.config(),
        before,
        "a refused change leaves the settings alone"
    );
    assert_eq!(
        state.settings.pending().count(),
        usize::from(capacity),
        "a refused change leaves the changes in flight alone"
    );

    let mut clock = 0;
    render_left(&mut state, &mut clock, 1);
    assert!(
        matches!(
            configure_next(&mut state, level_change(capacity).1),
            Err(PlayError::Session(SessionError::HostQueueFull))
        ),
        "the changes in flight wait one block of delivery for their frame"
    );
    render_left(&mut state, &mut clock, 1);
    assert!(matches!(
        configure_next(&mut state, level_change(capacity).1),
        Ok(())
    ));
    assert_eq!(
        state.settings.config().metronome().level(),
        level_change(capacity - 1).0,
        "the block applied every change in flight"
    );
}

#[kithara::test]
fn a_ducking_change_lowers_a_sounding_dc_along_a_ramp() {
    const DC: f32 = 0.25;
    /// The share of the session output `Hard` ducking leaves: 28 dB down.
    const HARD_DUCKED: f32 = 0.04;
    route_loss(RouteLossProbe::reset);

    let mut state = test_state(start_route_loss_stream);
    insert(&mut state);
    let session_output = state
        .session_output_node_id
        .expect("the session output runs");
    let ctx = state.ctx.as_mut().expect("the context runs");
    let dc = add_graph_node(ctx, DcNode(DC)).expect("the graph takes the source");
    ctx.connect(dc, session_output, &[(0, 0), (1, 1)], false)
        .expect("the source feeds the session output");
    ctx.update().expect("the graph takes the source in");
    let mut clock = 0;
    let before = render_left(&mut state, &mut clock, 8);
    let undiminished = *before.last().expect("the stream rendered");
    assert!(
        (undiminished - DC).abs() < 1e-4,
        "the DC reaches the output whole before the change: {undiminished}"
    );

    assert!(matches!(
        ask(
            &mut state,
            HostCommand::Configure(
                HostSettingsChange::Ducking(SessionDuckingMode::Hard),
                When::Next
            )
        ),
        Ok(())
    ));
    let after = render_left(&mut state, &mut clock, 40);

    let ducked = DC * HARD_DUCKED;
    let settled = *after.last().expect("the stream rendered");
    assert!(
        (settled - ducked).abs() < 1e-4,
        "the DC settles at the hard ducking: {settled}, not {ducked}"
    );
    let steepest = [undiminished]
        .iter()
        .chain(&after)
        .zip(&after)
        .map(|(previous, sample)| (sample - previous).abs())
        .fold(0.0, f32::max);
    assert!(
        steepest < (DC - ducked) / 100.0,
        "no step between neighbouring samples on the way down: {steepest}"
    );
}

#[kithara::test]
fn a_deck_attached_after_an_idle_teardown_leaves_through_the_next_one() {
    route_loss(RouteLossProbe::reset);

    let mut state = test_state(start_route_loss_stream);
    let first = insert(&mut state);
    remove(&mut state, first);

    let second = insert(&mut state);
    match ask(&mut state, HostCommand::Close(second)) {
        Ok(()) => {}
        Err(error) => {
            panic!("a deck that joined after a route boundary must follow the next: {error}")
        }
    }
}

#[kithara::test]
fn session_output_has_exactly_one_limiter_rebuilt_on_route_recreate() {
    route_loss(RouteLossProbe::reset);

    let mut state = test_state(start_route_loss_stream);
    let id = insert(&mut state);
    assert!(
        state.session_limiter_node_id.is_some(),
        "limiter node exists after start"
    );

    remove(&mut state, id);
    assert!(state.session_limiter_node_id.is_none());
    assert!(state.session_output_node_id.is_none());

    insert(&mut state);
    assert!(
        state.session_limiter_node_id.is_some(),
        "route recreate rebuilds the limiter node"
    );
}

#[kithara::test]
fn deck_tap_lifecycle_handles_pre_register_duplicate_detach_and_deck_removal() {
    route_loss(RouteLossProbe::reset);

    let mut state = test_state(start_route_loss_stream);
    let drops = Arc::new(AtomicU64::new(0));
    let pre_id = BeatGridId::allocate().expect("pre-registered deck id");

    let mut pre_outputs = OutputGroup::new();
    pre_outputs.push(mix_tap_writer(&drops));
    assert!(matches!(
        ask(
            &mut state,
            HostCommand::AttachOutputs {
                tap: Tap::Deck(pre_id),
                outputs: pre_outputs,
            }
        ),
        Ok(())
    ));
    assert!(
        matches!(
            state.taps.slot(Tap::Deck(pre_id)),
            Some(TapSlot::Requested(_))
        ),
        "a deck tap requested before the deck exists stays queued"
    );

    let mut duplicate = OutputGroup::new();
    duplicate.push(mix_tap_writer(&drops));
    assert!(matches!(
        ask(
            &mut state,
            HostCommand::AttachOutputs {
                tap: Tap::Deck(pre_id),
                outputs: duplicate,
            }
        ),
        Err(PlayError::Session(SessionError::TapActive))
    ));

    let prep = ResourcePrep::builder()
        .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
        .build();
    ask(
        &mut state,
        HostCommand::Register {
            id: pre_id,
            deck: Box::new(Queue::new(QueueConfig::builder().prep(prep).build())),
        },
    )
    .expect("register deck with pending tap");
    assert!(
        matches!(
            state.taps.slot(Tap::Deck(pre_id)),
            Some(TapSlot::Installed(_))
        ),
        "installing the deck promotes its queued tap into the graph"
    );

    let live_id = insert(&mut state);
    let mut live_outputs = OutputGroup::new();
    live_outputs.push(mix_tap_writer(&drops));
    assert!(matches!(
        ask(
            &mut state,
            HostCommand::AttachOutputs {
                tap: Tap::Deck(live_id),
                outputs: live_outputs,
            }
        ),
        Ok(())
    ));
    assert!(matches!(
        state.taps.slot(Tap::Deck(live_id)),
        Some(TapSlot::Installed(_))
    ));

    assert!(matches!(
        ask(
            &mut state,
            HostCommand::DetachOutputs {
                tap: Tap::Deck(live_id),
            }
        ),
        Ok(())
    ));
    assert!(state.taps.slot(Tap::Deck(live_id)).is_none());

    let mut reattached = OutputGroup::new();
    reattached.push(mix_tap_writer(&drops));
    assert!(matches!(
        ask(
            &mut state,
            HostCommand::AttachOutputs {
                tap: Tap::Deck(live_id),
                outputs: reattached,
            }
        ),
        Ok(())
    ));
    assert!(matches!(
        state.taps.slot(Tap::Deck(live_id)),
        Some(TapSlot::Installed(_))
    ));

    remove(&mut state, pre_id);
    assert!(
        state.taps.slot(Tap::Deck(pre_id)).is_none(),
        "removing a deck retires its deck tap"
    );
    assert!(
        matches!(
            state.taps.slot(Tap::Deck(live_id)),
            Some(TapSlot::Installed(_))
        ),
        "other deck taps stay installed when one deck leaves"
    );

    remove(&mut state, live_id);
    assert!(
        state.taps.slot(Tap::Deck(live_id)).is_none(),
        "idle teardown clears remaining deck taps"
    );
}

#[kithara::test(tokio)]
async fn deck_stems_and_master_tap_agree_below_and_above_limiter_ceiling() {
    let owner = OffThread::spawn("host-deck-taps", || {
        Ok::<_, ()>((test_state(start_route_loss_stream), 0_u64))
    })
    .await
    .expect("fixture owner starts");

    let drops = Arc::new(AtomicU64::new(0));
    let (ids, consumers) = owner
        .call({
            let drops = Arc::clone(&drops);
            move |(state, _)| {
                state.channel_config = kithara_command::ScopedConfig::builder()
                    .scopes(std::num::NonZeroU16::new(4).expect("four scopes"))
                    .scope(state.channel_config.values().scope)
                    .build();
                let worker = PlayWorker::new(PlayWorkerConfig::builder(pools()).build());
                let initial_gains = [0.3_f32, 0.5_f32, 0.7_f32];
                let mut ids = Vec::with_capacity(initial_gains.len());
                for gain in initial_gains {
                    let prep = ResourcePrep::builder()
                        .worker(worker.clone())
                        .block_on_underrun(true)
                        .build();
                    let deck = Queue::new(
                        QueueConfig::builder()
                            .prep(prep)
                            .mixer(
                                DeckMixerConfig::builder()
                                    .mix(
                                        DeckMixSettings::builder()
                                            .crossfader(
                                                CrossfaderGain::checked(gain)
                                                    .expect("valid crossfader gain"),
                                            )
                                            .build(),
                                    )
                                    .build(),
                            )
                            .build(),
                    );
                    let id = BeatGridId::allocate().expect("deck id");
                    ask(
                        state,
                        HostCommand::Register {
                            id,
                            deck: Box::new(deck),
                        },
                    )
                    .expect("register deck");
                    ids.push(id);
                }

                let mut consumers = Vec::new();
                for tap in [
                    Tap::Deck(ids[0]),
                    Tap::Deck(ids[1]),
                    Tap::Deck(ids[2]),
                    Tap::Master,
                ] {
                    let (producer, consumer) = HeapRb::<f32>::new(256 * 1024).split();
                    let mut outputs = OutputGroup::new();
                    outputs.push(MixTapWriter::new(producer, Arc::clone(&drops)));
                    ask(state, HostCommand::AttachOutputs { tap, outputs })
                        .expect("attach stem/master tap");
                    consumers.push(consumer);
                }
                (ids, consumers)
            }
        })
        .await;

    let directory = owner.call(|_| constant_fixture()).await;
    let wav = directory.path().join("constant.wav");
    for &id in &ids {
        play_fixture(&owner, id, &wav, 1).await;
    }

    let (mut deck_a, mut deck_b, mut deck_c, mut master) = {
        let mut iter = consumers.into_iter();
        (
            iter.next().expect("deck a consumer"),
            iter.next().expect("deck b consumer"),
            iter.next().expect("deck c consumer"),
            iter.next().expect("master consumer"),
        )
    };

    let (stems_below, master_below) = owner
        .call({
            let ids = ids.clone();
            move |(state, clock)| {
                for _ in 0..40 {
                    let _ = fixture_pass(state, clock);
                }
                let _: Vec<f32> = deck_a.pop_iter().collect();
                let _: Vec<f32> = deck_b.pop_iter().collect();
                let _: Vec<f32> = deck_c.pop_iter().collect();
                let _: Vec<f32> = master.pop_iter().collect();

                let _ = fixture_pass(state, clock);
                let a: Vec<f32> = deck_a.pop_iter().collect();
                let b: Vec<f32> = deck_b.pop_iter().collect();
                let c: Vec<f32> = deck_c.pop_iter().collect();
                let m: Vec<f32> = master.pop_iter().collect();

                state.owner.begin_pass();
                for &id in &ids {
                    state
                        .owner
                        .with_deck(id, &mut |_, out, _| {
                            out.mix(
                                When::Next,
                                DeckMixSettingsChange::Crossfader(CrossfaderGain::DEFAULT),
                            )
                            .expect("set unity gain");
                        })
                        .expect("held deck");
                }
                state.owner.pass();
                ((a, b, c, deck_a, deck_b, deck_c), (m, master))
            }
        })
        .await;

    let (a, b, c, mut deck_a, mut deck_b, mut deck_c) = stems_below;
    let (m, mut master) = master_below;
    assert_eq!(a.len(), 1024);
    assert_eq!(b.len(), 1024);
    assert_eq!(c.len(), 1024);
    assert_eq!(m.len(), 1024);
    for i in 0..1024 {
        assert!((a[i] - 0.15).abs() < 1e-4, "deck a stem[{i}] = {}", a[i]);
        assert!((b[i] - 0.25).abs() < 1e-4, "deck b stem[{i}] = {}", b[i]);
        assert!((c[i] - 0.35).abs() < 1e-4, "deck c stem[{i}] = {}", c[i]);
        let sum = a[i] + b[i] + c[i];
        assert!(
            (m[i] - sum).abs() < 1e-5,
            "below limiter ceiling, master[{i}]={} must equal sum(stems)={sum}",
            m[i]
        );
    }

    let (a2, b2, c2, m2) = owner
        .call(move |(state, clock)| {
            for _ in 0..40 {
                let _ = fixture_pass(state, clock);
            }
            let _: Vec<f32> = deck_a.pop_iter().collect();
            let _: Vec<f32> = deck_b.pop_iter().collect();
            let _: Vec<f32> = deck_c.pop_iter().collect();
            let _: Vec<f32> = master.pop_iter().collect();

            let _ = fixture_pass(state, clock);
            (
                deck_a.pop_iter().collect::<Vec<f32>>(),
                deck_b.pop_iter().collect::<Vec<f32>>(),
                deck_c.pop_iter().collect::<Vec<f32>>(),
                master.pop_iter().collect::<Vec<f32>>(),
            )
        })
        .await;

    let ceiling = f32::from(LimiterConfig::default().ceiling());
    assert_eq!(m2.len(), 1024);
    for i in 0..1024 {
        assert!(
            (a2[i] - 0.5).abs() < 1e-4,
            "deck a pre-sum stem[{i}]={}",
            a2[i]
        );
        assert!(
            (b2[i] - 0.5).abs() < 1e-4,
            "deck b pre-sum stem[{i}]={}",
            b2[i]
        );
        assert!(
            (c2[i] - 0.5).abs() < 1e-4,
            "deck c pre-sum stem[{i}]={}",
            c2[i]
        );
        let sum = a2[i] + b2[i] + c2[i];
        assert!(sum > 1.4, "raw stem sum exceeds limiter ceiling: {sum}");
        assert!(
            m2[i] <= ceiling + 1e-4 && m2[i] < sum,
            "master[{i}]={} must be limited below ceiling {ceiling} and below raw sum {sum}",
            m2[i]
        );
    }
    assert_eq!(drops.load(Ordering::Relaxed), 0, "no tap drops");
    owner.close().await;
}
