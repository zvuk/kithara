use kithara_command::Seq;
use kithara_events::Event;
use kithara_signal::{SessionEpoch, SessionFrame};

/// Identity of one cycle inside its Host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CycleId {
    value: u64,
}

impl CycleId {
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self { value }
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.value
    }
}

/// Revision of one cycle snapshot. The first snapshot of a cycle is `1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CycleRevision {
    value: u32,
}

impl CycleRevision {
    #[must_use]
    pub const fn first() -> Self {
        Self { value: 1 }
    }

    /// # Errors
    /// Returns [`CycleReject::Overflow`] when the revision space is exhausted.
    pub const fn checked_next(self) -> Result<Self, CycleReject> {
        match self.value.checked_add(1) {
            Some(value) => Ok(Self { value }),
            None => Err(CycleReject::Overflow),
        }
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.value
    }
}

/// Identity of a bound destination, as the registering adapter names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DestinationId {
    value: u16,
}

impl DestinationId {
    #[must_use]
    pub const fn new(value: u16) -> Self {
        Self { value }
    }

    #[must_use]
    pub const fn get(self) -> u16 {
        self.value
    }
}

/// Pairing key of one sustained note inside a snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NoteId {
    value: u16,
}

impl NoteId {
    #[must_use]
    pub const fn new(value: u16) -> Self {
        Self { value }
    }

    #[must_use]
    pub const fn get(self) -> u16 {
        self.value
    }
}

/// Where a cycle delivers its occurrences, and how early it dispatches them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Binding {
    pub destination: DestinationId,
    pub lead: u32,
}

impl Binding {
    pub(crate) const EMPTY: Self = Self {
        destination: DestinationId::new(0),
        lead: 0,
    };
}

/// A canonical musical event, MIDI-like and destination neutral.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MusicalEvent {
    NoteOn { note: u8, velocity: u8, id: NoteId },
    NoteOff { id: NoteId },
    ControlChange { controller: u8, value: u8 },
}

/// One caller input: an event at a beat offset inside the period.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimedEvent {
    pub offset: f64,
    pub event: MusicalEvent,
}

/// One compiled event of a snapshot, ordered by offset inside the period.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PreparedEvent {
    pub(crate) offset: f64,
    pub(crate) event: MusicalEvent,
    pub(crate) wraps: bool,
}

impl PreparedEvent {
    #[must_use]
    pub const fn offset(self) -> f64 {
        self.offset
    }

    #[must_use]
    pub const fn event(self) -> MusicalEvent {
        self.event
    }

    /// Whether a note-off of this event ends the note of the previous iteration.
    #[must_use]
    pub const fn wraps(self) -> bool {
        self.wraps
    }

    /// The iteration whose note a note-off of iteration `iteration` ends.
    /// `None` when that iteration precedes the launch.
    #[must_use]
    pub const fn attack_iteration(self, iteration: u64) -> Option<u64> {
        if self.wraps {
            iteration.checked_sub(1)
        } else {
            Some(iteration)
        }
    }
}

/// Identity of one projected occurrence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OccurrenceId {
    pub cycle: CycleId,
    pub revision: CycleRevision,
    pub iteration: u64,
    pub ordinal: u16,
    pub generation: u32,
}

/// One occurrence on its way to one destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScheduledEvent<E = MusicalEvent> {
    pub id: OccurrenceId,
    pub epoch: SessionEpoch,
    pub target_frame: SessionFrame,
    pub dispatch_frame: SessionFrame,
    pub event: E,
}

/// A fence that retires one revision of one cycle at a bound destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleaseScope {
    pub cycle: CycleId,
    pub revision: CycleRevision,
    pub generation: u32,
    pub epoch: SessionEpoch,
    pub frame: SessionFrame,
}

/// Borrowed occurrences of one block for one destination.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EventBatch<'a, E = MusicalEvent> {
    /// Fences that retire sustained notes before the scheduled occurrences.
    pub releases: &'a [ReleaseScope],
    /// Occurrences in dispatch order; same-frame groups of one cycle stay contiguous.
    pub scheduled: &'a [ScheduledEvent<E>],
}

impl<E> Default for EventBatch<'_, E> {
    fn default() -> Self {
        Self {
            releases: &[],
            scheduled: &[],
        }
    }
}

/// Lifecycle state of a cycle as the transport reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CycleState {
    Launching,
    Running,
    Paused,
    Faulted,
}

/// One cycle as the transport observed it at the end of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CycleSummary {
    pub cycle: CycleId,
    pub generation: u32,
    pub state: CycleState,
    pub revision: CycleRevision,
    pub pending: Option<CycleRevision>,
    pub epoch: SessionEpoch,
    /// Session beat of the next occurrence the transport projects.
    pub phase: f64,
    /// Frame the active revision applies from.
    pub frame: SessionFrame,
    pub faults: u32,
    pub last_fault: Option<CycleFault>,
}

impl CycleSummary {
    pub(crate) const EMPTY: Self = Self {
        cycle: CycleId::new(0),
        generation: 0,
        state: CycleState::Faulted,
        revision: CycleRevision::first(),
        pending: None,
        epoch: SessionEpoch::new(0),
        phase: 0.0,
        frame: SessionFrame::new(0),
        faults: 0,
        last_fault: None,
    };
}

/// Why the owner refused a cycle request before the transport saw it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CycleReject {
    #[error("the snapshot has no event and no period")]
    Empty,
    #[error("a snapshot value is not finite")]
    NonFinite,
    #[error("the period is not a positive number of beats")]
    Period,
    #[error("the period is shorter than the declared minimum")]
    PeriodTooShort,
    #[error("an event offset lies outside the period")]
    Offset,
    #[error("the events are not ordered by offset")]
    Unordered,
    #[error("an event value is outside its range")]
    Payload,
    #[error("note {0:?} has no note-on")]
    Unpaired(NoteId),
    #[error("note {0:?} has two note-ons")]
    Duplicate(NoteId),
    #[error("the snapshot holds more events than the declared bound")]
    Events,
    #[error("the cycle has no binding")]
    Unbound,
    #[error("destination {0:?} is bound twice")]
    DuplicateDestination(DestinationId),
    #[error("the cycle holds more bindings than the declared bound")]
    Bindings,
    #[error("the lead of destination {0:?} exceeds the committed horizon")]
    Lead(DestinationId),
    #[error("the projection is stale for this launch")]
    StaleProjection,
    #[error("the owner has no session clock yet")]
    Untimed,
    #[error("the launch lies outside the admissible window")]
    Window,
    #[error("the grid is not a positive number of beats")]
    Grid,
    #[error("the cycle is unknown or belongs to another owner")]
    Unknown,
    #[error("the revision is not the active one")]
    StaleRevision,
    #[error("the cycle belongs to another session axis")]
    StaleEpoch,
    #[error("the cycle already has a pending edit")]
    Busy,
    #[error("a paused cycle takes no snapshot edit")]
    Paused,
    #[error("a replacement must keep the period")]
    PeriodChanged,
    #[error("the cycle state does not take this edit")]
    State,
    #[error("{resource} needs {required} records and {available} are free")]
    Capacity {
        resource: &'static str,
        required: u32,
        available: u32,
    },
    #[error("the session rate does not match the stream")]
    RateChanged,
    #[error("the edit dispatches before the owner can deliver it")]
    Late,
    #[error("arithmetic left the proven domain")]
    Overflow,
    #[error("the transport did not apply the edit")]
    Refused,
    #[error("the publication of the edit aborted")]
    Aborted,
    #[error("the owner stopped before the edit applied")]
    Unanswered,
}

/// Why the transport stopped projecting a cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CycleFault {
    #[error("{}", Self::Capacity.message())]
    Capacity,
    #[error("{}", Self::SealedTempo.message())]
    SealedTempo,
    #[error("{}", Self::Timing.message())]
    Timing,
    #[error("{}", Self::AxisRestarted.message())]
    AxisRestarted,
    #[error("{}", Self::RateChanged.message())]
    RateChanged,
}

impl CycleFault {
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Capacity => "a cycle exceeded its proven per-block output bound",
            Self::SealedTempo => "a tempo step landed inside a sealed lookahead horizon",
            Self::Timing => "a cycle lost a representable beat or frame",
            Self::AxisRestarted => "the session axis restarted under a cycle",
            Self::RateChanged => "the session sample rate changed under a cycle",
        }
    }
}

/// Facts the owner reports about cycles on the bus of their request.
#[derive(Clone, Debug, Event, PartialEq)]
#[non_exhaustive]
pub enum CycleEvent {
    /// The owner accepted a request. `seq` is `None` while a launch waits
    /// for a session clock.
    Admitted { cycle: CycleId, seq: Option<Seq> },
    /// The owner refused a request before the transport saw it.
    Refused { reason: CycleReject },
    /// The transport settled one accepted edit: with the first frame the
    /// edit owns, or with the typed rejection.
    Settled {
        cycle: CycleId,
        revision: CycleRevision,
        outcome: Result<SessionFrame, CycleReject>,
    },
    /// The transport stopped a cycle. The cycle needs a fresh launch.
    Faulted {
        cycle: CycleId,
        revision: CycleRevision,
        fault: CycleFault,
    },
    /// The state, the revision, the pending edit or the fault count of a
    /// cycle changed on the transport.
    Observed { summary: CycleSummary },
}
