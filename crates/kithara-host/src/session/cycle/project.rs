use kithara_command::{Due, LevelInbox};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::{SessionAnchor, SessionBeat};
use num_traits::cast::ToPrimitive;

use super::{
    command::{CyclePart, EditHeader, Operation, decode},
    event::{Binding, CycleFault, CycleState, CycleSummary, DestinationId},
    launch::lead_frames,
    observation::CycleObservation,
    runtime::{CycleRuntime, Fence, Occurrence, Sequence, SlotState, Staged},
};
use crate::{
    consts::{CYCLE_MAX_BINDINGS, CYCLE_MAX_DESTINATIONS, CYCLE_OUTSTANDING_EVENTS},
    rt::AppliedSpans,
    session::{
        queue::{HostPart, HostProtocol},
        transport::TransportProcessError,
    },
};

/// Whether a slot in `state` takes `operation` when no edit waits.
fn takes(state: SlotState, operation: Operation) -> bool {
    match operation {
        Operation::Replace | Operation::Pause => {
            state == SlotState::Launching || state == SlotState::Running
        }
        Operation::Clear | Operation::Interrupt => {
            state != SlotState::Clearing && state != SlotState::Faulted
        }
        Operation::Resume => state == SlotState::Paused,
        Operation::Install | Operation::Ack => false,
    }
}

/// Appends one tempo law unless the last one is the same law or the storage
/// is full. The audio thread never grows the storage.
fn push_law(
    laws: &mut Vec<(SessionFrame, SessionAnchor)>,
    frame: SessionFrame,
    anchor: SessionAnchor,
) {
    if laws.len() == laws.capacity() || laws.last().is_some_and(|(_, previous)| *previous == anchor)
    {
        return;
    }
    laws.push((frame, anchor));
}

/// Counts one projected occurrence against the work bound of a block.
fn bounded(work: &mut usize) -> Result<(), CycleFault> {
    *work += 1;
    if *work > CYCLE_OUTSTANDING_EVENTS {
        Err(CycleFault::Capacity)
    } else {
        Ok(())
    }
}

impl CycleRuntime {
    /// Stages the cycle edit of one due batch. The batch holds one header,
    /// then the events and the bindings the header counts, and nothing else.
    pub(crate) fn apply_due(
        &mut self,
        due: &Due<'_, HostProtocol>,
        epoch: SessionEpoch,
    ) -> Result<(), TransportProcessError> {
        let parts = due.commands();
        if !parts.iter().any(|part| matches!(part, HostPart::Cycle(_))) {
            return Ok(());
        }
        let Some(header) = decode(parts) else {
            return Err(TransportProcessError::CycleEdit);
        };
        let timed = !header.operation.untargeted() && header.target < due.at();
        if header.operation != Operation::Ack && (header.epoch != epoch || timed) {
            return Err(TransportProcessError::CycleEdit);
        }
        if header.operation == Operation::Install {
            self.reclaim();
        }
        let index = self.slot_for(header)?;
        match header.operation {
            Operation::Ack => self.slots[index].recycle(),
            Operation::Interrupt => self.fault(index, CycleFault::Interrupted, due.at()),
            _ if self.holds(parts) => self.stage(index, header, parts),
            _ => return Err(TransportProcessError::CycleEdit),
        }
        Ok(())
    }

    /// The slot an edit of this header names, when that slot takes the edit.
    /// An install needs a free registration; an ack retires a faulted slot of
    /// the same identity on any session axis.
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

    /// Whether every binding names a destination that keeps this lead, and
    /// whether each destination without an output has a free one.
    fn holds(&self, parts: &[HostPart]) -> bool {
        let mut fresh = [None; CYCLE_MAX_BINDINGS];
        for part in parts {
            let HostPart::Cycle(CyclePart::Binding(binding)) = part else {
                continue;
            };
            let known = self
                .outputs
                .iter()
                .find(|output| output.destination == Some(binding.destination));
            if known.is_some_and(|output| output.lead != binding.lead) {
                return false;
            }
            if known.is_none()
                && !fresh.contains(&Some(binding.destination))
                && let Some(free) = fresh.iter_mut().find(|entry| entry.is_none())
            {
                *free = Some(binding.destination);
            }
        }
        let free = self
            .outputs
            .iter()
            .filter(|output| output.destination.is_none())
            .count();
        fresh.iter().filter(|entry| entry.is_some()).count() <= free
    }

    /// Copies an edit into the spare bank of its slot. An install starts a
    /// new cycle in the slot; any other edit waits for its target frame.
    fn stage(&mut self, index: usize, header: EditHeader, parts: &[HostPart]) {
        let spare = 1 - self.slots[index].active;
        let slot = &mut self.slots[index];
        if header.operation == Operation::Install {
            slot.recycle();
        }
        if header.operation.carries_snapshot() {
            let [first, second] = &mut slot.banks;
            let (bank, active) = if spare == 0 {
                (first, second)
            } else {
                (second, first)
            };
            bank.events.clear();
            bank.bindings.clear();
            for part in parts {
                match part {
                    HostPart::Cycle(CyclePart::Event(event)) => bank.events.push(*event),
                    HostPart::Cycle(CyclePart::Binding(binding)) => bank.bindings.push(*binding),
                    _ => {}
                }
            }
            if header.operation == Operation::Replace {
                bank.bindings.extend_from_slice(&active.bindings);
            }
            bank.revision = header.revision;
            bank.lead = bank
                .bindings
                .iter()
                .map(|binding| binding.lead)
                .max()
                .unwrap_or(0);
        }
        if header.operation == Operation::Install {
            self.registrations = self.registrations.saturating_add(1).max(1);
            slot.order = self.registrations;
            slot.verify = true;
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
            self.active += 1;
        } else {
            slot.next = Some(Staged {
                operation: header.operation,
                bank: spare,
                target: header.target,
                revision: header.revision,
            });
        }
        self.bind_outputs(index);
        self.refresh_leads();
    }

    /// Gives every destination of the banks of `index` its output.
    fn bind_outputs(&mut self, index: usize) {
        for bank in &self.slots[index].banks {
            for binding in &bank.bindings {
                if self
                    .outputs
                    .iter()
                    .any(|output| output.destination == Some(binding.destination))
                {
                    continue;
                }
                let output = self
                    .outputs
                    .iter_mut()
                    .find(|output| output.destination.is_none());
                if let Some(output) = output {
                    output.destination = Some(binding.destination);
                    output.lead = binding.lead;
                    output.generation = self.registrations;
                }
            }
        }
    }

    /// A live slot and a slot with a staged edit count their greatest lead.
    fn refresh_leads(&mut self) {
        self.max_lead = self
            .slots
            .iter()
            .filter(|slot| slot.live() || slot.next.is_some())
            .map(|slot| {
                slot.banks[slot.active]
                    .lead
                    .max(slot.next.map_or(0, |staged| slot.banks[staged.bank].lead))
            })
            .max()
            .unwrap_or(0);
    }

    /// Keeps a fence for the next delivery. A full fence storage records a
    /// capacity fault on the cycle that owns the fence.
    fn keep_fence(&mut self, fence: Fence) {
        let owner = self
            .slots
            .iter()
            .position(|slot| slot.taken() && slot.id == fence.scope.cycle);
        if self.fences.len() < self.fences.capacity() {
            self.fences.push(fence);
        } else if let Some(index) = owner {
            self.slots[index].faults = self.slots[index].faults.saturating_add(1);
            self.slots[index].last_fault = Some(CycleFault::Capacity);
        }
    }

    /// Projects every active cycle once over the block and the lookahead
    /// window, then delivers the occurrences and observes the cycles.
    pub(crate) fn project(
        &mut self,
        root: &mut LevelInbox<'_, HostProtocol>,
        spans: &AppliedSpans,
        start: SessionFrame,
        end: SessionFrame,
        epoch: SessionEpoch,
    ) {
        for output in &mut self.outputs {
            output.scheduled.clear();
            output.releases.clear();
        }
        let Some(current) = spans.current.anchor else {
            return;
        };
        let sealed = self.seal(root, spans, current, start, end, epoch);
        if self.collect_laws(spans, start) {
            return;
        }
        self.block = Some((epoch, start..end));
        for index in 0..self.slots.len() {
            let fault = sealed.err().or_else(|| {
                self.verify(index)
                    .and_then(|()| self.generate(index, end))
                    .err()
            });
            if self.slots[index].taken()
                && let Some(fault) = fault
            {
                self.fault(index, fault, start);
            }
        }
        self.deliver(start, end);
        self.settle_slots(start);
        self.observe(end, epoch);
    }

    /// Seals the tempo laws through the lookahead window and compares the
    /// laws that a step applied inside the block against the seal.
    fn seal(
        &mut self,
        root: &mut LevelInbox<'_, HostProtocol>,
        spans: &AppliedSpans,
        current: SessionAnchor,
        start: SessionFrame,
        end: SessionFrame,
        epoch: SessionEpoch,
    ) -> Result<(), CycleFault> {
        let lead = self.max_lead;
        if lead == 0 {
            self.frontier.reset();
            return Ok(());
        }
        let drifted = self.frontier.drifts_into(spans, start, end);
        self.frontier.seal(root, current, end, lead, epoch)?;
        if drifted {
            return Err(CycleFault::SealedTempo);
        }
        Ok(())
    }

    /// Collects the tempo laws of the block and of the sealed horizon in
    /// frame order. Returns whether no law is known.
    fn collect_laws(&mut self, spans: &AppliedSpans, start: SessionFrame) -> bool {
        self.laws.clear();
        let applied = spans
            .closed
            .iter()
            .chain(std::iter::once(&spans.current))
            .filter_map(|span| {
                span.anchor
                    .map(|anchor| (start + FrameCount::new(span.offset), anchor))
            });
        for (frame, anchor) in applied {
            push_law(&mut self.laws, frame, anchor);
        }
        for &(frame, anchor) in &self.frontier.laws {
            push_law(&mut self.laws, frame, anchor);
        }
        self.laws.is_empty()
    }

    /// Frees the outputs that no cycle and no fence names any more. A freed
    /// output keeps its generation.
    fn reclaim(&mut self) {
        let mut released = [false; CYCLE_MAX_DESTINATIONS];
        for (released, output) in released.iter_mut().zip(&self.outputs) {
            *released = output
                .destination
                .is_some_and(|destination| !self.bound(destination));
        }
        let freed = self
            .outputs
            .iter_mut()
            .zip(released)
            .filter(|(_, freed)| *freed);
        for (output, _) in freed {
            output.destination = None;
            output.lead = 0;
        }
    }

    /// Ends every cycle of the axis. Each bound destination gets its fence
    /// on the next block.
    pub(crate) fn restart(&mut self, at: SessionFrame) {
        self.frontier.reset();
        for index in 0..self.slots.len() {
            let clearing = self.slots[index].state == SlotState::Clearing;
            if clearing {
                self.slots[index].recycle();
            } else {
                self.fault(index, CycleFault::AxisRestarted, at);
            }
        }
        self.max_lead = 0;
    }

    fn verify(&mut self, index: usize) -> Result<(), CycleFault> {
        if !self.slots[index].verify {
            return Ok(());
        }
        self.slots[index].verify = false;
        let origin = self.slots[index].origin;
        let beat = SessionBeat::new(origin).map_err(|_| CycleFault::Timing)?;
        let law = self
            .laws
            .partition_point(|(_, anchor)| anchor.beat() <= beat)
            .saturating_sub(1);
        let frame = self.laws[law]
            .1
            .frame_at(beat)
            .map_err(|_| CycleFault::Timing)?;
        if frame == self.slots[index].frame {
            Ok(())
        } else {
            Err(CycleFault::StaleProjection)
        }
    }

    /// Advances the cursor of `index` over the block that ends at `end` and
    /// the lead of its own bank, never past what another cycle's lead sees.
    fn generate(&mut self, index: usize, end: SessionFrame) -> Result<(), CycleFault> {
        let slot = &self.slots[index];
        let limit = end + lead_frames(slot.banks[slot.active].lead);
        let mut work = 0usize;
        loop {
            let Some(staged) = self.slots[index]
                .next
                .filter(|staged| staged.target < limit)
            else {
                return self.advance_to(index, limit, &mut work);
            };
            while let Some(target) = self.next_target(index)?
                && target < staged.target
            {
                bounded(&mut work)?;
                self.capture(index, target)?;
            }
            self.handover(index, staged);
        }
    }

    /// Captures the occurrences of the live slot `index` up to `limit`.
    fn advance_to(
        &mut self,
        index: usize,
        limit: SessionFrame,
        work: &mut usize,
    ) -> Result<(), CycleFault> {
        while let Some(target) = self.next_target(index)?
            && target < limit
        {
            bounded(work)?;
            self.capture(index, target)?;
        }
        Ok(())
    }

    /// The target frame of the next occurrence of the sequence of `index`.
    fn next_target(&self, index: usize) -> Result<Option<SessionFrame>, CycleFault> {
        let Some(sequence) = self.slots[index].sequence else {
            return Ok(None);
        };
        if !self.slots[index].live() {
            return Ok(None);
        }
        self.projected(index, sequence.bank, sequence.iteration, sequence.index)
    }

    /// The target frame of one event of `bank` at `iteration`.
    fn projected(
        &self,
        index: usize,
        bank: usize,
        iteration: u32,
        event: usize,
    ) -> Result<Option<SessionFrame>, CycleFault> {
        let Some(event) = self.slots[index].banks[bank].events.get(event) else {
            return Ok(None);
        };
        let slot = &self.slots[index];
        let beats = slot.origin + f64::from(iteration) * slot.period + event.offset();
        let beat = SessionBeat::new(beats).map_err(|_| CycleFault::Timing)?;
        let law = self
            .laws
            .partition_point(|(_, anchor)| anchor.beat() <= beat)
            .saturating_sub(1);
        self.laws[law]
            .1
            .frame_at(beat)
            .map(Some)
            .map_err(|_| CycleFault::Timing)
    }

    /// Records the occurrence at `target` for every binding of its bank.
    fn capture(&mut self, index: usize, target: SessionFrame) -> Result<(), CycleFault> {
        let sequence = self.slots[index].sequence.ok_or(CycleFault::Timing)?;
        let next = self.step(index, sequence.bank, (sequence.iteration, sequence.index))?;
        let slot = &mut self.slots[index];
        let event = slot.banks[sequence.bank].events[sequence.index];
        let revision = slot.banks[sequence.bank].revision;
        let bindings = u8::try_from(slot.banks[sequence.bank].bindings.len())
            .map_err(|_| CycleFault::Capacity)?;
        if target >= sequence.frame && !(event.wraps() && sequence.iteration == 0) {
            if slot.outstanding.len() == slot.outstanding.capacity() {
                return Err(CycleFault::Capacity);
            }
            let mut destinations = [DestinationId::new(0); CYCLE_MAX_BINDINGS];
            let mut leads = [0; CYCLE_MAX_BINDINGS];
            for (position, binding) in slot.banks[sequence.bank].bindings.iter().enumerate() {
                destinations[position] = binding.destination;
                leads[position] = binding.lead;
            }
            slot.outstanding.push(Occurrence {
                target,
                cycle: slot.id,
                revision,
                iteration: u64::from(sequence.iteration),
                ordinal: u16::try_from(sequence.index).map_err(|_| CycleFault::Capacity)?,
                event: event.event(),
                pairing: event.pairing(),
                destinations,
                leads,
                bindings,
                delivered: 0,
            });
        }
        slot.sequence = Some(Sequence {
            bank: sequence.bank,
            iteration: next.0,
            index: next.1,
            frame: sequence.frame,
        });
        Ok(())
    }

    /// The event after one event of `bank`, wrapping into the next iteration.
    fn step(
        &self,
        index: usize,
        bank: usize,
        cursor: (u32, usize),
    ) -> Result<(u32, usize), CycleFault> {
        let len = self.slots[index].banks[bank].events.len();
        Ok(if cursor.1 + 1 < len {
            (cursor.0, cursor.1 + 1)
        } else {
            (cursor.0.checked_add(1).ok_or(CycleFault::Timing)?, 0)
        })
    }

    /// The event before one event of `bank`, or `None` before the first.
    fn previous(&self, index: usize, bank: usize, cursor: (u32, usize)) -> Option<(u32, usize)> {
        let len = self.slots[index].banks[bank].events.len();
        if cursor.1 > 0 {
            Some((cursor.0, cursor.1 - 1))
        } else if cursor.0 > 0 {
            Some((cursor.0 - 1, len.checked_sub(1)?))
        } else {
            None
        }
    }

    /// The cursor of `bank` at its first occurrence whose rounded frame is at
    /// or after `frame`.
    fn cursor_at(
        &self,
        index: usize,
        bank: usize,
        frame: SessionFrame,
    ) -> Result<(u32, usize), CycleFault> {
        let slot = &self.slots[index];
        let events = &slot.banks[bank].events;
        if events.is_empty() {
            return Err(CycleFault::Timing);
        }
        let law = self
            .laws
            .partition_point(|(at, _)| *at <= frame)
            .checked_sub(1)
            .ok_or(CycleFault::Timing)?;
        let beat = self.laws[law]
            .1
            .beat_at(frame)
            .map_err(|_| CycleFault::Timing)?;
        let into = f64::from(beat) - slot.origin;
        let iteration = (into / slot.period)
            .floor()
            .max(0.0)
            .to_u32()
            .ok_or(CycleFault::Timing)?;
        let rests = into - f64::from(iteration) * slot.period;
        let first = events.partition_point(|event| event.offset() < rests);
        let mut cursor = if first < events.len() {
            (iteration, first)
        } else {
            (iteration.checked_add(1).ok_or(CycleFault::Timing)?, 0)
        };
        let mut back = self.previous(index, bank, cursor);
        while let Some(previous) = back
            && self
                .projected(index, bank, previous.0, previous.1)?
                .is_some_and(|target| target >= frame)
        {
            cursor = previous;
            back = self.previous(index, bank, cursor);
        }
        while self
            .projected(index, bank, cursor.0, cursor.1)?
            .is_some_and(|target| target < frame)
        {
            cursor = self.step(index, bank, cursor)?;
        }
        Ok(cursor)
    }

    /// Applies the staged edit of `index` from its target frame on.
    fn handover(&mut self, index: usize, staged: Staged) {
        let frame = staged.target;
        self.slots[index]
            .outstanding
            .retain(|occurrence| occurrence.target < frame);
        if staged.operation == Operation::Replace {
            let cursor = self.cursor_at(index, staged.bank, frame);
            let Ok((iteration, index_in_bank)) = cursor else {
                self.fault(index, CycleFault::Timing, frame);
                return;
            };
            let slot = &mut self.slots[index];
            let fence = slot.fence(frame, false);
            slot.active = staged.bank;
            slot.frame = frame;
            slot.next = None;
            slot.sequence = Some(Sequence {
                bank: staged.bank,
                iteration,
                index: index_in_bank,
                frame,
            });
            self.keep_fence(fence);
            self.refresh_leads();
            return;
        }
        let anchor = self
            .laws
            .partition_point(|(at, _)| *at <= frame)
            .checked_sub(1)
            .map(|law| self.laws[law].1);
        if staged.operation == Operation::Resume {
            self.resume(index, frame, anchor);
            self.refresh_leads();
            return;
        }
        let slot = &mut self.slots[index];
        slot.next = None;
        let fence = match staged.operation {
            Operation::Clear => {
                let fence = slot.fence(frame, false);
                slot.sequence = None;
                if slot.live() {
                    self.active = self.active.saturating_sub(1);
                }
                slot.state = SlotState::Clearing;
                Some(fence)
            }
            Operation::Pause => {
                if slot.live() {
                    slot.state = SlotState::Paused;
                    self.active = self.active.saturating_sub(1);
                }
                None
            }
            Operation::Install | Operation::Replace | Operation::Resume => None,
            Operation::Ack | Operation::Interrupt => None,
        };
        if let Some(fence) = fence {
            self.keep_fence(fence);
        }
        self.refresh_leads();
    }

    /// Continues a paused cycle at the anchor. The cycle held its beats while
    /// it paused, so its next occurrence lands on the resume frame.
    fn resume(&mut self, index: usize, frame: SessionFrame, anchor: Option<SessionAnchor>) {
        let held = anchor.and_then(|anchor| anchor.beat_at(frame).ok());
        self.slots[index].next = None;
        let Some(held) = held.filter(|_| self.slots[index].sequence.is_some()) else {
            self.fault(index, CycleFault::Timing, frame);
            return;
        };
        let slot = &mut self.slots[index];
        slot.origin = f64::from(held) - slot.phase();
        slot.state = SlotState::Running;
        self.active += 1;
        if let Some(sequence) = slot.sequence.as_mut() {
            sequence.frame = frame;
        }
    }

    /// Stops one cycle before any further delivery and fences its destinations
    /// on the next block.
    pub(super) fn fault(&mut self, index: usize, fault: CycleFault, at: SessionFrame) {
        let live = self.slots[index].live();
        if !self.slots[index].taken() || self.slots[index].state == SlotState::Faulted {
            return;
        }
        let fence = self.slots[index].fence(at, true);
        let slot = &mut self.slots[index];
        slot.faults = slot.faults.saturating_add(1);
        slot.last_fault = Some(fault);
        slot.sequence = None;
        slot.next = None;
        slot.outstanding.clear();
        slot.state = SlotState::Faulted;
        self.active = self.active.saturating_sub(usize::from(live));
        self.keep_fence(fence);
        self.refresh_leads();
    }

    /// Retires the occurrences every binding received and the slots that
    /// cleared, and marks the launches the block reached.
    fn settle_slots(&mut self, start: SessionFrame) {
        for slot in &mut self.slots {
            slot.outstanding
                .retain(|occurrence| occurrence.delivered != (1u8 << occurrence.bindings) - 1);
            if slot.state == SlotState::Clearing
                && slot.sequence.is_none()
                && slot.outstanding.is_empty()
            {
                slot.recycle();
            } else if slot.state == SlotState::Launching && start >= slot.frame {
                slot.state = SlotState::Running;
            }
        }
    }

    /// Whether a cycle or a fence still names `destination`.
    fn bound(&self, destination: DestinationId) -> bool {
        let bound = |binding: &Binding| binding.destination == destination;
        self.slots.iter().filter(|slot| slot.taken()).any(|slot| {
            slot.banks
                .iter()
                .any(|bank| bank.bindings.iter().any(bound))
        }) || self
            .fences
            .iter()
            .any(|fence| fence.bindings[..usize::from(fence.count)].iter().any(bound))
    }

    /// Publishes the cycles of the block to the owner. A faulted cycle stays
    /// in the observation until the owner retires it.
    fn observe(&mut self, end: SessionFrame, epoch: SessionEpoch) {
        let mut observation = CycleObservation::empty();
        for slot in &self.slots {
            if !slot.taken() {
                continue;
            }
            observation.epoch = epoch;
            observation.frame = end;
            observation.push(CycleSummary {
                cycle: slot.id,
                state: match slot.state {
                    SlotState::Launching => CycleState::Launching,
                    SlotState::Running | SlotState::Clearing => CycleState::Running,
                    SlotState::Paused => CycleState::Paused,
                    SlotState::Empty | SlotState::Faulted => CycleState::Faulted,
                },
                revision: slot.banks[slot.active].revision,
                pending: slot.next.map(|staged| staged.revision),
                epoch: slot.epoch,
                phase: slot.origin + slot.phase(),
                frame: slot.frame,
                faults: slot.faults,
                last_fault: slot.last_fault,
            });
        }
        if observation.summaries().is_empty() && !self.published {
            return;
        }
        let Some(input) = self.observation.as_mut() else {
            return;
        };
        input.write(observation);
        self.published = !observation.summaries().is_empty();
    }
}
