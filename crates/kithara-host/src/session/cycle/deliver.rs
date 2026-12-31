use kithara_signal::{FrameCount, SessionFrame};

use super::{
    consts::{DESTINATION_EVENTS, MAX_CYCLES, MAX_DESTINATIONS},
    event::{CycleFault, DestinationId, ScheduledEvent},
    runtime::{CycleRuntime, Readiness, Slot},
};

/// Appends to `plan`, in dispatch order and in slot order on equal frames,
/// every occurrence that `destination` receives in the block that ends at
/// `end`. Returns the slot whose occurrence exceeds the destination bound.
fn plan_block(
    slots: &[Slot],
    destination: DestinationId,
    end: SessionFrame,
    plan: &mut Vec<(usize, usize)>,
) -> Option<usize> {
    let mut cursors = [0usize; MAX_CYCLES];
    loop {
        let mut best: Option<(usize, SessionFrame)> = None;
        for (index, slot) in slots.iter().enumerate() {
            let position = &mut cursors[index];
            while let Some(occurrence) = slot.outstanding.get(*position) {
                match occurrence.readiness(destination, end) {
                    Readiness::None => *position += 1,
                    Readiness::Later => break,
                    Readiness::Ready(dispatch) => {
                        if best.is_none_or(|(_, leading)| dispatch < leading) {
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
        plan.push((index, cursors[index]));
        if plan.len() > DESTINATION_EVENTS {
            return Some(index);
        }
        cursors[index] += 1;
    }
}

impl CycleRuntime {
    /// Delivers the fences of the block, then publishes the occurrences of
    /// every destination in dispatch order.
    pub(super) fn deliver(&mut self, start: SessionFrame, end: SessionFrame) {
        self.release_fences(end);
        let mut destinations = [None; MAX_DESTINATIONS];
        for (wanted, output) in destinations.iter_mut().zip(&self.outputs) {
            *wanted = output.destination;
        }
        for (output, destination) in destinations.into_iter().enumerate().flatten() {
            loop {
                self.plan.clear();
                match plan_block(&self.slots, destination, end, &mut self.plan) {
                    None => break,
                    Some(index) => self.fault(index, CycleFault::Capacity, start),
                }
            }
            for &(index, position) in &self.plan {
                let epoch = self.slots[index].epoch;
                let Some(dispatch) = (self.slots[index].outstanding.get_mut(position))
                    .and_then(|occurrence| occurrence.claim(destination, end))
                else {
                    continue;
                };
                let occurrence = self.slots[index].outstanding[position];
                self.outputs[output].scheduled.push(ScheduledEvent {
                    id: occurrence.id,
                    epoch,
                    target_frame: occurrence.target,
                    dispatch_frame: dispatch,
                    event: occurrence.event,
                });
            }
        }
    }

    /// Delivers every fence whose dispatch frame the block reached.
    fn release_fences(&mut self, end: SessionFrame) {
        for index in (0..self.fences.len()).rev() {
            for position in 0..self.fences[index].count as usize {
                let fence = self.fences[index];
                if (fence.delivered & (1 << position)) != 0 {
                    continue;
                }
                let binding = fence.bindings[position];
                if fence.scope.frame - FrameCount::new(binding.lead as usize) >= end {
                    continue;
                }
                let Some(output) = self
                    .outputs
                    .iter_mut()
                    .find(|output| output.destination == Some(binding.destination))
                else {
                    self.fences[index].delivered |= 1 << position;
                    continue;
                };
                if output.releases.len() < output.releases.capacity() {
                    output.releases.push(fence.scope);
                }
                self.fences[index].delivered |= 1 << position;
            }
            let fence = self.fences[index];
            let full = if fence.count >= u8::BITS as u8 {
                u8::MAX
            } else {
                (1u8 << fence.count) - 1
            };
            if fence.delivered == full {
                self.fences.swap_remove(index);
            }
        }
    }
}
