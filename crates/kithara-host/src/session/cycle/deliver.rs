use kithara_signal::SessionFrame;

use super::{
    event::{CycleFault, DestinationId, OccurrenceId, ScheduledEvent},
    launch::lead_frames,
    runtime::{CycleRuntime, Readiness, Slot},
};
use crate::consts::{CYCLE_DESTINATION_EVENTS, CYCLE_DESTINATION_RELEASES, CYCLE_MAX_CYCLES};

/// Appends to `plan` every occurrence that `destination` receives in the
/// block that ends at `end`: in dispatch order, and in registration order on
/// equal frames. Returns the slot whose occurrence exceeds the destination
/// bound. The plan never grows past its reserved capacity.
fn plan_block(
    slots: &[Slot],
    destination: DestinationId,
    end: SessionFrame,
    plan: &mut Vec<(usize, usize)>,
) -> Option<usize> {
    let mut cursors = [0usize; CYCLE_MAX_CYCLES];
    loop {
        let mut best: Option<(usize, SessionFrame)> = None;
        for (index, slot) in slots.iter().enumerate() {
            let position = &mut cursors[index];
            while let Some(occurrence) = slot.outstanding.get(*position) {
                match occurrence.readiness(destination, end) {
                    Readiness::None => *position += 1,
                    Readiness::Later => break,
                    Readiness::Ready(dispatch) => {
                        let first = best.is_none_or(|(leader, leading)| {
                            dispatch < leading
                                || (dispatch == leading && slot.order < slots[leader].order)
                        });
                        if first {
                            best = Some((index, dispatch));
                        }
                        break;
                    }
                }
            }
        }
        let Some((index, _)) = best else {
            return None;
        };
        if plan.len() == CYCLE_DESTINATION_EVENTS {
            return Some(index);
        }
        plan.push((index, cursors[index]));
        cursors[index] += 1;
    }
}

impl CycleRuntime {
    /// Plans every destination before it commits anything, so a cycle that
    /// overflows a destination faults before any destination sees the block.
    pub(super) fn deliver(&mut self, start: SessionFrame, end: SessionFrame) {
        self.plan_all(start, end);
        self.commit(end);
    }

    fn plan_all(&mut self, start: SessionFrame, end: SessionFrame) {
        loop {
            let mut overflow = None;
            for (output, plan) in self.plans.iter_mut().enumerate() {
                plan.clear();
                let destination = self.outputs[output].destination;
                if let Some(destination) = destination
                    && overflow.is_none()
                {
                    overflow = plan_block(&self.slots, destination, end, plan);
                }
            }
            match overflow {
                Some(index) => self.fault(index, CycleFault::Capacity, start),
                None => return,
            }
        }
    }

    /// Delivers the fences of the block, then the occurrences of every
    /// destination in dispatch order.
    fn commit(&mut self, end: SessionFrame) {
        self.release_fences(end);
        for (output, plan) in self.plans.iter().enumerate() {
            let Some(destination) = self.outputs[output].destination else {
                continue;
            };
            let generation = self.outputs[output].generation;
            for &(index, position) in plan {
                let occurrence = self.slots[index].outstanding[position];
                let claimed = self.slots[index].outstanding[position].claim(destination, end);
                let Some(dispatch_frame) = claimed else {
                    continue;
                };
                self.outputs[output].scheduled.push(ScheduledEvent {
                    id: OccurrenceId {
                        cycle: occurrence.cycle,
                        revision: occurrence.revision,
                        iteration: occurrence.iteration,
                        ordinal: occurrence.ordinal,
                        generation,
                    },
                    epoch: self.slots[index].epoch,
                    target_frame: occurrence.target,
                    dispatch_frame,
                    pairing: occurrence.pairing,
                    event: occurrence.event,
                });
            }
        }
    }

    /// Delivers every fence whose dispatch frame the block reached. A fence
    /// leaves on the next block when it is immediate, whatever its frame.
    fn release_fences(&mut self, end: SessionFrame) {
        for index in (0..self.fences.len()).rev() {
            let fence = self.fences[index];
            for (position, &binding) in fence
                .bindings
                .iter()
                .enumerate()
                .take(usize::from(fence.count))
            {
                if (fence.delivered >> position) & 1 == 1 {
                    continue;
                }
                let due = fence.immediate || fence.scope.frame - lead_frames(binding.lead) < end;
                let Some(output) = self.outputs.iter().position(|output| {
                    output.destination == Some(binding.destination) && output.lead == binding.lead
                }) else {
                    continue;
                };
                if !due || self.outputs[output].releases.len() == CYCLE_DESTINATION_RELEASES {
                    continue;
                }
                let mut scope = fence.scope;
                scope.generation = self.outputs[output].generation;
                self.outputs[output].releases.push(scope);
                self.fences[index].delivered |= 1 << position;
            }
            let fence = self.fences[index];
            if fence.delivered == (1u8 << fence.count) - 1 {
                self.fences.swap_remove(index);
            }
        }
    }
}
