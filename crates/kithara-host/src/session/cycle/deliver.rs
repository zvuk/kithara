use kithara_signal::{FrameCount, SessionFrame};

use super::{
    event::{CycleFault, OccurrenceId, ScheduledEvent},
    launch::lead_frames,
    runtime::{CycleRuntime, Slot},
};
use crate::consts::{CYCLE_DESTINATION_EVENTS, CYCLE_DESTINATION_RELEASES, CYCLE_MAX_CYCLES};

fn plan_block(
    slots: &[Slot],
    mask: u8,
    lead: FrameCount,
    end: SessionFrame,
    plan: &mut Vec<(usize, usize)>,
) -> Option<usize> {
    let mut cursors = [0usize; CYCLE_MAX_CYCLES];
    loop {
        let mut best = None;
        for (index, slot) in slots.iter().enumerate() {
            if slot.outputs & mask == 0 {
                continue;
            }
            let position = &mut cursors[index];
            while let Some(occurrence) = slot.outstanding.get(*position) {
                if occurrence.pending & mask == 0 {
                    *position += 1;
                    continue;
                }
                let dispatch = occurrence.target - lead;
                let key = (dispatch, slot.order, index);
                if dispatch < end && best.is_none_or(|leader| key < leader) {
                    best = Some(key);
                }
                break;
            }
        }
        let (_, _, index) = best?;
        if plan.len() == CYCLE_DESTINATION_EVENTS {
            return Some(index);
        }
        plan.push((index, cursors[index]));
        cursors[index] += 1;
    }
}

impl CycleRuntime {
    pub(super) fn deliver(&mut self, start: SessionFrame, end: SessionFrame) {
        self.plan_all(start, end);
        self.commit(end);
    }

    fn plan_all(&mut self, start: SessionFrame, end: SessionFrame) {
        loop {
            let mut overflow = None;
            for (i, output) in self.outputs.iter_mut().enumerate() {
                output.plan.clear();
                if let Some(binding) = output.binding {
                    let lead = lead_frames(binding.lead);
                    overflow = plan_block(&self.slots, 1 << i, lead, end, &mut output.plan);
                    if overflow.is_some() {
                        break;
                    }
                }
            }
            match overflow {
                Some(index) => self.fault(index, CycleFault::Capacity, start),
                None => return,
            }
        }
    }

    fn commit(&mut self, end: SessionFrame) {
        for (i, output) in self.outputs.iter_mut().enumerate() {
            let Some(binding) = output.binding else {
                continue;
            };
            let mask = 1u8 << i;
            let lead = lead_frames(binding.lead);
            for fence in self.fences.iter_mut().rev() {
                if fence.pending & mask == 0
                    || (!fence.immediate && fence.scope.frame - lead >= end)
                {
                    continue;
                }
                if output.releases.len() == CYCLE_DESTINATION_RELEASES {
                    break;
                }
                let mut scope = fence.scope;
                scope.generation = output.generation;
                output.releases.push(scope);
                fence.pending &= !mask;
            }
            for &(index, position) in &output.plan {
                let slot = &mut self.slots[index];
                let occurrence = &mut slot.outstanding[position];
                occurrence.pending &= !mask;
                output.scheduled.push(ScheduledEvent {
                    id: OccurrenceId {
                        cycle: slot.id,
                        revision: occurrence.revision,
                        iteration: occurrence.iteration,
                        ordinal: occurrence.ordinal,
                        generation: output.generation,
                    },
                    epoch: slot.epoch,
                    target_frame: occurrence.target,
                    dispatch_frame: occurrence.target - lead,
                    pairing: occurrence.pairing,
                    is_gated: occurrence.is_gated,
                    event: occurrence.event,
                });
            }
        }
        self.fences.retain(|fence| fence.pending != 0);
    }
}
