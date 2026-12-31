use std::ops::Range;

use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::SessionAnchor;
use triple_buffer::Input;

use super::{
    command::Operation,
    consts::{
        DESTINATION_EVENTS, DESTINATION_RELEASES, MAX_BINDINGS, MAX_CYCLES, MAX_DESTINATIONS,
        MAX_EVENTS, OUTSTANDING_EVENTS,
    },
    event::{
        Binding, CycleFault, CycleId, CycleRevision, DestinationId, EventBatch, MusicalEvent,
        OccurrenceId, PreparedEvent, ReleaseScope, ScheduledEvent,
    },
    frontier::Frontier,
    observation::CycleObservation,
};

/// The view of one output block that the transport published for cycles.
pub struct CycleBlock<'a> {
    runtime: &'a CycleRuntime,
    epoch: SessionEpoch,
    frames: Range<SessionFrame>,
}

impl<'a> CycleBlock<'a> {
    /// The session frames of the block.
    #[must_use]
    pub fn frames(&self) -> Range<SessionFrame> {
        self.frames.clone()
    }

    /// The session axis of the block.
    #[must_use]
    pub const fn epoch(&self) -> SessionEpoch {
        self.epoch
    }

    /// The fences and occurrences of one binding in this block.
    #[must_use]
    pub fn batch(&self, binding: Binding) -> EventBatch<'a, MusicalEvent> {
        let runtime: &'a CycleRuntime = self.runtime;
        let Some(output) = runtime.output(binding.destination) else {
            return EventBatch::default();
        };
        EventBatch {
            releases: &output.releases,
            scheduled: &output.scheduled,
        }
    }
}

/// The lifecycle of one slot on the audio thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SlotState {
    Empty,
    Launching,
    Running,
    Paused,
    Clearing,
    Faulted,
}

/// One snapshot bank of a slot. A slot holds two: the active one and the one
/// an edit stages into.
#[derive(Debug)]
pub(super) struct Bank {
    pub(super) events: Vec<PreparedEvent>,
    pub(super) bindings: Vec<Binding>,
    pub(super) revision: CycleRevision,
    pub(super) lead: u32,
}

/// The cursor of one bank: the next occurrence it projects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Sequence {
    pub(super) bank: usize,
    pub(super) iteration: u64,
    pub(super) index: usize,
    pub(super) frame: SessionFrame,
}

/// The edit a slot holds until its target frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Staged {
    pub(super) operation: Operation,
    pub(super) bank: usize,
    pub(super) target: SessionFrame,
}

/// What an occurrence still holds for one destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Readiness {
    None,
    Later,
    Ready(SessionFrame),
}

/// One projected occurrence that waits for the dispatch frame of each binding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Occurrence {
    pub(super) target: SessionFrame,
    pub(super) id: OccurrenceId,
    pub(super) event: MusicalEvent,
    pub(super) destinations: [DestinationId; MAX_BINDINGS],
    pub(super) leads: [u32; MAX_BINDINGS],
    pub(super) bindings: u8,
    pub(super) delivered: u8,
}

/// One revision fence on its way to each bound destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Fence {
    pub(super) scope: ReleaseScope,
    pub(super) bindings: [Binding; MAX_BINDINGS],
    pub(super) count: u8,
    pub(super) delivered: u8,
}

/// One cycle on the audio thread.
#[derive(Debug)]
pub(super) struct Slot {
    pub(super) state: SlotState,
    pub(super) id: CycleId,
    pub(super) generation: u32,
    pub(super) epoch: SessionEpoch,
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

/// The occurrences of one destination in the block.
#[derive(Debug, Default)]
pub(super) struct Output {
    pub(super) destination: Option<DestinationId>,
    pub(super) scheduled: Vec<ScheduledEvent>,
    pub(super) releases: Vec<ReleaseScope>,
}

/// The cycles the session transport owns on the audio thread: their staged
/// snapshots, cursors, fences and the occurrences of the block.
pub(crate) struct CycleRuntime {
    pub(super) slots: Box<[Slot]>,
    pub(super) outputs: Box<[Output]>,
    pub(super) fences: Vec<Fence>,
    pub(super) plan: Vec<(usize, usize)>,
    pub(super) laws: Vec<(SessionFrame, SessionAnchor)>,
    pub(super) frontier: Frontier,
    pub(super) observation: Option<Input<CycleObservation>>,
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
}

impl Slot {
    const fn empty() -> Self {
        Self {
            state: SlotState::Empty,
            id: CycleId::new(0),
            generation: 0,
            epoch: SessionEpoch::new(0),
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

    /// The fence that retires the active revision of the slot at `frame`.
    pub(super) fn fence(&self, frame: SessionFrame) -> Fence {
        let bank = &self.banks[self.active];
        let mut bindings = [Binding::EMPTY; MAX_BINDINGS];
        for (slot, binding) in bindings.iter_mut().zip(&bank.bindings) {
            *slot = *binding;
        }
        Fence {
            scope: ReleaseScope {
                cycle: self.id,
                revision: bank.revision,
                generation: self.generation,
                epoch: self.epoch,
                frame,
            },
            bindings,
            count: bank.bindings.len() as u8,
            delivered: 0,
        }
    }

    /// The beats from the cycle origin to the next occurrence it projects.
    pub(super) fn phase(&self) -> f64 {
        self.sequence.map_or(self.period, |sequence| {
            sequence.iteration as f64 * self.period
                + self.banks[sequence.bank].events[sequence.index].offset()
        })
    }
}

impl Occurrence {
    pub(super) fn full_mask(&self) -> u8 {
        if self.bindings >= u8::BITS as u8 {
            u8::MAX
        } else {
            (1u8 << self.bindings) - 1
        }
    }

    /// What this occurrence still holds for `destination` in the block that
    /// ends at `end`.
    pub(super) fn readiness(&self, destination: DestinationId, end: SessionFrame) -> Readiness {
        let mut readiness = Readiness::None;
        for index in 0..self.bindings as usize {
            if self.destinations[index] != destination || (self.delivered & (1 << index)) != 0 {
                continue;
            }
            let dispatch = self.target - FrameCount::new(self.leads[index] as usize);
            if dispatch < end {
                return Readiness::Ready(dispatch);
            }
            readiness = Readiness::Later;
        }
        readiness
    }

    /// Marks the delivery to `destination` in the block that ends at `end`
    /// and returns the dispatch frame.
    pub(super) fn claim(
        &mut self,
        destination: DestinationId,
        end: SessionFrame,
    ) -> Option<SessionFrame> {
        let Readiness::Ready(dispatch) = self.readiness(destination, end) else {
            return None;
        };
        for index in 0..self.bindings as usize {
            if self.destinations[index] == destination && (self.delivered & (1 << index)) == 0 {
                self.delivered |= 1 << index;
                break;
            }
        }
        Some(dispatch)
    }
}

impl CycleRuntime {
    /// Runtime storage for the declared bounds. `observation` is the owner's
    /// view of the cycles; `None` leaves it unpublished. `root_capacity`
    /// bounds the tempo steps that one seal holds.
    pub(crate) fn new(observation: Option<Input<CycleObservation>>, root_capacity: usize) -> Self {
        let slots = (0..MAX_CYCLES)
            .map(|_| {
                let mut slot = Slot::empty();
                for bank in &mut slot.banks {
                    bank.events = Vec::with_capacity(MAX_EVENTS);
                    bank.bindings = Vec::with_capacity(MAX_BINDINGS);
                }
                slot.outstanding = Vec::with_capacity(OUTSTANDING_EVENTS);
                slot
            })
            .collect::<Vec<_>>();
        let outputs = (0..MAX_DESTINATIONS)
            .map(|_| Output {
                destination: None,
                scheduled: Vec::with_capacity(DESTINATION_EVENTS),
                releases: Vec::with_capacity(DESTINATION_RELEASES),
            })
            .collect::<Vec<_>>();
        let span_laws = root_capacity.saturating_add(1);
        Self {
            slots: slots.into_boxed_slice(),
            outputs: outputs.into_boxed_slice(),
            fences: Vec::with_capacity(MAX_CYCLES),
            plan: Vec::with_capacity(DESTINATION_EVENTS),
            laws: Vec::with_capacity(span_laws.saturating_add(root_capacity)),
            frontier: Frontier::new(root_capacity),
            observation,
            max_lead: 0,
            active: 0,
            published: false,
        }
    }

    /// Whether no cycle holds storage.
    pub(crate) fn is_empty(&self) -> bool {
        self.slots.iter().all(|slot| slot.state == SlotState::Empty) && self.fences.is_empty()
    }

    /// Whether the cycles need no output block to advance.
    pub(crate) fn quiescent(&self) -> bool {
        self.active == 0 && self.fences.is_empty()
    }

    /// The view of one block for the consumers of its occurrences.
    pub(crate) fn block(&self, epoch: SessionEpoch, frames: Range<SessionFrame>) -> CycleBlock<'_> {
        CycleBlock {
            runtime: self,
            epoch,
            frames,
        }
    }

    /// The published occurrences of one destination in this block.
    pub(super) fn output(&self, destination: DestinationId) -> Option<&Output> {
        self.outputs
            .iter()
            .find(|output| output.destination == Some(destination))
    }
}
