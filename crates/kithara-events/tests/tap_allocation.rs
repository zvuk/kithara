#![cfg(not(target_arch = "wasm32"))]

use std::{cell::Cell, fmt};

use kithara_events::{BufferedEventTap, DeferredBus, Event, EventBus};
use kithara_platform::sync::Arc;
use kithara_test_utils::{kithara, memory};

#[global_allocator]
static ALLOCATOR: memory::Counting = memory::Counting;

thread_local! {
    static FORMATS: Cell<usize> = const { Cell::new(0) };
}

#[derive(Clone, Event)]
struct Probe;

impl fmt::Debug for Probe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        FORMATS.with(|count| count.set(count.get() + 1));
        f.write_str("Probe")
    }
}

#[kithara::test]
fn disabled_tap_and_deferred_enqueue_skip_formatting_and_allocation() {
    let bus = EventBus::new(4);
    let child = bus.scoped();
    let mut typed = bus.subscribe::<Probe>();
    let tap = Arc::new(BufferedEventTap::new(1));
    let deferred = DeferredBus::<Probe>::new(EventBus::with_tap(4, tap.clone()), 1);
    let idle = EventBus::default();
    FORMATS.with(|count| count.set(0));

    let ((), heap) = memory::measure(|| {
        idle.publish(Probe);
        child.publish(Probe);
        deferred.enqueue(Probe);
    });

    assert_eq!(heap.peak, 0);
    assert_eq!(FORMATS.with(Cell::get), 0);
    assert!(typed.try_recv().is_ok());
    assert!(tap.try_recv().is_none());
    let ((), captured) = memory::measure(|| deferred.flush());
    assert!(captured.peak > 0);
    assert_eq!(FORMATS.with(Cell::get), 1);
    assert_eq!(tap.try_recv().expect("flushed probe").payload, "Probe");
}
