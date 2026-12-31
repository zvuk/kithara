use std::ops::Range;

use firewheel::node::{ProcInfo, ProcStore};
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_sync::SessionAnchor;
use triple_buffer::Input;

use super::{
    command::{Cutoff, EditHeader, Operation},
    event::{
        Binding, CycleFault, CycleId, CycleRevision, EventBatch, MusicalEvent, Pairing,
        PreparedEvent, ReleaseScope, ScheduledEvent,
    },
    frontier::Frontier,
    observation::CycleObservation,
};
use crate::{
    consts::{
        CYCLE_DESTINATION_EVENTS, CYCLE_DESTINATION_RELEASES, CYCLE_MAX_CYCLES,
        CYCLE_MAX_DESTINATIONS, CYCLE_MAX_EVENTS, CYCLE_OUTSTANDING_EVENTS,
    },
    session::transport::TransportState,
};

const _: () = assert!(CYCLE_MAX_DESTINATIONS <= u8::BITS as usize);

/// The view of one output block that the transport published for cycles.
#[non_exhaustive]
pub struct CycleBlock<'block> {
    runtime: &'block CycleRuntime,
}

/// The published cycle view of the block that `info` describes, or `None`
/// when the transport published no cycle view for that block.
#[must_use]
pub fn open_cycle_block<'block>(
    store: &'block ProcStore,
    info: &ProcInfo,
) -> Option<CycleBlock<'block>> {
    let runtime = store.try_get::<TransportState>()?.cycles();
    let (_, frames) = runtime.block.as_ref()?;
    let end = info
        .clock_samples
        .0
        .checked_add(i64::try_from(info.frames).ok()?)?;
    ((i64::from(frames.start), i64::from(frames.end)) == (info.clock_samples.0, end))
        .then_some(CycleBlock { runtime })
}

impl<'block> CycleBlock<'block> {
    /// The fences and occurrences of one binding in this block. A binding
    /// that names no destination yields an empty batch.
    #[must_use]
    pub fn batch(&self, binding: Binding) -> EventBatch<'block, MusicalEvent> {
        self.runtime
            .outputs
            .iter()
            .find(|output| output.binding == Some(binding))
            .map_or_else(EventBatch::empty, |output| EventBatch {
                releases: &output.releases,
                scheduled: &output.scheduled,
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SlotState {
    Empty,
    Launching,
    Running,
    Paused,
    Clearing,
    Faulted,
}

#[derive(Debug)]
pub(super) struct Bank {
    pub(super) events: Vec<PreparedEvent>,
    pub(super) revision: CycleRevision,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sequence {
    pub(super) bank: usize,
    pub(super) iteration: u32,
    pub(super) index: usize,
    pub(super) frame: SessionFrame,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Staged {
    pub(super) operation: Operation,
    pub(super) bank: usize,
    pub(super) target: SessionFrame,
    pub(super) revision: CycleRevision,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Occurrence {
    pub(super) target: SessionFrame,
    pub(super) revision: CycleRevision,
    pub(super) iteration: u64,
    pub(super) ordinal: u16,
    pub(super) event: MusicalEvent,
    pub(super) pairing: Pairing,
    pub(super) pending: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Fence {
    pub(super) scope: ReleaseScope,
    pub(super) pending: u8,
    pub(super) immediate: bool,
}

#[derive(Debug)]
pub(super) struct Slot {
    pub(super) state: SlotState,
    pub(super) id: CycleId,
    pub(super) generation: u32,
    pub(super) epoch: SessionEpoch,
    pub(super) order: u32,
    pub(super) verify: bool,
    pub(super) period: f64,
    pub(super) origin: f64,
    pub(super) frame: SessionFrame,
    pub(super) outputs: u8,
    pub(super) lead: u32,
    pub(super) banks: [Bank; 2],
    pub(super) active: usize,
    pub(super) sequence: Option<Sequence>,
    pub(super) next: Option<Staged>,
    pub(super) outstanding: Vec<Occurrence>,
    pub(super) faults: u32,
    pub(super) last_fault: Option<CycleFault>,
}

#[derive(Debug, Default)]
pub(super) struct Output {
    pub(super) binding: Option<Binding>,
    pub(super) plan: Vec<(usize, usize)>,
    pub(super) generation: u32,
    pub(super) scheduled: Vec<ScheduledEvent>,
    pub(super) releases: Vec<ReleaseScope>,
}

pub(crate) struct CycleRuntime {
    pub(super) slots: Box<[Slot]>,
    pub(super) outputs: Box<[Output]>,
    pub(super) fences: Vec<Fence>,
    pub(super) laws: Vec<(SessionFrame, SessionAnchor)>,
    pub(super) frontier: Frontier,
    pub(super) observation: Option<Input<CycleObservation>>,
    pub(crate) cutoff: Option<triple_buffer::Output<Cutoff>>,
    pub(super) block: Option<(SessionEpoch, Range<SessionFrame>)>,
    pub(super) registrations: u32,
    pub(super) max_lead: u32,
    pub(super) active: usize,
    pub(super) published: bool,
}

impl Slot {
    fn empty() -> Self {
        Self {
            state: SlotState::Empty,
            id: CycleId::new(0),
            generation: 0,
            epoch: SessionEpoch::new(0),
            order: 0,
            verify: false,
            period: 0.0,
            origin: 0.0,
            frame: SessionFrame::new(0),
            outputs: 0,
            lead: 0,
            banks: std::array::from_fn(|_| Bank {
                events: Vec::with_capacity(CYCLE_MAX_EVENTS),
                revision: CycleRevision::first(),
            }),
            active: 0,
            sequence: None,
            next: None,
            outstanding: Vec::with_capacity(CYCLE_OUTSTANDING_EVENTS),
            faults: 0,
            last_fault: None,
        }
    }

    pub(super) fn live(&self) -> bool {
        matches!(self.state, SlotState::Launching | SlotState::Running)
    }

    pub(super) fn taken(&self) -> bool {
        self.state != SlotState::Empty
    }

    pub(super) fn matches(&self, header: EditHeader) -> bool {
        self.id == header.cycle
            && self.generation == header.generation
            && self.epoch == header.epoch
    }

    pub(super) fn recycle(&mut self) {
        self.state = SlotState::Empty;
        self.outputs = 0;
        self.lead = 0;
        self.verify = false;
        self.frame = SessionFrame::new(0);
        self.active = 0;
        self.sequence = None;
        self.next = None;
        self.outstanding.clear();
        self.faults = 0;
        self.last_fault = None;
        for bank in &mut self.banks {
            bank.events.clear();
        }
    }

    pub(super) fn fence(&self, frame: SessionFrame, immediate: bool) -> Fence {
        Fence {
            scope: ReleaseScope {
                cycle: self.id,
                revision: self.banks[self.active].revision,
                generation: 0,
                epoch: self.epoch,
                frame,
            },
            pending: self.outputs,
            immediate,
        }
    }

    pub(super) fn phase(&self) -> f64 {
        self.sequence.map_or(0.0, |sequence| {
            f64::from(sequence.iteration) * self.period
                + self.banks[sequence.bank].events[sequence.index].offset()
        })
    }
}

impl CycleRuntime {
    pub(crate) fn new(observation: Option<Input<CycleObservation>>, root_capacity: usize) -> Self {
        let outputs = (0..CYCLE_MAX_DESTINATIONS)
            .map(|_| Output {
                plan: Vec::with_capacity(CYCLE_DESTINATION_EVENTS),
                scheduled: Vec::with_capacity(CYCLE_DESTINATION_EVENTS),
                releases: Vec::with_capacity(CYCLE_DESTINATION_RELEASES),
                ..Output::default()
            })
            .collect();
        Self {
            slots: (0..CYCLE_MAX_CYCLES).map(|_| Slot::empty()).collect(),
            outputs,
            fences: Vec::with_capacity(CYCLE_DESTINATION_RELEASES),
            laws: Vec::with_capacity(2 * root_capacity.saturating_add(2)),
            frontier: Frontier::new(root_capacity),
            observation,
            cutoff: None,
            block: None,
            registrations: 0,
            max_lead: 0,
            active: 0,
            published: false,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.published
            && self.slots.iter().all(|slot| slot.state == SlotState::Empty)
            && self.fences.is_empty()
    }

    pub(crate) fn quiescent(&self) -> bool {
        self.active == 0 && self.fences.is_empty()
    }
}
