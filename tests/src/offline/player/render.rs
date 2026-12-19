use kithara::{
    events::EventReceiver,
    host::HostCore,
    platform::sync::{Arc, Mutex},
    queue::QueueControl,
};
use kithara::render::bridge::DeckSnapshot;

use super::{super::host::HostState, facade::drain_events};
use crate::{bufpool_ext::TestPools, event::TestEvent};

/// A player render sequence borrowed from the current Host-owner operation.
#[non_exhaustive]
pub struct OfflinePlayerRender<'a> {
    host: &'a mut HostState<TestPools, HostCore<TestPools>>,
    control: QueueControl<TestPools>,
    snapshot: Arc<Mutex<DeckSnapshot>>,
    events: Arc<Mutex<EventReceiver<TestEvent>>>,
}

impl<'a> OfflinePlayerRender<'a> {
    pub(super) fn new(
        host: &'a mut HostState<TestPools, HostCore<TestPools>>,
        control: QueueControl<TestPools>,
        snapshot: Arc<Mutex<DeckSnapshot>>,
        events: Arc<Mutex<EventReceiver<TestEvent>>>,
    ) -> Self {
        Self {
            host,
            control,
            snapshot,
            events,
        }
    }

    /// The actual mixer observation after the last completed callback.
    pub fn deck_snapshot(&self) -> DeckSnapshot {
        self.snapshot.lock().clone()
    }

    /// Drain the same event cursor used by the async facade.
    pub fn drain_events(&self) -> Vec<TestEvent> {
        drain_events(&self.events)
    }

    /// Independent finite-render cursor after the last callback.
    pub fn position(&self) -> u64 {
        self.host.position()
    }

    /// Render one unchanged callback and publish its queue observations.
    pub fn render(&mut self, frames: usize) -> Vec<f32> {
        let output = self.host.render(frames);
        assert!(
            !self.control.is_closed(),
            "the offline harness queue is closed; command a resident queue"
        );
        self.control
            .tick()
            .unwrap_or_else(|error| panic!("tick offline queue: {error}"));
        output
    }
}
