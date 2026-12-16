use kithara_events::EventBus;
use kithara_play::{RouteChangeReason, SessionEvent};

use super::*;
use crate::{
    OutputDeviceId, OutputDeviceInfo, OutputDeviceSelection, output_device::ResolvedOutput,
    session::protocol::StreamStartError,
};

fn device(uid: &str) -> OutputDeviceInfo {
    OutputDeviceInfo {
        id: OutputDeviceId::from(uid.to_owned()),
        name: "USB DAC".into(),
        is_default: false,
        channels: 2,
        sample_rates: vec![44_100, 48_000],
    }
}

fn device_state() -> TestState {
    let mut state = test_state(start_route_loss_stream);
    state.start_stream_fn = Box::new(|ctx, rate, decks, _previous, route| {
        let resolved = route
            .resolve(
                [device("usb:1"), device("usb:2")].map(|device| (device.id.clone(), device)),
                || Some(device("system")),
            )
            .ok_or_else(|| StreamStartError::recoverable("no output"))?;
        let stream =
            start_route_loss_stream(ctx, rate, decks).map_err(StreamStartError::recoverable)?;
        match resolved {
            ResolvedOutput::Selected(active) => {
                route.fell_back_to_default = false;
                route.reroute_reason = None;
                route.active = Some(active);
            }
            ResolvedOutput::Fallback(active) => {
                route.commit_fallback();
                route.active = Some(active);
            }
        }
        Ok(stream)
    });
    state
}

fn register_with_bus(state: &mut TestState, bus: EventBus) {
    let prep = ResourcePrep::builder()
        .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
        .bus(bus)
        .build();
    let id = BeatGridId::allocate().expect("test deck");
    ask(
        state,
        HostCommand::Register {
            id,
            deck: Box::new(Queue::new(QueueConfig::builder().prep(prep).build())),
        },
    )
    .expect("register on the selected route");
}

#[kithara::test]
fn a_missing_startup_device_opens_default_and_reports_the_lost_uid() {
    let mut state = device_state();
    let requested = OutputDeviceSelection::Named(OutputDeviceId::from("missing".to_owned()));
    ask(&mut state, HostCommand::SetOutputDevice(requested.clone())).expect("initial selection");
    let bus = EventBus::default();
    let mut events = bus.subscribe::<SessionEvent>();
    register_with_bus(&mut state, bus);
    let snapshot = state.root_view.output_device();
    assert_eq!(snapshot.requested, requested);
    assert!(snapshot.fell_back_to_default);
    assert_eq!(
        snapshot.active.expect("default device").id.as_ref(),
        "system"
    );
    assert!(matches!(
        events.try_recv().expect("fallback event").event,
        SessionEvent::RouteChanged {
            reason: RouteChangeReason::OldDeviceUnavailable,
            ..
        }
    ));
}

#[kithara::test]
fn live_switch_pins_uid_and_stream_loss_recovers_default_with_event() {
    let mut state = device_state();
    let bus = EventBus::default();
    let mut events = bus.subscribe::<SessionEvent>();
    register_with_bus(&mut state, bus);
    let requested = OutputDeviceSelection::Named(OutputDeviceId::from("usb:2".to_owned()));
    ask(&mut state, HostCommand::SetOutputDevice(requested.clone())).expect("live switch");
    assert_eq!(
        state
            .root_view
            .output_device()
            .active
            .expect("named device")
            .id
            .as_ref(),
        "usb:2"
    );
    assert!(matches!(
        events.try_recv().expect("switch event").event,
        SessionEvent::RouteChanged {
            reason: RouteChangeReason::Override,
            ..
        }
    ));
    render_block(&mut state, 0);
    // Losing the backend drops its stream; no offline turn runs on a stopped processor.
    state.stream = None;
    tick_session(&mut state).expect("recover disconnected output");
    let snapshot = state.root_view.output_device();
    assert_eq!(snapshot.requested, requested);
    assert!(snapshot.fell_back_to_default);
    assert_eq!(
        snapshot.active.expect("default device").id.as_ref(),
        "system"
    );
    assert!(matches!(
        events.try_recv().expect("unplug event").event,
        SessionEvent::RouteChanged {
            reason: RouteChangeReason::OldDeviceUnavailable,
            previous_route,
        } if previous_route.outputs.len() == 1 && previous_route.outputs[0].uid == "usb:2"
    ));
    render_block(&mut state, 0);
}

fn denied_device_state(denied_attempts: Arc<AtomicUsize>) -> TestState {
    let mut state = test_state(start_route_loss_stream);
    state.start_stream_fn = Box::new(move |ctx, rate, decks, _previous, route| {
        if route.requested
            == OutputDeviceSelection::Named(OutputDeviceId::from("usb:denied".to_owned()))
        {
            denied_attempts.fetch_add(1, Ordering::SeqCst);
            return Err(StreamStartError::terminal("permission denied"));
        }
        let resolved = route
            .resolve(
                [device("usb:1"), device("usb:2")].map(|device| (device.id.clone(), device)),
                || Some(device("system")),
            )
            .ok_or_else(|| StreamStartError::recoverable("no output"))?;
        let stream =
            start_route_loss_stream(ctx, rate, decks).map_err(StreamStartError::recoverable)?;
        match resolved {
            ResolvedOutput::Selected(active) => {
                route.fell_back_to_default = false;
                route.reroute_reason = None;
                route.active = Some(active);
            }
            ResolvedOutput::Fallback(active) => {
                route.commit_fallback();
                route.active = Some(active);
            }
        }
        Ok(stream)
    });
    state
}

#[kithara::test]
fn failed_live_selection_restores_working_device_publishes_rejection_and_stops_retrying() {
    let denied_attempts = Arc::new(AtomicUsize::new(0));
    let mut state = denied_device_state(Arc::clone(&denied_attempts));

    let bus = EventBus::default();
    let mut events = bus.subscribe::<SessionEvent>();
    register_with_bus(&mut state, bus);

    let working = OutputDeviceSelection::Named(OutputDeviceId::from("usb:1".to_owned()));
    ask(&mut state, HostCommand::SetOutputDevice(working.clone())).expect("switch to usb:1");
    assert!(events.try_recv().is_ok());

    let denied = OutputDeviceSelection::Named(OutputDeviceId::from("usb:denied".to_owned()));
    let err = ask(&mut state, HostCommand::SetOutputDevice(denied))
        .expect_err("terminal selection error must be surfaced");
    assert!(matches!(
        err,
        PlayError::Session(SessionError::RestartFailed { .. })
    ));

    let snapshot = state.root_view.output_device();
    assert_eq!(snapshot.requested, working);
    assert_eq!(
        snapshot
            .active
            .as_ref()
            .expect("restored working device")
            .id
            .as_ref(),
        "usb:1"
    );
    assert!(snapshot.reroute_reason.as_deref().is_some_and(|reason| {
        reason.contains("usb:denied") && reason.contains("permission denied")
    }));
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(state.stream.is_some());
    assert!(
        events.try_recv().is_err(),
        "restoring the previous route after rejection must not emit a route change"
    );

    for _ in 0..3 {
        tick_session(&mut state).expect("running restored route must not retry rejected device");
    }
    assert_eq!(denied_attempts.load(Ordering::SeqCst), 1);
    render_block(&mut state, 0);
}

#[kithara::test]
fn deferred_pending_selection_terminal_failure_restores_working_device() {
    let denied_attempts = Arc::new(AtomicUsize::new(0));
    let mut state = denied_device_state(Arc::clone(&denied_attempts));

    let bus = EventBus::default();
    let mut events = bus.subscribe::<SessionEvent>();
    register_with_bus(&mut state, bus);

    let working = OutputDeviceSelection::Named(OutputDeviceId::from("usb:1".to_owned()));
    ask(&mut state, HostCommand::SetOutputDevice(working.clone())).expect("switch to usb:1");
    assert!(events.try_recv().is_ok());
    render_block(&mut state, 0);
    tick_session(&mut state).expect("commit working route");

    // Hold the active stream so prepare_route_restart defers as Pending.
    let held_stream = state.stream.take().expect("active working stream");
    let denied = OutputDeviceSelection::Named(OutputDeviceId::from("usb:denied".to_owned()));
    ask(&mut state, HostCommand::SetOutputDevice(denied.clone()))
        .expect("deferred selection stays pending while previous processor is held");
    assert_eq!(state.output_phase, OutputPhase::Starting);
    assert!(state.stream.is_none());
    assert_eq!(state.root_view.output_device().requested, denied);
    assert_eq!(denied_attempts.load(Ordering::SeqCst), 0);

    drop(held_stream);
    let err = tick_session(&mut state).expect_err("deferred terminal failure must be surfaced");
    assert!(matches!(err, SessionError::RestartFailed { .. }));

    let snapshot = state.root_view.output_device();
    assert_eq!(snapshot.requested, working);
    assert_eq!(
        snapshot
            .active
            .as_ref()
            .expect("restored working device")
            .id
            .as_ref(),
        "usb:1"
    );
    assert!(snapshot.reroute_reason.as_deref().is_some_and(|reason| {
        reason.contains("usb:denied") && reason.contains("permission denied")
    }));
    assert_eq!(state.output_phase, OutputPhase::Running);
    assert!(state.stream.is_some());
    assert!(
        events.try_recv().is_err(),
        "restoring the previous route after deferred rejection must not emit a route change"
    );

    for _ in 0..3 {
        tick_session(&mut state).expect("running restored route must not retry rejected device");
    }
    assert_eq!(denied_attempts.load(Ordering::SeqCst), 1);
    render_block(&mut state, 0);
}

#[kithara::test]
fn subsequent_route_change_after_fallback_reports_previous_route_and_own_reason() {
    let mut state = device_state();
    let bus = EventBus::default();
    let mut events = bus.subscribe::<SessionEvent>();
    register_with_bus(&mut state, bus);

    let requested = OutputDeviceSelection::Named(OutputDeviceId::from("usb:2".to_owned()));
    ask(&mut state, HostCommand::SetOutputDevice(requested)).expect("live switch");
    assert!(matches!(
        events.try_recv().expect("switch event").event,
        SessionEvent::RouteChanged {
            reason: RouteChangeReason::Override,
            previous_route,
        } if previous_route.outputs.len() == 1 && previous_route.outputs[0].uid == "system"
    ));

    render_block(&mut state, 0);
    state.stream = None;
    tick_session(&mut state).expect("recover disconnected output");
    assert!(matches!(
        events.try_recv().expect("fallback event").event,
        SessionEvent::RouteChanged {
            reason: RouteChangeReason::OldDeviceUnavailable,
            previous_route,
        } if previous_route.outputs.len() == 1 && previous_route.outputs[0].uid == "usb:2"
    ));
    assert!(state.root_view.output_device().fell_back_to_default);

    ask(&mut state, HostCommand::Restart).expect("host restart while fallback active");
    assert!(matches!(
        events.try_recv().expect("restart event").event,
        SessionEvent::RouteChanged {
            reason: RouteChangeReason::Unknown,
            previous_route,
        } if previous_route.outputs.len() == 1 && previous_route.outputs[0].uid == "system"
    ));
}
