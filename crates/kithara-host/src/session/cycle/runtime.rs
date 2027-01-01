use std::{array, ops::Range};

use firewheel::node::{ProcInfo, ProcStore};
use kithara_command::{Due, LevelInbox, Seq};
use kithara_signal::{SessionEpoch, SessionFrame};
use kithara_sync::SessionAnchor;
use triple_buffer::Input;

use super::{
    command::{Cutoff, CyclePart, EditHeader, Operation, decode},
    event::{
        Binding, CycleFault, CycleId, CycleObservation, CycleRevision, EventBatch, MusicalEvent,
        Pairing, PreparedEvent, ReleaseScope, ScheduledEvent,
    },
    frontier::Frontier,
};
use crate::{
    api::TransportRevision,
    consts::{
        CYCLE_DESTINATION_EVENTS, CYCLE_DESTINATION_RELEASES, CYCLE_MAX_CYCLES,
        CYCLE_MAX_DESTINATIONS, CYCLE_MAX_EVENTS, CYCLE_OUTSTANDING_EVENTS,
    },
    rt::{AppliedSpans, Span},
    session::{
        queue::{HostPart, HostProtocol},
        transport::{TransportProcessError, TransportState},
    },
};

const _: () = assert!(CYCLE_MAX_DESTINATIONS <= u8::BITS as usize);

/// A source of cycle occurrences for one output block.
pub trait EventSource {
    /// Payload of each scheduled occurrence.
    type Event;

    /// Borrow the releases and scheduled occurrences for this block and binding.
    fn events<'block>(&self, block: &CycleBlock<'block>) -> EventBatch<'block, Self::Event>;
}

/// A bound destination of cycle occurrences.
pub trait EventSink<E> {
    /// Apply the release fences to sustained notes before the attacks in this batch.
    fn handle_batch(&mut self, batch: EventBatch<'_, E>);

    /// Release the sustained notes of the specified revisions outside a batch.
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

    #[must_use]
    pub const fn binding(self) -> Binding {
        self.binding
    }

    /// Sends the complete block for this binding to the destination.
    pub fn deliver<S>(&self, block: &CycleBlock<'_>, sink: &mut S)
    where
        S: EventSink<MusicalEvent> + ?Sized,
    {
        sink.handle_batch(self.events(block));
    }
}

impl EventSource for BeatCycle {
    type Event = MusicalEvent;

    fn events<'block>(&self, block: &CycleBlock<'block>) -> EventBatch<'block, MusicalEvent> {
        block.batch(self.binding)
    }
}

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
    pub(super) is_gated: bool,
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

type Project = fn(
    &mut CycleRuntime,
    &mut LevelInbox<'_, HostProtocol>,
    &AppliedSpans,
    Range<SessionFrame>,
    SessionEpoch,
);

pub(crate) type Finish = fn(
    &mut CycleRuntime,
    &mut LevelInbox<'_, HostProtocol>,
    &AppliedSpans,
    Range<SessionFrame>,
    SessionEpoch,
);

#[derive(Clone, Copy)]
struct Processing {
    project: Project,
    restart: fn(&mut CycleRuntime, SessionFrame),
    quiescent: fn(&CycleRuntime) -> bool,
}

#[derive(Clone, Copy)]
pub(super) struct PendingLaunch {
    pub(super) seq: Seq,
    pub(super) at: SessionFrame,
    pub(super) target: SessionFrame,
    pub(super) origin: f64,
    pub(super) revision: TransportRevision,
}

pub(crate) struct CycleRuntime {
    processing: Option<Processing>,
    pub(super) pending_launches: Vec<PendingLaunch>,
    pub(super) slots: [Slot; CYCLE_MAX_CYCLES],
    pub(super) outputs: [Output; CYCLE_MAX_DESTINATIONS],
    pub(super) fences: Vec<Fence>,
    pub(super) laws: Vec<(SessionFrame, SessionAnchor)>,
    pub(super) frontier: Frontier,
    pub(super) observation: Option<Input<CycleObservation>>,
    pub(crate) cutoff: Option<triple_buffer::Output<Cutoff>>,
    pub(super) block: Option<(SessionEpoch, Range<SessionFrame>)>,
    pub(super) registrations: u32,
    pub(super) max_lead: u32,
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
            period: 0.0,
            origin: 0.0,
            frame: SessionFrame::new(0),
            outputs: 0,
            lead: 0,
            banks: array::from_fn(|_| Bank {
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

    pub(super) fn fence(&self, frame: SessionFrame, immediate: bool) -> Fence {
        Fence {
            scope: ReleaseScope {
                frame,
                cycle: self.id,
                revision: self.banks[self.active].revision,
                generation: 0,
                epoch: self.epoch,
            },
            pending: self.outputs,
            immediate,
        }
    }

    pub(super) fn live(&self) -> bool {
        matches!(self.state, SlotState::Launching | SlotState::Running)
    }

    pub(super) fn matches(&self, header: EditHeader) -> bool {
        self.id == header.cycle
            && self.generation == header.generation
            && self.epoch == header.epoch
    }

    pub(super) fn phase(&self) -> f64 {
        self.sequence.map_or(0.0, |sequence| {
            f64::from(sequence.iteration) * self.period
                + self.banks[sequence.bank].events[sequence.index].offset()
        })
    }

    pub(super) fn recycle(&mut self) {
        self.state = SlotState::Empty;
        self.outputs = 0;
        self.lead = 0;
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

    pub(super) fn taken(&self) -> bool {
        self.state != SlotState::Empty
    }
}

fn takes(state: SlotState, operation: Operation) -> bool {
    match operation {
        Operation::Replace | Operation::Pause => {
            state == SlotState::Launching || state == SlotState::Running
        }
        Operation::Clear => state != SlotState::Clearing && state != SlotState::Faulted,
        Operation::Resume => state == SlotState::Paused,
        Operation::Install | Operation::Ack => false,
    }
}

impl CycleRuntime {
    pub(crate) fn new(observation: Option<Input<CycleObservation>>, root_capacity: usize) -> Self {
        Self {
            processing: None,
            pending_launches: Vec::with_capacity(root_capacity),
            slots: array::from_fn(|_| Slot::empty()),
            outputs: array::from_fn(|_| Output {
                plan: Vec::with_capacity(CYCLE_DESTINATION_EVENTS),
                scheduled: Vec::with_capacity(CYCLE_DESTINATION_EVENTS),
                releases: Vec::with_capacity(CYCLE_DESTINATION_RELEASES),
                ..Output::default()
            }),
            fences: Vec::with_capacity(CYCLE_DESTINATION_RELEASES),
            laws: Vec::with_capacity(2 * root_capacity.saturating_add(2)),
            frontier: Frontier::new(root_capacity),
            observation,
            cutoff: None,
            block: None,
            registrations: 0,
            max_lead: 0,
            published: false,
        }
    }

    pub(super) fn execute(
        &mut self,
        due: Due<'_, HostProtocol>,
        epoch: SessionEpoch,
        revision: TransportRevision,
    ) -> Option<Finish> {
        let Some((header, _)) = decode(due.commands()) else {
            due.refuse(TransportProcessError::CycleEdit);
            return None;
        };
        if header.operation != Operation::Install {
            match self.apply_at(header, due.commands(), due.at(), epoch) {
                Ok(()) => due.apply(revision),
                Err(error) => due.refuse(error),
            }
            return None;
        }
        if self.pending_launches.len() == self.pending_launches.capacity() {
            due.refuse(TransportProcessError::CycleCapacity);
            return None;
        }
        let at = due.at();
        let seq = due.defer();
        self.pending_launches.push(PendingLaunch {
            seq,
            at,
            target: header.target,
            origin: header.origin,
            revision,
        });
        Some(Self::finish_launches)
    }

    pub(super) fn apply_due(
        &mut self,
        due: &Due<'_, HostProtocol>,
        epoch: SessionEpoch,
    ) -> Result<(), TransportProcessError> {
        let parts = due.commands();
        let (header, _) = decode(parts).ok_or(TransportProcessError::CycleEdit)?;
        self.apply_at(header, parts, due.at(), epoch)
    }

    fn apply_at(
        &mut self,
        header: EditHeader,
        parts: &[HostPart],
        at: SessionFrame,
        epoch: SessionEpoch,
    ) -> Result<(), TransportProcessError> {
        if header.operation != Operation::Ack && (header.epoch != epoch || header.target < at) {
            return Err(TransportProcessError::CycleEdit);
        }
        self.apply(header, parts)
    }

    fn apply(
        &mut self,
        header: EditHeader,
        parts: &[HostPart],
    ) -> Result<(), TransportProcessError> {
        let index = self.slot_for(header)?;
        if header.operation.carries_snapshot() && !self.has_free_fence() {
            return Err(TransportProcessError::CycleCapacity);
        }
        if header.operation == Operation::Ack {
            self.slots[index].recycle();
        } else {
            if header.operation == Operation::Install {
                self.bind_outputs(index, parts)?;
                self.processing = Some(Processing {
                    project: Self::project,
                    restart: Self::restart_active,
                    quiescent: Self::active_quiescent,
                });
            }
            self.stage(index, header, parts);
        }
        Ok(())
    }

    /// A slot and its undelivered fences pin their output indices across revisions.
    fn bind_outputs(
        &mut self,
        index: usize,
        parts: &[HostPart],
    ) -> Result<(), TransportProcessError> {
        let used = self
            .slots
            .iter()
            .map(|slot| slot.outputs)
            .chain(self.fences.iter().map(|fence| fence.pending))
            .fold(0, |used, mask| used | mask);
        let mut routes = array::from_fn::<_, CYCLE_MAX_DESTINATIONS, _>(|i| {
            self.outputs[i].binding.filter(|_| used & (1 << i) != 0)
        });
        let mut mask = 0u8;
        let mut lead = 0;
        for part in parts {
            let HostPart::Cycle(CyclePart::Binding(binding)) = part else {
                continue;
            };
            let known = routes
                .iter()
                .position(|route| route.is_some_and(|b| b.destination == binding.destination));
            let i = known
                .or_else(|| routes.iter().position(Option::is_none))
                .ok_or(TransportProcessError::CycleEdit)?;
            if mask & (1 << i) != 0 || routes[i].is_some_and(|held| held != *binding) {
                return Err(TransportProcessError::CycleEdit);
            }
            routes[i] = Some(*binding);
            mask |= 1 << i;
            lead = lead.max(binding.lead);
        }
        self.registrations += 1;
        for (i, output) in self.outputs.iter_mut().enumerate() {
            if used & (1 << i) != 0 {
                continue;
            }
            output.binding = routes[i];
            output.generation = self.registrations;
        }
        self.slots[index].outputs = mask;
        self.slots[index].lead = lead;
        Ok(())
    }

    pub(super) fn fault(&mut self, index: usize, fault: CycleFault, at: SessionFrame) {
        let slot = &mut self.slots[index];
        if !slot.taken() || slot.state == SlotState::Faulted {
            return;
        }
        let pending = self
            .fences
            .iter_mut()
            .filter(|fence| fence.scope.cycle == slot.id);
        for fence in pending {
            fence.scope.frame = at;
            fence.immediate = true;
        }
        if slot.state != SlotState::Clearing {
            self.fences.push(slot.fence(at, true));
        }
        slot.faults = slot.faults.saturating_add(1);
        slot.last_fault = Some(fault);
        slot.sequence = None;
        slot.next = None;
        slot.outstanding.clear();
        slot.state = SlotState::Faulted;
        self.refresh_leads();
    }

    /// Each live or paused revision owns one fence. A staged replacement owns another.
    fn has_free_fence(&self) -> bool {
        let mut reserved = self.fences.len();
        for slot in &self.slots {
            reserved += usize::from(slot.live() || slot.state == SlotState::Paused);
            reserved += usize::from(slot.next.is_some_and(|s| s.operation == Operation::Replace));
        }
        reserved < CYCLE_DESTINATION_RELEASES
    }

    pub(crate) fn interrupt(&mut self, root: &mut LevelInbox<'_, HostProtocol>, at: SessionFrame) {
        let Some(cutoff) = self.cutoff.as_mut().map(|output| *output.read()) else {
            return;
        };
        if let Some(interrupt) = cutoff.interrupt {
            interrupt(self, root, at, cutoff);
        }
    }

    pub(super) fn interrupt_pending(
        &mut self,
        root: &mut LevelInbox<'_, HostProtocol>,
        at: SessionFrame,
        cutoff: Cutoff,
    ) {
        if cutoff.interrupted == 0 {
            return;
        }
        root.abort_scheduled(|parts| {
            decode(parts).is_some_and(|(header, _)| header.generation < cutoff.interrupted)
        });
        for index in 0..self.slots.len() {
            let slot = &self.slots[index];
            if slot.taken() && slot.generation < cutoff.interrupted {
                let retired = slot.generation < cutoff.retired;
                self.fault(index, CycleFault::Interrupted, at);
                if retired {
                    self.slots[index].recycle();
                }
            }
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.published
            && self.slots.iter().all(|slot| slot.state == SlotState::Empty)
            && self.fences.is_empty()
    }

    pub(crate) fn project_block(
        &mut self,
        root: &mut LevelInbox<'_, HostProtocol>,
        spans: &AppliedSpans,
        frames: Range<SessionFrame>,
        epoch: SessionEpoch,
    ) {
        if let Some(processing) = self.processing {
            (processing.project)(self, root, spans, frames, epoch);
        }
    }

    pub(crate) fn quiescent(&self) -> bool {
        self.processing
            .is_none_or(|processing| (processing.quiescent)(self))
    }

    fn active_quiescent(&self) -> bool {
        self.fences.is_empty()
            && self
                .slots
                .iter()
                .all(|slot| !slot.live() && slot.outstanding.is_empty())
    }

    pub(super) fn refresh_leads(&mut self) {
        self.max_lead = self
            .slots
            .iter()
            .filter(|slot| slot.live() || slot.next.is_some())
            .map(|slot| slot.lead)
            .max()
            .unwrap_or(0);
    }

    pub(crate) fn restart(&mut self, at: SessionFrame) {
        self.block = None;
        if let Some(processing) = self.processing {
            (processing.restart)(self, at);
        }
    }

    fn restart_active(&mut self, at: SessionFrame) {
        self.frontier.reset();
        for index in 0..self.slots.len() {
            self.fault(index, CycleFault::AxisRestarted, at);
        }
        self.max_lead = 0;
    }

    fn slot_for(&self, header: EditHeader) -> Result<usize, TransportProcessError> {
        let index = match header.operation {
            Operation::Install => self
                .slots
                .iter()
                .position(|slot| slot.state == SlotState::Empty && self.registrations != u32::MAX),
            Operation::Ack => self
                .slots
                .iter()
                .position(|slot| slot.state == SlotState::Faulted && slot.matches(header)),
            operation => self.slots.iter().position(|slot| {
                slot.taken()
                    && slot.matches(header)
                    && slot.next.is_none()
                    && takes(slot.state, operation)
            }),
        };
        index.ok_or(TransportProcessError::CycleEdit)
    }

    fn stage(&mut self, index: usize, header: EditHeader, parts: &[HostPart]) {
        let slot = &mut self.slots[index];
        let spare = 1 - slot.active;
        if header.operation.carries_snapshot() {
            let bank = &mut slot.banks[spare];
            bank.events.clear();
            for part in parts {
                let HostPart::Cycle(CyclePart::Event(event)) = part else {
                    continue;
                };
                bank.events.push(*event);
            }
            bank.revision = header.revision;
        }
        if header.operation == Operation::Install {
            slot.order = self.registrations;
            slot.id = header.cycle;
            slot.generation = header.generation;
            slot.epoch = header.epoch;
            slot.period = header.period;
            slot.origin = header.origin;
            slot.frame = header.target;
            slot.active = spare;
            slot.sequence = Some(Sequence {
                bank: spare,
                iteration: 0,
                index: 0,
                frame: header.target,
            });
            slot.state = SlotState::Launching;
        } else {
            slot.next = Some(Staged {
                operation: header.operation,
                bank: spare,
                target: header.target,
                revision: header.revision,
            });
        }
        self.refresh_leads();
    }
}
