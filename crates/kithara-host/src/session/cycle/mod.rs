//! Periodic musical event snapshots projected on the applied session beat
//! grid by the session transport.

pub(crate) mod capacity;
pub(crate) mod command;
pub(crate) mod control;
pub(crate) mod deliver;
pub(crate) mod event;
pub(crate) mod frontier;
pub(crate) mod launch;
pub(crate) mod observation;
pub(crate) mod project;
pub(crate) mod runtime;
pub(crate) mod snapshot;
#[cfg(test)]
mod tests;

pub use capacity::CycleLimits;
pub use control::{CycleEdit, CycleRequest};
pub use event::{
    Binding, CycleEvent, CycleFault, CycleId, CycleReject, CycleRevision, CycleState, CycleSummary,
    DestinationId, EventBatch, MusicalEvent, NoteId, OccurrenceId, PreparedEvent, ReleaseScope,
    ScheduledEvent, TimedEvent,
};
pub use launch::{ResolvedLaunch, resolve_launch};
pub(crate) use observation::CycleObservation;
pub use runtime::CycleBlock;
pub(crate) use runtime::CycleRuntime;
pub use snapshot::CycleSnapshot;
pub(crate) mod source;

pub use source::{BeatCycle, EventSink, EventSource};

pub(crate) mod consts {
    pub(crate) const MAX_BLOCK_FALLBACK: u32 = 1024;
    pub(crate) const MAX_CYCLES: usize = 8;
    pub(crate) const MAX_EVENTS: usize = 128;
    pub(crate) const MAX_BINDINGS: usize = 4;
    pub(crate) const MAX_DESTINATIONS: usize = 8;
    pub(crate) const MAX_LEAD_FRAMES: u32 = 2048;
    pub(crate) const DESTINATION_EVENTS: usize = 512;
    pub(crate) const DESTINATION_RELEASES: usize = 32;
    pub(crate) const OUTSTANDING_EVENTS: usize = 512;
    pub(crate) const MIN_PERIOD_BEATS: f64 = 1.0 / 32.0;
}
