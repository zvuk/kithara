use super::{
    Arc, AtomicU64, ConfigOwner, HostCommand, HostSettingsChange, HostSettingsExec,
    MetronomeConfigChange, OutputGroup, PlayError, SessionDuckingMode, SessionError, Tap, TapSlot,
    Tempo, When, add_graph_node, kithara,
    mock::{
        DcNode, PcmNode, RouteLossProbe, TestState, ask, ask_for_seq, configure_next,
        host_queue_capacity, insert, level_change, mix_tap_writer, remove, render_block,
        render_left, route_loss, start_route_loss_stream, test_state,
    },
};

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
    let configure =
        |change| HostCommand::Configure(HostSettingsChange::Metronome(change), When::Next);
    let edit = ask_for_seq(&mut state, configure(MetronomeConfigChange::Enabled(true)))
        .expect("the Host accepts the change")
        .expect("a render graph carries the change");
    let held = state.root_view.unsettled();
    assert_eq!(held, [edit]);
    assert!(
        !state.settings.config().metronome().enabled(),
        "the change waits for a block that never renders"
    );

    remove(&mut state, id);
    assert!(
        state.settings.config().metronome().enabled(),
        "the teardown folds the change in flight into the settings"
    );
    assert!(
        state.root_view.unsettled().is_empty(),
        "no edit outlives its channel"
    );
    assert!(matches!(
        ask_for_seq(&mut state, configure(MetronomeConfigChange::Level(0.5))),
        Ok(None)
    ));
    assert_eq!(
        state.root_view.settings().metronome().level(),
        0.5,
        "without a channel the Host applies a change before it answers"
    );
    assert!(state.root_view.unsettled().is_empty());

    insert(&mut state);
    let second = ask_for_seq(&mut state, configure(MetronomeConfigChange::Level(0.75)))
        .expect("the next context accepts the change")
        .expect("the new graph queues the change");
    assert_ne!(second, edit);
    assert_eq!(state.root_view.unsettled(), [second]);
    assert!(!held.contains(&second));
    assert!(!state.root_view.unsettled().contains(&edit));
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
fn limiter_control_a_read_takes_the_deepest_reduction_since_the_last_one() {
    const DC: f32 = 1.0;
    let ceiling = |value: f32| {
        HostSettingsChange::LimiterCeiling(
            kithara_effects::Ceiling::try_from(value).expect("fixture ceilings are in range"),
        )
    };
    let reduction =
        |samples: &[f32]| -20.0 * samples.iter().fold(1.0_f32, |low, s| low.min(*s)).log10();
    route_loss(RouteLossProbe::reset);

    let mut state = test_state(start_route_loss_stream);
    insert(&mut state);
    let mut clock = 0;
    assert_eq!(
        state.root_view.take_limiter_reduction(),
        0.0,
        "an idle session reports no reduction"
    );
    render_left(&mut state, &mut clock, 4);
    assert_eq!(
        state.root_view.take_limiter_reduction(),
        0.0,
        "a silent session reports no reduction"
    );

    let session_output = state
        .session_output_node_id
        .expect("the session output runs");
    let ctx = state.ctx.as_mut().expect("the context runs");
    let dc = add_graph_node(ctx, DcNode(DC)).expect("the graph takes the source");
    ctx.connect(dc, session_output, &[(0, 0), (1, 1)], false)
        .expect("the source feeds the session output");
    ctx.update().expect("the graph takes the source in");
    assert!(matches!(configure_next(&mut state, ceiling(0.5)), Ok(())));
    let mut interval = render_left(&mut state, &mut clock, 8);
    let deep = reduction(&interval);
    assert!(
        (deep - 6.02).abs() < 0.1,
        "a half ceiling cuts the DC by about 6 dB: {deep}"
    );
    assert!(matches!(configure_next(&mut state, ceiling(0.89)), Ok(())));
    interval.extend(render_left(&mut state, &mut clock, 100));
    let shallow = reduction(&interval[interval.len() - 512..]);
    assert!(
        shallow < deep - 4.0,
        "the raised ceiling cuts far less by the end: {shallow}"
    );

    let read = state.root_view.take_limiter_reduction();
    assert!(
        (read - reduction(&interval)).abs() < 1e-4,
        "the read takes the deepest reduction of its interval: {read}, not {deep}"
    );
    assert_eq!(
        state.root_view.take_limiter_reduction(),
        0.0,
        "a read without audio since the last reports nothing"
    );
    let steady = render_left(&mut state, &mut clock, 4);
    let read = state.root_view.take_limiter_reduction();
    assert!(
        (read - reduction(&steady)).abs() < 1e-4,
        "the next read takes the shallow reduction: {read}"
    );

    assert!(matches!(
        configure_next(&mut state, HostSettingsChange::LimiterEnabled(false)),
        Ok(())
    ));
    render_left(&mut state, &mut clock, 4);
    assert_eq!(
        state.root_view.take_limiter_reduction(),
        0.0,
        "off reports no reduction once its switch settles"
    );
    let off = render_left(&mut state, &mut clock, 2);
    assert!(
        off.iter().all(|sample| *sample == DC),
        "off passes the DC at unity"
    );
    assert_eq!(
        state.root_view.take_limiter_reduction(),
        0.0,
        "off keeps reporting no reduction"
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

/// A decorator that forwards a sample rate as a live change gets the session
/// maximum a configured change gets.
#[kithara::test]
fn a_sample_rate_forwarded_as_a_live_change_stays_within_the_session_maximum() {
    let mut state = test_state(start_route_loss_stream);
    let before = state.settings.config().sample_rate();
    let above = state.output.max_sample_rate().saturating_add(1);

    let refused = state
        .owner
        .exec_live(HostSettingsChange::SampleRate(above), When::Next, &mut ());

    assert!(
        matches!(&refused, Err(PlayError::InvalidParameter { name, .. }) if name == "sample_rate"),
        "{refused:?}"
    );
    assert_eq!(state.settings.config().sample_rate(), before);
}

/// A session whose output plays `samples` from its first rendered block, and
/// the clock that block renders at.
fn playing(samples: Vec<f32>) -> (TestState, u64) {
    route_loss(RouteLossProbe::reset);
    let mut state = test_state(start_route_loss_stream);
    insert(&mut state);
    let session_output = state
        .session_output_node_id
        .expect("the session output runs");
    let ctx = state.ctx.as_mut().expect("the context runs");
    let source = add_graph_node(ctx, PcmNode::new(samples)).expect("the graph takes the source");
    ctx.connect(source, session_output, &[(0, 0), (1, 1)], false)
        .expect("the source feeds the session output");
    ctx.update().expect("the graph takes the source in");
    (state, 0)
}

/// Sends `change` for session frame `frame`.
fn configure_at(state: &mut TestState, change: HostSettingsChange, frame: i64) {
    assert!(matches!(
        ask(
            state,
            HostCommand::Configure(change, When::At(kithara_signal::SessionFrame::new(frame)))
        ),
        Ok(())
    ));
}

#[kithara::test]
fn limiter_control_an_unrelated_change_inside_a_block_leaves_the_output_alone() {
    /// The frame before a tempo change, inside the third block.
    const IMPULSE: usize = 1_087;
    let render = |change: bool| {
        let mut samples = vec![0.0; 2_048];
        samples[IMPULSE] = 0.9;
        let (mut state, mut clock) = playing(samples);
        let mut left = render_left(&mut state, &mut clock, 1);
        if change {
            configure_at(
                &mut state,
                HostSettingsChange::Tempo(Tempo::new(128.0).expect("fixture tempo is in range")),
                1_088,
            );
        }
        left.extend(render_left(&mut state, &mut clock, 3));
        left
    };
    let bits = |samples: &[f32]| samples.iter().map(|s| s.to_bits()).collect::<Vec<_>>();
    let plain = render(false);
    let split = render(true);
    assert_eq!(
        plain[IMPULSE], 0.9,
        "an impulse under the ceiling passes at unity on its frame"
    );
    assert_eq!(
        bits(&split),
        bits(&plain),
        "a tempo change on the next frame changes no sample"
    );
}

#[kithara::test]
fn limiter_control_switching_off_ends_an_unread_interval_even_when_on_follows_in_the_block() {
    /// The first frame of the block that switches off on its first frame,
    /// on again 300 frames later, and turns the source quiet.
    const QUIET: usize = 2_560;
    const ON: usize = 300;
    let mut samples = vec![1.0; QUIET];
    samples.resize(QUIET + 1_024, 0.25);
    let (mut state, mut clock) = playing(samples);
    let reduction =
        |gains: &[f32]| -20.0 * gains.iter().fold(1.0_f32, |low, g| low.min(*g)).log10();
    assert!(matches!(
        configure_next(
            &mut state,
            HostSettingsChange::LimiterCeiling(
                kithara_effects::Ceiling::try_from(0.5).expect("half scale is in range")
            )
        ),
        Ok(())
    ));
    render_left(&mut state, &mut clock, 4);
    let start = i64::try_from(QUIET).expect("the frame fits a session frame");
    configure_at(&mut state, HostSettingsChange::LimiterEnabled(false), start);
    let on = start + i64::try_from(ON).expect("the offset fits a session frame");
    configure_at(&mut state, HostSettingsChange::LimiterEnabled(true), on);
    let loud = render_left(&mut state, &mut clock, 1);
    assert!(
        (reduction(&loud) - 6.02).abs() < 0.1,
        "the loud block is cut by about 6 dB, unread: {}",
        reduction(&loud)
    );

    let quiet = render_left(&mut state, &mut clock, 1);
    let since_on: Vec<f32> = quiet[ON..].iter().map(|sample| sample / 0.25).collect();
    let expected = reduction(&since_on);
    assert!(
        expected < reduction(&loud) - 1.0,
        "the gain still releasing after on cuts less than the loud block: {expected}"
    );
    let read = state.root_view.take_limiter_reduction();
    assert!(
        (read - expected).abs() < 1e-3,
        "the read starts where the switch came to rest off: {read}, not {expected}"
    );
}
