use super::{
    event::{Binding, EventBatch, MusicalEvent, ReleaseScope},
    runtime::CycleBlock,
};

/// A source of cycle occurrences for one output block.
pub trait EventSource {
    type Event;

    fn events<'block>(&self, block: &CycleBlock<'block>) -> EventBatch<'block, Self::Event>;
}

/// A bound destination of cycle occurrences.
pub trait EventSink<E> {
    fn handle_batch(&mut self, batch: EventBatch<'_, E>);

    fn release_revisions(&mut self, releases: &[ReleaseScope]);
}

/// One binding of one cycle, read from the view the transport published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BeatCycle {
    binding: Binding,
}

impl BeatCycle {
    #[must_use]
    pub const fn new(binding: Binding) -> Self {
        Self { binding }
    }
}

impl EventSource for BeatCycle {
    type Event = MusicalEvent;

    fn events<'block>(&self, block: &CycleBlock<'block>) -> EventBatch<'block, MusicalEvent> {
        block.batch(self.binding)
    }
}
