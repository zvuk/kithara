use std::num::NonZeroU32;

use firewheel::{ActivateInfo, backend::BackendProcessInfo, node::StreamStatus};
use kithara_command::{Batch, Port, When};
use kithara_config::ConfigOwner;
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
    settings::{HostSettingsChange, HostSettingsExec},
};

struct PausableStream {
    route_change: Option<kithara_play::RouteChangeReason>,
    processor: SessionProcessor,
    suspension: Result<bool, String>,
    frames: u32,
    sample_rate: NonZeroU32,
    audible: bool,
}

impl StreamControl for PausableStream {
    fn take_route_change(&mut self) -> Option<kithara_play::RouteChangeReason> {
        self.route_change.take()
    }

    fn suspend(&mut self) -> Result<bool, String> {
        self.suspension.clone()
    }
}

struct IdleSession(GraphSession<PausableStream>);

type TestState = IdleSession;

impl std::ops::Deref for IdleSession {
    type Target = GraphSession<PausableStream>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for IdleSession {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl IdleSession {
    fn new() -> Self {
        let mut session = Self::with_start(Self::start);
        session.add_deck();
        session
    }

    fn add_deck(&mut self) {
        let id = BeatGridId::allocate().expect("fixture grid id");
        if let Err(error) = self.install(id, EventBus::default()) {
            panic!("the deck failed to start: {error}");
        }
    }

    fn clock_samples(&self) -> i64 {
        self.ctx.as_ref().expect("context").audio_clock().samples.0
    }

    /// Renders one device block unless the device is paused.
    fn deliver_one_block(&mut self) -> bool {
        let Some(stream) = self.stream_mut() else {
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
    fn pass(&mut self) {
        self.tick().expect("session tick");
        self.publish_staged();
        sync_stream_activity(self, false, true).expect("stream activity sync");
    }

    /// Delivers a block before each pass and reports whether the output suspended.
    fn run_blocks(&mut self, blocks: usize) -> bool {
        for _ in 0..blocks {
            self.deliver_one_block();
            self.pass();
            if self.output_phase == OutputPhase::Suspended {
                return true;
            }
        }
        false
    }

    fn set_tempo(&mut self, at: When<SessionFrame>) {
        let tempo = Tempo::new(128.0).expect("fixture tempo");
        self.exec(HostSettingsChange::Tempo(tempo), at, &mut ())
            .expect("tempo change reaches the session");
    }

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
            route_change: None,
            processor,
            suspension: Ok(true),
            frames: 0,
            sample_rate,
            audible: false,
        })
    }

    fn with_start<F>(start: F) -> Self
    where
        F: FnMut(&mut SessionGraph, u32, &mut [DeckNode]) -> Result<PausableStream, String>
            + Send
            + 'static,
    {
        Self(test_state(start))
    }
}

const SETTLE_BLOCKS: usize = 16;

#[kithara::test]
fn an_idle_output_ends_its_axis_and_reopens_through_route_recovery() {
    let mut state = IdleSession::new();
    assert!(
        state.run_blocks(SETTLE_BLOCKS),
        "a silent idle session suspends"
    );
    assert!(state.stream.is_none());
    let boundary = state.root.grid().clone();
    assert!(matches!(boundary.state(), BeatGridState::Unavailable(_)));

    state.pass();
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
        !state.deliver_one_block(),
        "a paused device renders nothing"
    );

    state.set_tempo(When::Next);
    state.pass();
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(state.stream.is_some());
    assert!(matches!(
        state.view().grid().state(),
        BeatGridState::Unavailable(_)
    ));
    assert!(state.deliver_one_block());
    state.pass();
    assert!(
        state.iteration_clock.is_some(),
        "a resumed session has its pass clock back"
    );
    assert!(state.clock_samples() > 0);
    assert_ne!(state.view().grid().stamp(), boundary.stamp());
    assert!(matches!(state.view().grid().state(), BeatGridState::Live));
}

#[kithara::test]
#[case::retained(|state: &mut TestState| state.retains_output = true)]
#[case::continuous(|state: &mut TestState| state.stream_activity.continuous = true)]
#[case::two_decks(IdleSession::add_deck)]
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
    let mut state = IdleSession::new();
    hold(&mut state);
    assert!(!state.run_blocks(SETTLE_BLOCKS));
    assert!(state.stream.is_some());
    assert!(state.iteration_clock.is_some());
    assert!(matches!(state.view().grid().state(), BeatGridState::Live));
}

#[kithara::test]
#[case::settings(false)]
#[case::empty_batch(true)]
fn a_scheduled_change_keeps_the_output_running_until_it_applies(#[case] empty: bool) {
    let mut state = IdleSession::new();
    state.deliver_one_block();
    state.pass();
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
        state.set_tempo(at);
    }

    let before_due = SETTLE_BLOCKS - 2;
    assert!(
        !state.run_blocks(before_due),
        "pending timed work holds the clock"
    );
    assert!(
        state.run_blocks(SETTLE_BLOCKS * 2),
        "the applied change releases it"
    );
}

#[kithara::test]
fn an_output_that_cannot_pause_keeps_its_clock() {
    let mut state = IdleSession::new();
    state.stream_mut().expect("stream").suspension = Ok(false);
    assert!(!state.run_blocks(SETTLE_BLOCKS));
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(state.iteration_clock.is_some());
    assert!(
        state.deliver_one_block(),
        "an unpaused device keeps rendering"
    );
}

#[kithara::test]
fn a_failed_resume_stays_in_route_recovery_until_a_new_stream_starts() {
    let mut starts = 0;
    let mut state = IdleSession::with_start(move |ctx, rate, decks| {
        starts += 1;
        if starts == 2 {
            return Err("fixture play failure".to_owned());
        }
        IdleSession::start(ctx, rate, decks)
    });
    state.add_deck();
    assert!(state.run_blocks(SETTLE_BLOCKS));
    let boundary = state.root.grid().clone();
    state.set_tempo(When::Next);
    state.tick().expect("session tick");
    state.publish_staged();
    assert!(sync_stream_activity(&mut state.0, false, true).is_err());
    assert_eq!(state.output_phase, OutputPhase::Starting);
    assert!(state.stream.is_none());
    assert_eq!(state.view().grid(), boundary);
    state.pass();
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(state.deliver_one_block());
}

#[kithara::test]
fn suspension_waits_for_the_output_tail_after_the_source_is_removed() {
    let mut state = IdleSession::with_start(IdleSession::start);
    state.output = SessionOutput::new(
        LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(5.0).expect("lookahead"))
            .build(),
        Vec::new(),
        Vec::new(),
        consts::DEFAULT_MAX_SAMPLE_RATE,
        state.settings.config().sample_rate(),
        pools(),
    )
    .expect("fixture output");
    state.add_deck();
    let master = state.session_output_node_id.expect("master node");
    let ctx = state.ctx_mut().expect("context");
    let tone = ctx
        .add_node(DeterministicToneNode::new(()), None)
        .expect("tone");
    ctx.connect(tone, master, &[(0, 0), (1, 1)], false)
        .expect("tone route");
    state.pass();
    assert!(!state.run_blocks(SETTLE_BLOCKS));
    assert!(state.stream_mut().expect("stream").audible);

    state
        .ctx_mut()
        .expect("context")
        .remove_node(tone)
        .expect("remove tone");
    state.pass();
    let mut tail_blocks = 0;
    for _ in 0..SETTLE_BLOCKS {
        assert!(state.deliver_one_block());
        let audible = state.stream_mut().expect("stream").audible;
        state.pass();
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
    let mut state = IdleSession::new();
    assert!(state.run_blocks(SETTLE_BLOCKS));
    tap::attach(&mut state, Tap::Output, OutputGroup::new()).expect("output tap");
    state.pass();
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(state.stream.is_some());
    assert!(!state.run_blocks(SETTLE_BLOCKS));
    tap::detach(&mut state, Tap::Output);
    assert!(state.run_blocks(SETTLE_BLOCKS));
}

#[kithara::test]
fn idle_resume_does_not_report_a_hardware_route_change() {
    let bus = EventBus::default();
    let mut events = bus.subscribe::<kithara_play::SessionEvent>();
    let mut state = IdleSession::with_start(IdleSession::start);
    state
        .install(BeatGridId::allocate().expect("deck"), bus)
        .expect("deck route");
    assert!(state.run_blocks(SETTLE_BLOCKS));
    state.set_tempo(When::Next);
    state.pass();
    assert!(
        events.try_recv().is_err(),
        "idle wake does not change the hardware route"
    );
    state.stream_mut().expect("stream").suspension = Err("hardware fault".to_owned());
    for _ in 0..SETTLE_BLOCKS {
        state.deliver_one_block();
        state.pass();
        if let Ok(event) = events.try_recv() {
            assert!(matches!(
                event.event,
                kithara_play::SessionEvent::RouteChanged { .. }
            ));
            assert_eq!(state.output_phase, OutputPhase::Running);
            return;
        }
    }
    panic!("a hardware suspension failure must invalidate the route");
}

#[kithara::test]
fn a_native_loss_notification_reopens_even_while_the_old_processor_is_retained() {
    let bus = EventBus::default();
    let mut events = bus.subscribe::<kithara_play::SessionEvent>();
    let mut state = IdleSession::with_start(IdleSession::start);
    state.output_device.requested =
        crate::OutputDeviceSelection::Named(crate::OutputDeviceId::from("usb:lost".to_owned()));
    state
        .install(BeatGridId::allocate().expect("deck"), bus)
        .expect("initial route");
    state.deliver_one_block();
    state.stream_mut().expect("live stream").route_change =
        Some(kithara_play::RouteChangeReason::OldDeviceUnavailable);
    state.pass();
    assert!(state.root_view.output_device().fell_back_to_default);
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(matches!(
        events.try_recv().expect("recovery event").event,
        kithara_play::SessionEvent::RouteChanged {
            reason: kithara_play::RouteChangeReason::OldDeviceUnavailable,
            ..
        }
    ));
}

#[kithara::test]
fn a_configuration_invalidation_reopens_the_pinned_output_without_fallback() {
    let bus = EventBus::default();
    let mut events = bus.subscribe::<kithara_play::SessionEvent>();
    let mut state = IdleSession::with_start(IdleSession::start);
    let requested =
        crate::OutputDeviceSelection::Named(crate::OutputDeviceId::from("usb:present".to_owned()));
    state.output_device.requested = requested.clone();
    state
        .install(BeatGridId::allocate().expect("deck"), bus)
        .expect("initial route");
    state.deliver_one_block();
    state.stream_mut().expect("live stream").route_change =
        Some(kithara_play::RouteChangeReason::RouteConfigurationChange);
    state.pass();
    let snapshot = state.root_view.output_device();
    assert_eq!(snapshot.requested, requested);
    assert!(
        !snapshot.fell_back_to_default,
        "an invalidated stream must not displace the pinned device"
    );
    assert!(snapshot.reroute_reason.is_none());
    assert!(!state.pending_fallback);
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(state.stream.is_some());
    assert!(matches!(
        events.try_recv().expect("reopen event").event,
        kithara_play::SessionEvent::RouteChanged {
            reason: kithara_play::RouteChangeReason::RouteConfigurationChange,
            ..
        }
    ));
}
