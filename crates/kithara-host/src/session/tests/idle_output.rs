use std::num::NonZeroU32;

use firewheel::{ActivateInfo, backend::BackendProcessInfo, node::StreamStatus};
use kithara_command::{Batch, Port, When};
use kithara_effects::{LimiterConfig, LookaheadMs};
use kithara_events::EventBus;
use kithara_output::OutputGroup;
use kithara_platform::time::Duration;
use kithara_play::{PlayError, Tempo};
use kithara_signal::{FrameCount, SessionFrame};
use kithara_test_utils::{bufpool::pools, kithara};
use kithara_warp::{BeatGridId, BeatGridState};

use crate::{
    MetronomeConfigChange,
    api::Tap,
    consts,
    host::{HostSettingsChange, HostSettingsExec},
    rt::SessionOutput,
    session::{
        activity::{StreamControl, sync_stream_activity},
        context::SessionGraph,
        graph::tap,
        processor::SessionProcessor,
        state::{DeckNode, OutputPhase},
        tests::{
            graph::{GraphSession, state as test_state},
            ring::DeterministicToneNode,
        },
    },
};

struct PausableStream {
    processor: SessionProcessor,
    pause_supported: bool,
    frames: u32,
    sample_rate: NonZeroU32,
    audible: bool,
}

impl StreamControl for PausableStream {
    fn suspend(&mut self) -> Result<bool, String> {
        Ok(self.pause_supported)
    }
}

type TestState = GraphSession<PausableStream>;

fn start(
    ctx: &mut SessionGraph,
    sample_rate: u32,
    _decks: &mut [DeckNode],
) -> Result<PausableStream, String> {
    let sample_rate = NonZeroU32::new(sample_rate).expect("non-zero session rate");
    let processor = ctx
        .activate(ActivateInfo {
            sample_rate,
            max_block_frames: NonZeroU32::new(512).expect("fixture block size is non-zero"),
            num_stream_in_channels: 0,
            num_stream_out_channels: 2,
            input_to_output_latency_seconds: 0.0,
        })
        .map_err(|error| error.to_string())?;
    Ok(PausableStream {
        processor,
        pause_supported: true,
        frames: 0,
        sample_rate,
        audible: false,
    })
}

fn session() -> TestState {
    let mut state = test_state(start);
    add_deck(&mut state);
    state
}

fn add_deck(state: &mut TestState) {
    let id = BeatGridId::allocate().expect("fixture grid id");
    if let Err(error) = state.install(id, EventBus::default()) {
        panic!("the deck failed to start: {error}");
    }
}

/// Renders one device block unless the device is paused.
fn deliver_one_block(state: &mut TestState) -> bool {
    let Some(stream) = state.stream_mut() else {
        return false;
    };
    let mut output = [0.0_f32; consts::GRAPH_BLOCK_FRAMES * 2];
    stream.processor.render(
        &mut output,
        BackendProcessInfo {
            frames: consts::GRAPH_BLOCK_FRAMES,
            process_timestamp: Some(bevy_platform::time::Instant::now()),
            duration_since_stream_start: Duration::from_secs_f64(
                f64::from(stream.frames) / f64::from(stream.sample_rate.get()),
            ),
            input_stream_status: StreamStatus::empty(),
            output_stream_status: StreamStatus::empty(),
            dropped_frames: 0,
            process_to_playback_delay: None,
        },
    );
    stream.frames += u32::try_from(consts::GRAPH_BLOCK_FRAMES).expect("fixture block fits u32");
    stream.audible = output.iter().any(|sample| sample.abs() > 0.000_001);
    true
}

/// One owner pass in the order the Host runs it.
fn pass(state: &mut TestState) {
    state.tick().expect("session tick");
    state.publish_staged();
    sync_stream_activity(state).expect("stream activity sync");
}

/// Delivers a block before each pass and reports whether the output suspended.
fn run_blocks(state: &mut TestState, blocks: usize) -> bool {
    for _ in 0..blocks {
        deliver_one_block(state);
        pass(state);
        if state.output_phase == OutputPhase::Suspended {
            return true;
        }
    }
    false
}

fn clock_samples(state: &TestState) -> i64 {
    state
        .ctx
        .as_ref()
        .map_or(-1, |ctx| ctx.audio_clock().samples.0)
}

fn set_tempo(state: &mut TestState, at: When<SessionFrame>) {
    let tempo = Tempo::new(128.0).expect("fixture tempo");
    state
        .exec(HostSettingsChange::Tempo(tempo), at, &mut ())
        .expect("tempo change reaches the session");
}

const SETTLE_BLOCKS: usize = 16;

#[kithara::test]
fn an_idle_output_ends_its_axis_and_reopens_through_route_recovery() {
    let mut state = session();
    assert!(
        run_blocks(&mut state, SETTLE_BLOCKS),
        "a silent idle session suspends"
    );
    assert!(state.stream.is_none());
    let boundary = state.root.grid().clone();
    assert!(matches!(boundary.state(), BeatGridState::Unavailable(_)));

    pass(&mut state);
    assert!(
        state.iteration_clock.is_none(),
        "a suspended session has no pass clock"
    );
    assert!(matches!(
        state.check_when(When::At(SessionFrame::new(i64::MAX))),
        Err(PlayError::Untimed)
    ));
    assert!(matches!(
        state.view().grid().state(),
        BeatGridState::Unavailable(_)
    ));

    assert!(
        !deliver_one_block(&mut state),
        "a paused device renders nothing"
    );

    set_tempo(&mut state, When::Next);
    pass(&mut state);
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(state.stream.is_some());
    assert!(matches!(
        state.view().grid().state(),
        BeatGridState::Unavailable(_)
    ));
    assert!(deliver_one_block(&mut state));
    pass(&mut state);
    assert!(
        state.iteration_clock.is_some(),
        "a resumed session has its pass clock back"
    );
    assert!(clock_samples(&state) > 0);
    assert_ne!(state.view().grid().stamp(), boundary.stamp());
    assert!(matches!(state.view().grid().state(), BeatGridState::Live));
}

#[kithara::test]
#[case::continuous(|state: &mut TestState| state.stream_activity.continuous = true)]
#[case::two_decks(add_deck)]
#[case::tap(|state: &mut TestState| {
    tap::attach(state, Tap::Output, OutputGroup::new()).expect("output tap");
})]
#[case::metronome(|state: &mut TestState| {
    state
        .exec(
            HostSettingsChange::Metronome(MetronomeConfigChange::Enabled(true)),
            When::Next,
            &mut (),
        )
        .expect("metronome change reaches the session");
})]
fn an_output_whose_clock_is_needed_never_suspends(#[case] hold: fn(&mut TestState)) {
    let mut state = session();
    hold(&mut state);
    assert!(!run_blocks(&mut state, SETTLE_BLOCKS));
    assert!(state.stream.is_some());
    assert!(state.iteration_clock.is_some());
}

#[kithara::test]
#[case::settings(false)]
#[case::empty_batch(true)]
fn a_scheduled_change_keeps_the_output_running_until_it_applies(#[case] empty: bool) {
    let mut state = session();
    deliver_one_block(&mut state);
    pass(&mut state);
    let clock = state
        .iteration_clock
        .expect("a running session has a pass clock");
    let lead = FrameCount::new(consts::GRAPH_BLOCK_FRAMES * SETTLE_BLOCKS);
    let at = When::At(clock.now + clock.delivery + lead);
    if empty {
        state
            .channel
            .as_mut()
            .expect("channel")
            .send(
                at,
                Batch {
                    basis: Vec::new(),
                    commands: Vec::new(),
                },
            )
            .expect("timed fence");
    } else {
        set_tempo(&mut state, at);
    }

    let before_due = SETTLE_BLOCKS - 2;
    assert!(
        !run_blocks(&mut state, before_due),
        "pending timed work holds the clock"
    );
    assert!(
        run_blocks(&mut state, SETTLE_BLOCKS * 2),
        "the applied change releases it"
    );
}

#[kithara::test]
fn an_output_that_cannot_pause_keeps_its_clock() {
    let mut state = session();
    state.stream_mut().expect("stream").pause_supported = false;
    assert!(!run_blocks(&mut state, SETTLE_BLOCKS));
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(state.iteration_clock.is_some());
    assert!(
        deliver_one_block(&mut state),
        "an unpaused device keeps rendering"
    );
}

#[kithara::test]
fn a_failed_resume_stays_in_route_recovery_until_a_new_stream_starts() {
    let mut starts = 0;
    let mut state = test_state(move |ctx, rate, decks| {
        starts += 1;
        if starts == 2 {
            return Err("fixture play failure".to_owned());
        }
        start(ctx, rate, decks)
    });
    add_deck(&mut state);
    assert!(run_blocks(&mut state, SETTLE_BLOCKS));
    let boundary = state.root.grid().clone();
    set_tempo(&mut state, When::Next);
    state.tick().expect("session tick");
    state.publish_staged();
    assert!(sync_stream_activity(&mut state).is_err());
    assert_eq!(state.output_phase, OutputPhase::Starting);
    assert!(state.stream.is_none());
    assert_eq!(state.view().grid(), boundary);
    pass(&mut state);
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(deliver_one_block(&mut state));
}

#[kithara::test]
fn suspension_waits_for_the_output_tail_after_the_source_is_removed() {
    let mut state = test_state(start);
    state.output = SessionOutput::new(
        LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(5.0).expect("lookahead"))
            .build(),
        pools(),
    );
    add_deck(&mut state);
    let master = state.session_output_node_id.expect("master node");
    let ctx = state.ctx_mut().expect("context");
    let tone = ctx
        .add_node(DeterministicToneNode::new(()), None)
        .expect("tone");
    ctx.connect(tone, master, &[(0, 0), (1, 1)], false)
        .expect("tone route");
    pass(&mut state);
    assert!(!run_blocks(&mut state, SETTLE_BLOCKS));
    assert!(state.stream_mut().expect("stream").audible);

    state
        .ctx_mut()
        .expect("context")
        .remove_node(tone)
        .expect("remove tone");
    pass(&mut state);
    let mut tail_blocks = 0;
    for _ in 0..SETTLE_BLOCKS {
        assert!(deliver_one_block(&mut state));
        let audible = state.stream_mut().expect("stream").audible;
        pass(&mut state);
        if audible {
            tail_blocks += 1;
            assert_eq!(state.output_phase, OutputPhase::Running);
        }
        if state.output_phase == OutputPhase::Suspended {
            break;
        }
    }
    assert!(
        tail_blocks > 0,
        "the limiter retains audible output after removal"
    );
    assert_eq!(state.output_phase, OutputPhase::Suspended);
}

#[kithara::test]
fn attaching_a_tap_wakes_suspended_output() {
    let mut state = session();
    assert!(run_blocks(&mut state, SETTLE_BLOCKS));
    tap::attach(&mut state, Tap::Output, OutputGroup::new()).expect("output tap");
    pass(&mut state);
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(state.stream.is_some());
    assert!(!run_blocks(&mut state, SETTLE_BLOCKS));
    tap::detach(&mut state, Tap::Output);
    assert!(run_blocks(&mut state, SETTLE_BLOCKS));
}
