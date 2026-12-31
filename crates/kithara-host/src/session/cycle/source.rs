use super::{
    event::{Binding, EventBatch, MusicalEvent, ReleaseScope},
    runtime::CycleBlock,
};

/// A source of cycle occurrences for one output block.
pub trait EventSource {
    type Event;

    /// The fences and occurrences this source holds for `block`.
    fn events<'a>(&'a self, block: &'a CycleBlock<'_>) -> EventBatch<'a, Self::Event>;
}

/// A bound destination of cycle occurrences.
pub trait EventSink<E> {
    /// Consumes one block of occurrences. The fences in the batch retire
    /// sustained notes before its occurrences apply.
    fn handle_batch(&mut self, batch: EventBatch<'_, E>);

    /// Retires the sustained notes of the named revisions outside a batch.
    fn release_revisions(&mut self, releases: &[ReleaseScope]);
}

/// One binding of one cycle, read from the view the transport published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BeatCycle {
    binding: Binding,
}

impl BeatCycle {
    #[must_use]
    pub const fn new(binding: Binding) -> Self {
        Self { binding }
    }

    #[must_use]
    pub const fn binding(self) -> Binding {
        self.binding
    }
}

impl EventSource for BeatCycle {
    type Event = MusicalEvent;

    fn events<'a>(&'a self, block: &'a CycleBlock<'_>) -> EventBatch<'a, MusicalEvent> {
        block.batch(self.binding)
    }
}
