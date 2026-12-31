use std::ops::Range;

use kithara_command::LevelInbox;
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::{SessionAnchor, SessionBeat};
use num_traits::cast::ToPrimitive;

use super::{
    command::Operation,
    event::{CycleFault, CycleObservation, CycleState, CycleSummary},
    launch::lead_frames,
    runtime::{CycleRuntime, Occurrence, Sequence, SlotState, Staged},
};
use crate::{consts::CYCLE_OUTSTANDING_EVENTS, rt::AppliedSpans, session::queue::HostProtocol};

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

    fn capture(&mut self, index: usize, target: SessionFrame) -> Result<(), CycleFault> {
        let sequence = self.slots[index].sequence.ok_or(CycleFault::Timing)?;
        let next = self.step(index, sequence.bank, (sequence.iteration, sequence.index))?;
        let slot = &mut self.slots[index];
        let event = slot.banks[sequence.bank].events[sequence.index];
        let revision = slot.banks[sequence.bank].revision;
        let iteration = u64::from(sequence.iteration);
        if target >= sequence.frame && event.attack_iteration(iteration).is_some() {
            if slot.outstanding.len() == slot.outstanding.capacity() {
                return Err(CycleFault::Capacity);
            }
            slot.outstanding.push(Occurrence {
                target,
                revision,
                iteration,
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

    fn next_target(&self, index: usize) -> Result<Option<SessionFrame>, CycleFault> {
        let Some(sequence) = self.slots[index].sequence else {
            return Ok(None);
        };
        if !self.slots[index].live() {
            return Ok(None);
        }
        self.projected(index, sequence.bank, sequence.iteration, sequence.index)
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

    pub(super) fn project(
        &mut self,
        root: &mut LevelInbox<'_, HostProtocol>,
        spans: &AppliedSpans,
        frames: Range<SessionFrame>,
        epoch: SessionEpoch,
    ) {
        for output in &mut self.outputs {
            output.scheduled.clear();
            output.releases.clear();
        }
        if spans.current.anchor.is_none() {
            return;
        }
        let Range { start, end } = frames;
        let sealed = self.seal(root, spans, start, end, epoch);
        if self.collect_laws(spans, start) {
            return;
        }
        self.block = Some((epoch, frames));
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
}
