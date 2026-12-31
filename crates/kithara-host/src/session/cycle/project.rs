use kithara_command::{Due, LevelInbox};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::{SessionAnchor, SessionBeat};
use num_traits::cast::ToPrimitive;

use super::{
    command::{CyclePart, EditHeader, Operation, decode},
    event::{CycleFault, CycleState, CycleSummary},
    launch::lead_frames,
    observation::CycleObservation,
    runtime::{CycleRuntime, Occurrence, Sequence, SlotState, Staged},
};
use crate::{
    consts::{CYCLE_DESTINATION_RELEASES, CYCLE_MAX_DESTINATIONS, CYCLE_OUTSTANDING_EVENTS},
    rt::AppliedSpans,
    session::{
        queue::{HostPart, HostProtocol},
        transport::TransportProcessError,
    },
};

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

fn bounded(work: &mut usize) -> Result<(), CycleFault> {
    *work += 1;
    if *work > CYCLE_OUTSTANDING_EVENTS {
        Err(CycleFault::Capacity)
    } else {
        Ok(())
    }
}

impl CycleRuntime {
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
        let timed = header.operation != Operation::Ack && header.target < due.at();
        if header.operation != Operation::Ack && (header.epoch != epoch || timed) {
            return Err(TransportProcessError::CycleEdit);
        }
        let index = self.slot_for(header)?;
        if header.operation.carries_snapshot() && !self.has_free_fence() {
            return Err(TransportProcessError::CycleCapacity);
        }
        if header.operation == Operation::Ack {
            self.slots[index].recycle();
        } else {
            if header.operation == Operation::Install {
                self.bind_outputs(index, parts)?;
            }
            self.stage(index, header, parts);
        }
        Ok(())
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
        let mut routes = std::array::from_fn::<_, CYCLE_MAX_DESTINATIONS, _>(|i| {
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
        self.refresh_leads();
    }

    fn refresh_leads(&mut self) {
        self.max_lead = self
            .slots
            .iter()
            .filter(|slot| slot.live() || slot.next.is_some())
            .map(|slot| slot.lead)
            .max()
            .unwrap_or(0);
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
        if spans.current.anchor.is_none() {
            return;
        }
        let sealed = self.seal(root, spans, start, end, epoch);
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

    fn seal(
        &mut self,
        root: &mut LevelInbox<'_, HostProtocol>,
        spans: &AppliedSpans,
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
        self.frontier.seal(root, spans.current, end, lead, epoch)?;
        if drifted {
            return Err(CycleFault::SealedTempo);
        }
        Ok(())
    }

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

    pub(crate) fn interrupt(&mut self, root: &mut LevelInbox<'_, HostProtocol>, at: SessionFrame) {
        let Some(cutoff) = self.cutoff.as_mut().map(|output| *output.read()) else {
            return;
        };
        if cutoff.interrupted == 0 {
            return;
        }
        root.abort_scheduled(|parts| {
            decode(parts).is_some_and(|header| header.generation < cutoff.interrupted)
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

    pub(crate) fn restart(&mut self, at: SessionFrame) {
        self.block = None;
        self.frontier.reset();
        for index in 0..self.slots.len() {
            self.fault(index, CycleFault::AxisRestarted, at);
        }
        self.max_lead = 0;
    }

    fn verify(&mut self, index: usize) -> Result<(), CycleFault> {
        if !self.slots[index].verify {
            return Ok(());
        }
        self.slots[index].verify = false;
        let slot = &self.slots[index];
        if self.frame_at(slot.origin)? != slot.frame {
            return Err(CycleFault::StaleProjection);
        }
        Ok(())
    }

    fn generate(&mut self, index: usize, end: SessionFrame) -> Result<(), CycleFault> {
        let slot = &self.slots[index];
        let limit = end + lead_frames(slot.lead);
        let mut work = 0usize;
        if let Some(staged) = slot.next.filter(|staged| staged.target < limit) {
            self.advance_to(index, staged.target, &mut work)?;
            self.handover(index, staged);
        }
        self.advance_to(index, limit, &mut work)
    }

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

    fn next_target(&self, index: usize) -> Result<Option<SessionFrame>, CycleFault> {
        let Some(sequence) = self.slots[index].sequence else {
            return Ok(None);
        };
        if !self.slots[index].live() {
            return Ok(None);
        }
        self.projected(index, sequence.bank, sequence.iteration, sequence.index)
    }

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
        self.frame_at(beats).map(Some)
    }

    fn frame_at(&self, beats: f64) -> Result<SessionFrame, CycleFault> {
        let beat = SessionBeat::new(beats).map_err(|_| CycleFault::Timing)?;
        let law = self
            .laws
            .partition_point(|(_, anchor)| anchor.beat() <= beat)
            .saturating_sub(1);
        self.laws[law]
            .1
            .frame_at(beat)
            .map_err(|_| CycleFault::Timing)
    }

    fn capture(&mut self, index: usize, target: SessionFrame) -> Result<(), CycleFault> {
        let sequence = self.slots[index].sequence.ok_or(CycleFault::Timing)?;
        let next = self.step(index, sequence.bank, (sequence.iteration, sequence.index))?;
        let slot = &mut self.slots[index];
        let event = slot.banks[sequence.bank].events[sequence.index];
        let revision = slot.banks[sequence.bank].revision;
        if target >= sequence.frame && !(event.wraps() && sequence.iteration == 0) {
            if slot.outstanding.len() == slot.outstanding.capacity() {
                return Err(CycleFault::Capacity);
            }
            slot.outstanding.push(Occurrence {
                target,
                revision,
                iteration: u64::from(sequence.iteration),
                ordinal: u16::try_from(sequence.index).map_err(|_| CycleFault::Capacity)?,
                event: event.event(),
                pairing: event.pairing(),
                pending: slot.outputs,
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
            self.fences.push(slot.fence(frame, false));
            slot.active = staged.bank;
            slot.frame = frame;
            slot.next = None;
            slot.sequence = Some(Sequence {
                bank: staged.bank,
                iteration,
                index: index_in_bank,
                frame,
            });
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
        self.active = self.active.saturating_sub(usize::from(slot.live()));
        if staged.operation == Operation::Clear {
            self.fences.push(slot.fence(frame, false));
            slot.sequence = None;
            slot.state = SlotState::Clearing;
        } else {
            slot.state = SlotState::Paused;
        }
        self.refresh_leads();
    }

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
        self.active = self.active.saturating_sub(usize::from(slot.live()));
        slot.faults = slot.faults.saturating_add(1);
        slot.last_fault = Some(fault);
        slot.sequence = None;
        slot.next = None;
        slot.outstanding.clear();
        slot.state = SlotState::Faulted;
        self.refresh_leads();
    }

    fn settle_slots(&mut self, start: SessionFrame) {
        for slot in &mut self.slots {
            slot.outstanding
                .retain(|occurrence| occurrence.pending != 0);
            if slot.state == SlotState::Clearing
                && slot.outstanding.is_empty()
                && !self.fences.iter().any(|fence| fence.scope.cycle == slot.id)
            {
                slot.recycle();
            } else if slot.state == SlotState::Launching && start >= slot.frame {
                slot.state = SlotState::Running;
            }
        }
    }

    fn observe(&mut self, end: SessionFrame, epoch: SessionEpoch) {
        let mut observation = CycleObservation::empty();
        observation.epoch = epoch;
        observation.frame = end;
        for slot in &self.slots {
            if !slot.taken() {
                continue;
            }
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
