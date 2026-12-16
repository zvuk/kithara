use kithara_events::EventBus;
use kithara_play::{RouteChangeReason, SessionEvent};

use super::*;
use crate::{OutputDeviceId, OutputDeviceInfo, OutputDeviceSelection};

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
        route.active = route.resolve(
            [device("usb:1"), device("usb:2")].map(|device| (device.id.clone(), device)),
            || Some(device("system")),
        );
        start_route_loss_stream(ctx, rate, decks)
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
            ..
        }
    ));
    render_block(&mut state, 0);
}
