use std::ops::Range;

use firewheel::node::{ProcInfo, ProcStore};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::SessionAnchor;
use triple_buffer::Input;

use super::{
    command::{EditHeader, Operation},
    event::{
        Binding, CycleFault, CycleId, CycleRevision, DestinationId, EventBatch, MusicalEvent,
        Pairing, PreparedEvent, ReleaseScope, ScheduledEvent,
    },
    frontier::Frontier,
    observation::CycleObservation,
};
use crate::{
    consts::{
        CYCLE_DESTINATION_EVENTS, CYCLE_DESTINATION_RELEASES, CYCLE_MAX_BINDINGS, CYCLE_MAX_CYCLES,
        CYCLE_MAX_DESTINATIONS, CYCLE_MAX_EVENTS, CYCLE_OUTSTANDING_EVENTS,
    },
    session::transport::TransportState,
};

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
            .output(binding)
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
    pub(super) bindings: Vec<Binding>,
    pub(super) revision: CycleRevision,
    pub(super) lead: u32,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Readiness {
    None,
    Later,
    Ready(SessionFrame),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Occurrence {
    pub(super) target: SessionFrame,
    pub(super) cycle: CycleId,
    pub(super) revision: CycleRevision,
    pub(super) iteration: u64,
    pub(super) ordinal: u16,
    pub(super) event: MusicalEvent,
    pub(super) pairing: Pairing,
    pub(super) destinations: [DestinationId; CYCLE_MAX_BINDINGS],
    pub(super) leads: [u32; CYCLE_MAX_BINDINGS],
    pub(super) bindings: u8,
    pub(super) delivered: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Fence {
    pub(super) scope: ReleaseScope,
    pub(super) bindings: [Binding; CYCLE_MAX_BINDINGS],
    pub(super) count: u8,
    pub(super) delivered: u8,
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
    pub(super) destination: Option<DestinationId>,
    pub(super) lead: u32,
    pub(super) generation: u32,
    pub(super) scheduled: Vec<ScheduledEvent>,
    pub(super) releases: Vec<ReleaseScope>,
}

pub(crate) struct CycleRuntime {
    pub(super) slots: Box<[Slot]>,
    pub(super) outputs: Box<[Output]>,
    pub(super) fences: Vec<Fence>,
    pub(super) plans: Box<[Vec<(usize, usize)>]>,
    pub(super) laws: Vec<(SessionFrame, SessionAnchor)>,
    pub(super) frontier: Frontier,
    pub(super) observation: Option<Input<CycleObservation>>,
    pub(crate) cutoff: Option<triple_buffer::Output<u32>>,
    pub(super) block: Option<(SessionEpoch, Range<SessionFrame>)>,
    pub(super) registrations: u32,
    pub(super) max_lead: u32,
    pub(super) active: usize,
    pub(super) published: bool,
}

impl Bank {
    const fn spare() -> Self {
        Self {
            events: Vec::new(),
            bindings: Vec::new(),
            revision: CycleRevision::first(),
            lead: 0,
        }
    }

    fn clear(&mut self) {
        self.events.clear();
        self.bindings.clear();
        self.revision = CycleRevision::first();
        self.lead = 0;
    }
}

impl Slot {
    const fn empty() -> Self {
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
            banks: [Bank::spare(), Bank::spare()],
            active: 0,
            sequence: None,
            next: None,
            outstanding: Vec::new(),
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
        self.verify = false;
        self.frame = SessionFrame::new(0);
        self.active = 0;
        self.sequence = None;
        self.next = None;
        self.outstanding.clear();
        self.faults = 0;
        self.last_fault = None;
        for bank in &mut self.banks {
            bank.clear();
        }
    }

    pub(super) fn fence(&self, frame: SessionFrame, immediate: bool) -> Fence {
        let bank = &self.banks[self.active];
        let mut bindings = [Binding::default(); CYCLE_MAX_BINDINGS];
        for (slot, binding) in bindings.iter_mut().zip(&bank.bindings) {
            *slot = *binding;
        }
        Fence {
            scope: ReleaseScope {
                cycle: self.id,
                revision: bank.revision,
                generation: 0,
                epoch: self.epoch,
                frame,
            },
            bindings,
            count: u8::try_from(bank.bindings.len()).unwrap_or(u8::MAX),
            delivered: 0,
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

impl Occurrence {
    pub(super) fn readiness(&self, destination: DestinationId, end: SessionFrame) -> Readiness {
        let mut readiness = Readiness::None;
        for index in 0..usize::from(self.bindings) {
            if self.destinations[index] != destination || (self.delivered >> index) & 1 == 1 {
                continue;
            }
            let dispatch = self.target
                - FrameCount::new(usize::try_from(self.leads[index]).unwrap_or(usize::MAX));
            if dispatch < end {
                return Readiness::Ready(dispatch);
            }
            readiness = Readiness::Later;
        }
        readiness
    }

    pub(super) fn claim(
        &mut self,
        destination: DestinationId,
        end: SessionFrame,
    ) -> Option<SessionFrame> {
        let Readiness::Ready(dispatch) = self.readiness(destination, end) else {
            return None;
        };
        let free = (0..usize::from(self.bindings)).find(|&index| {
            self.destinations[index] == destination && (self.delivered >> index) & 1 == 0
        });
        if let Some(index) = free {
            self.delivered |= 1 << index;
        }
        Some(dispatch)
    }
}

impl CycleRuntime {
    pub(crate) fn new(observation: Option<Input<CycleObservation>>, root_capacity: usize) -> Self {
        let slots: Vec<Slot> = (0..CYCLE_MAX_CYCLES)
            .map(|_| {
                let mut slot = Slot::empty();
                for bank in &mut slot.banks {
                    bank.events = Vec::with_capacity(CYCLE_MAX_EVENTS);
                    bank.bindings = Vec::with_capacity(CYCLE_MAX_BINDINGS);
                }
                slot.outstanding = Vec::with_capacity(CYCLE_OUTSTANDING_EVENTS);
                slot
            })
            .collect();
        let outputs: Vec<Output> = (0..CYCLE_MAX_DESTINATIONS)
            .map(|_| Output {
                destination: None,
                lead: 0,
                generation: 0,
                scheduled: Vec::with_capacity(CYCLE_DESTINATION_EVENTS),
                releases: Vec::with_capacity(CYCLE_DESTINATION_RELEASES),
            })
            .collect();
        let plans: Vec<Vec<(usize, usize)>> = (0..CYCLE_MAX_DESTINATIONS)
            .map(|_| Vec::with_capacity(CYCLE_DESTINATION_EVENTS))
            .collect();
        Self {
            slots: slots.into_boxed_slice(),
            outputs: outputs.into_boxed_slice(),
            fences: Vec::with_capacity(4 * CYCLE_MAX_CYCLES),
            plans: plans.into_boxed_slice(),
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

    fn output(&self, binding: Binding) -> Option<&Output> {
        self.outputs.iter().find(|output| {
            output.destination == Some(binding.destination) && output.lead == binding.lead
        })
    }
}
