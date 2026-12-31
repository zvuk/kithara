use kithara_command::{Due, LevelInbox};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::{SessionAnchor, SessionBeat};
use num_traits::cast::ToPrimitive;

use super::{
    command::{CyclePart, EditHeader, Operation, decode},
    consts::{MAX_BINDINGS, MAX_DESTINATIONS},
    event::{Binding, CycleFault, CycleState, CycleSummary, DestinationId, OccurrenceId},
    observation::CycleObservation,
    runtime::{CycleRuntime, Fence, Occurrence, Sequence, Slot, SlotState, Staged},
};
use crate::{
    rt::AppliedSpans,
    session::{
        queue::{HostPart, HostProtocol},
        transport::commit::TransportProcessError,
    },
};

/// The target frame of the next occurrence of the sequence of `slot`.
fn peek(
    slot: &Slot,
    laws: &[(SessionFrame, SessionAnchor)],
) -> Result<Option<SessionFrame>, CycleFault> {
    let Some(sequence) = slot.sequence else {
        return Ok(None);
    };
    let Some(event) = slot.banks[sequence.bank].events.get(sequence.index) else {
        return Ok(None);
    };
    let beats = slot.origin + sequence.iteration as f64 * slot.period + event.offset();
    let beat = SessionBeat::new(beats).map_err(|_| CycleFault::Timing)?;
    let index = laws
        .partition_point(|(_, anchor)| anchor.beat() <= beat)
        .saturating_sub(1);
    laws[index]
        .1
        .frame_at(beat)
        .map(Some)
        .map_err(|_| CycleFault::Timing)
}

fn advance(slot: &mut Slot) -> Result<(), CycleFault> {
    let Some(mut sequence) = slot.sequence else {
        return Ok(());
    };
    sequence.index += 1;
    if sequence.index >= slot.banks[sequence.bank].events.len() {
        sequence.index = 0;
        sequence.iteration = sequence
            .iteration
            .checked_add(1)
            .ok_or(CycleFault::Timing)?;
    }
    slot.sequence = Some(sequence);
    Ok(())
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

impl CycleRuntime {
    fn slot_for(&self, header: EditHeader) -> Result<usize, TransportProcessError> {
        let index = self
            .slots
            .iter()
            .position(|slot| {
                slot.taken() && slot.id == header.cycle && slot.generation == header.generation
            })
            .ok_or(TransportProcessError::CycleEdit)?;
        let slot = &self.slots[index];
        let valid = slot.epoch == header.epoch
            && slot.next.is_none()
            && match header.operation {
                Operation::Replace | Operation::Pause => slot.live(),
                Operation::Clear => slot.state != SlotState::Clearing,
                Operation::Resume => slot.state == SlotState::Paused,
                Operation::Install => false,
            };
        valid
            .then_some(index)
            .ok_or(TransportProcessError::CycleEdit)
    }

    /// Stages the cycle edit of one due batch. The batch holds one header,
    /// its events and its bindings, and nothing else. A batch without a
    /// cycle part passes untouched.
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
        if header.epoch != epoch || header.target < due.at() {
            return Err(TransportProcessError::CycleEdit);
        }
        let index = if header.operation == Operation::Install {
            self.slots
                .iter()
                .position(|slot| slot.state == SlotState::Empty)
        } else {
            self.slot_for(header).ok()
        };
        let Some(index) = index else {
            return Err(TransportProcessError::CycleEdit);
        };
        let mut fresh: [Option<DestinationId>; MAX_BINDINGS] = [None; MAX_BINDINGS];
        for part in parts {
            if let HostPart::Cycle(CyclePart::Binding(binding)) = part
                && self.output(binding.destination).is_none()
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
        if fresh.iter().filter(|entry| entry.is_some()).count() > free {
            return Err(TransportProcessError::CycleEdit);
        }
        self.stage(index, header, parts);
        Ok(())
    }

    fn stage(&mut self, index: usize, header: EditHeader, parts: &[HostPart]) {
        let slot = &mut self.slots[index];
        let spare = 1 - slot.active;
        let mut kept = [Binding::EMPTY; MAX_BINDINGS];
        let kept_count = if header.operation == Operation::Replace {
            for (position, binding) in slot.banks[slot.active].bindings.iter().enumerate() {
                kept[position] = *binding;
            }
            slot.banks[slot.active].bindings.len()
        } else {
            0
        };
        if header.operation.carries_snapshot() {
            let bank = &mut slot.banks[spare];
            bank.events.clear();
            bank.bindings.clear();
            for part in parts {
                match part {
                    HostPart::Cycle(CyclePart::Event(event)) => bank.events.push(*event),
                    HostPart::Cycle(CyclePart::Binding(binding)) => bank.bindings.push(*binding),
                    _ => {}
                }
            }
            if bank.bindings.is_empty() {
                bank.bindings.extend_from_slice(&kept[..kept_count]);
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
            });
        }
        self.bind_outputs(index);
        self.refresh_leads();
    }

    /// Gives every destination of the banks of `index` one output.
    fn bind_outputs(&mut self, index: usize) {
        let mut wanted = [None; 2 * MAX_BINDINGS];
        for bank in 0..2 {
            let bindings = &self.slots[index].banks[bank].bindings;
            for (position, binding) in bindings.iter().enumerate() {
                wanted[bank * MAX_BINDINGS + position] = Some(binding.destination);
            }
        }
        for destination in wanted.into_iter().flatten() {
            if self.output(destination).is_none()
                && let Some(free) = self
                    .outputs
                    .iter_mut()
                    .find(|output| output.destination.is_none())
            {
                free.destination = Some(destination);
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

    fn push_fence(&mut self, fence: Fence) {
        if self.fences.len() < self.fences.capacity() {
            self.fences.push(fence);
        }
    }

    /// Projects every active cycle once over the block and the lookahead
    /// window, then publishes the occurrences of each destination.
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
        let lead = self.max_lead;
        let sealed = if lead > 0 {
            self.frontier.seal(root, current, end, lead, epoch)
        } else {
            Ok(())
        };
        if self.collect_laws(spans, start) {
            return;
        }
        for index in 0..self.slots.len() {
            if sealed.is_err() {
                if self.slots[index].taken() {
                    self.fault(index, CycleFault::SealedTempo, start);
                }
            } else if self.slots[index].taken()
                && let Err(fault) = self.generate(index, end, lead)
            {
                self.fault(index, fault, start);
            }
        }
        self.deliver(start, end);
        for slot in &mut self.slots {
            slot.outstanding
                .retain(|occurrence| occurrence.delivered != occurrence.full_mask());
            if slot.state == SlotState::Clearing
                && slot.sequence.is_none()
                && slot.outstanding.is_empty()
            {
                slot.state = SlotState::Empty;
            } else if slot.state == SlotState::Launching && start >= slot.frame {
                slot.state = SlotState::Running;
            }
        }
        let mut released = [false; MAX_DESTINATIONS];
        for (released, output) in released.iter_mut().zip(&self.outputs) {
            *released = output
                .destination
                .is_some_and(|destination| !self.bound(destination));
        }
        for (output, released) in self.outputs.iter_mut().zip(released) {
            if released {
                output.destination = None;
            }
        }
        self.observe(end, epoch);
        for slot in &mut self.slots {
            if slot.state == SlotState::Faulted {
                slot.state = SlotState::Empty;
            }
        }
    }

    /// Collects the tempo laws of the block and of the sealed horizon in
    /// frame order. Returns `true` when the block has no beat axis.
    fn collect_laws(&mut self, spans: &AppliedSpans, start: SessionFrame) -> bool {
        self.laws.clear();
        for span in spans.closed.iter().chain(std::iter::once(&spans.current)) {
            if let Some(anchor) = span.anchor {
                push_law(&mut self.laws, start + FrameCount::new(span.offset), anchor);
            }
        }
        for &(frame, anchor) in self.frontier.laws() {
            push_law(&mut self.laws, frame, anchor);
        }
        self.laws.is_empty()
    }

    /// Ends every cycle of the axis: each bound destination gets a fence on
    /// the first block of the next axis, and each cycle needs a fresh launch.
    pub(crate) fn restart(&mut self, at: SessionFrame) {
        for slot in &self.slots {
            let fence = (slot.taken() && slot.state != SlotState::Faulted).then(|| slot.fence(at));
            if let Some(fence) = fence {
                self.push_fence(fence);
            }
        }
        for slot in &mut self.slots {
            if slot.taken() && slot.state != SlotState::Faulted {
                self.active = self.active.saturating_sub(usize::from(slot.live()));
                slot.faults = slot.faults.saturating_add(1);
                slot.last_fault = Some(CycleFault::AxisRestarted);
                slot.sequence = None;
                slot.next = None;
                slot.outstanding.clear();
                slot.state = SlotState::Faulted;
            }
        }
        self.max_lead = 0;
    }

    /// Advances the cursor of `index` over the block that ends at `end`.
    /// A staged edit applies in the first block whose lookahead window holds
    /// the target frame of the edit. The old sequence keeps every occurrence
    /// before that frame, so the old revision owns the frames below it and
    /// the edit owns the rest.
    fn generate(&mut self, index: usize, end: SessionFrame, lead: u32) -> Result<(), CycleFault> {
        let limit = end + FrameCount::new(lead as usize);
        loop {
            let Some(staged) = self.slots[index]
                .next
                .filter(|staged| staged.target < limit)
            else {
                return self.advance_to(index, limit);
            };
            while self.slots[index].live() {
                let Some(target) = peek(&self.slots[index], &self.laws)? else {
                    break;
                };
                if target >= staged.target {
                    break;
                }
                self.capture(index, target)?;
            }
            self.handover(index, staged);
        }
    }

    /// Captures the occurrences of the live slot `index` up to `limit`.
    fn advance_to(&mut self, index: usize, limit: SessionFrame) -> Result<(), CycleFault> {
        while self.slots[index].live() {
            let Some(target) = peek(&self.slots[index], &self.laws)? else {
                return Ok(());
            };
            if target >= limit {
                return Ok(());
            }
            self.capture(index, target)?;
        }
        Ok(())
    }

    /// Records the occurrence at `target` for every binding of its bank.
    fn capture(&mut self, index: usize, target: SessionFrame) -> Result<(), CycleFault> {
        let slot = &mut self.slots[index];
        let sequence = slot.sequence.ok_or(CycleFault::Timing)?;
        let event = slot.banks[sequence.bank].events[sequence.index];
        let revision = slot.banks[sequence.bank].revision;
        let bindings = slot.banks[sequence.bank].bindings.len();
        if target >= sequence.frame && !(event.wraps() && sequence.iteration == 0) {
            if slot.outstanding.len() == slot.outstanding.capacity() {
                return Err(CycleFault::Capacity);
            }
            let mut destinations = [DestinationId::new(0); MAX_BINDINGS];
            let mut leads = [0; MAX_BINDINGS];
            for (position, binding) in slot.banks[sequence.bank].bindings.iter().enumerate() {
                destinations[position] = binding.destination;
                leads[position] = binding.lead;
            }
            slot.outstanding.push(Occurrence {
                target,
                id: OccurrenceId {
                    cycle: slot.id,
                    revision,
                    iteration: sequence.iteration,
                    ordinal: sequence.index as u16,
                    generation: slot.generation,
                },
                event: event.event(),
                destinations,
                leads,
                bindings: bindings as u8,
                delivered: 0,
            });
        }
        advance(slot)
    }

    /// The cursor of `bank` at its first occurrence at or after `frame`:
    /// the iteration that holds the frame, and the first event in it.
    fn cursor_at(&self, index: usize, bank: usize, frame: SessionFrame) -> Option<(u64, usize)> {
        let law = self
            .laws
            .partition_point(|(at, _)| *at <= frame)
            .checked_sub(1)?;
        let beat = self.laws[law].1.beat_at(frame).ok()?;
        let slot = &self.slots[index];
        let into = f64::from(beat) - slot.origin;
        let iteration = (into / slot.period).floor().max(0.0).to_u64()?;
        let rests = into - iteration as f64 * slot.period;
        let events = &slot.banks[bank].events;
        let first = events.partition_point(|event| event.offset() < rests);
        Some(if first < events.len() {
            (iteration, first)
        } else {
            (iteration.checked_add(1)?, 0)
        })
    }

    /// Applies the staged edit of `index` from its target frame on.
    fn handover(&mut self, index: usize, staged: Staged) {
        let frame = staged.target;
        let cursor = self.cursor_at(index, staged.bank, frame);
        if staged.operation == Operation::Replace {
            let Some((iteration, index_in_bank)) = cursor else {
                self.fault(index, CycleFault::Timing, frame);
                return;
            };
            let slot = &mut self.slots[index];
            let fence = slot.fence(frame);
            slot.active = staged.bank;
            slot.frame = frame;
            slot.next = None;
            slot.sequence = Some(Sequence {
                bank: staged.bank,
                iteration,
                index: index_in_bank,
                frame,
            });
            self.push_fence(fence);
            self.refresh_leads();
            return;
        }
        let resumed = self.cursor_at(index, self.slots[index].active, frame);
        let slot = &mut self.slots[index];
        slot.next = None;
        let fence = match staged.operation {
            Operation::Clear => {
                let fence = slot.fence(frame);
                slot.sequence = None;
                if slot.live() {
                    slot.state = SlotState::Clearing;
                    self.active -= 1;
                }
                Some(fence)
            }
            Operation::Pause => {
                if slot.live() {
                    slot.state = SlotState::Paused;
                    self.active -= 1;
                }
                None
            }
            Operation::Resume => {
                if slot.state == SlotState::Paused {
                    slot.state = SlotState::Running;
                    self.active += 1;
                    if let (Some(sequence), Some((iteration, index_in_bank))) =
                        (slot.sequence.as_mut(), resumed)
                    {
                        sequence.iteration = iteration;
                        sequence.index = index_in_bank;
                        sequence.frame = frame;
                    }
                }
                None
            }
            Operation::Install | Operation::Replace => None,
        };
        if let Some(fence) = fence {
            self.push_fence(fence);
        }
        self.refresh_leads();
    }

    /// Stops one cycle before any further delivery and fences its destination.
    pub(super) fn fault(&mut self, index: usize, fault: CycleFault, at: SessionFrame) {
        let live = self.slots[index].live();
        if !self.slots[index].taken() || self.slots[index].state == SlotState::Faulted {
            return;
        }
        let fence = self.slots[index].fence(at);
        {
            let slot = &mut self.slots[index];
            slot.faults = slot.faults.saturating_add(1);
            slot.last_fault = Some(fault);
            slot.sequence = None;
            slot.next = None;
            slot.outstanding.clear();
            slot.state = SlotState::Faulted;
        }
        self.active = self.active.saturating_sub(usize::from(live));
        self.push_fence(fence);
        self.refresh_leads();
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
            .any(|fence| fence.bindings[..fence.count as usize].iter().any(bound))
    }

    /// Publishes the cycles of the block to the owner.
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
                generation: slot.generation,
                state: match slot.state {
                    SlotState::Launching => CycleState::Launching,
                    SlotState::Running | SlotState::Clearing => CycleState::Running,
                    SlotState::Paused => CycleState::Paused,
                    SlotState::Empty | SlotState::Faulted => CycleState::Faulted,
                },
                revision: slot.banks[slot.active].revision,
                pending: slot.next.map(|staged| slot.banks[staged.bank].revision),
                epoch: slot.epoch,
                phase: slot.phase(),
                frame: slot.frame,
                faults: slot.faults,
                last_fault: slot.last_fault,
            });
        }
        if observation.is_empty() && !self.published {
            return;
        }
        let Some(input) = self.observation.as_mut() else {
            return;
        };
        input.write(observation);
        self.published = !observation.is_empty();
    }
}
