use std::io::{Write, stdout};

use kithara_events::EventBus;
use kithara_host::{
    Binding, CycleEdit, CycleEvent, CycleReject, CycleRequest, CycleSnapshot, Host, HostConfig,
    MusicalEvent, TimedEvent,
};
use kithara_test_utils::bufpool::pools;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let host = Host::new(HostConfig::offline(pools()).build())?;
    let bus = EventBus::default();
    let mut replies = bus.subscribe::<CycleEvent>();
    let install = |period, controller| -> Result<_, CycleReject> {
        let tick = MusicalEvent::ControlChange {
            controller,
            value: 127,
        };
        let edit = CycleEdit::Install {
            snapshot: CycleSnapshot::compile(period, &[TimedEvent::new(0.0, tick)])?,
            bindings: vec![Binding::default()],
            origin: 0.0,
            grid: Some(12.0),
        };
        Ok(CycleRequest::new(edit, EventBus::clone(&bus)))
    };
    host.post_cycle(install(3.0, 1)?)?;
    host.submit_cycle(install(4.0, 2)?)?;
    for _ in 0..2 {
        writeln!(stdout(), "{:?}", replies.try_recv()?.event)?;
    }
    Ok(())
}
