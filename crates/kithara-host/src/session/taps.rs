use firewheel::node::NodeID;
use kithara_output::OutputGroup;

use crate::api::Tap;

pub(crate) enum TapSlot {
    Requested(OutputGroup),
    Installed(NodeID),
    Retiring(NodeID),
}

#[derive(Default)]
pub(crate) struct Taps {
    slots: Vec<(Tap, TapSlot)>,
}

impl Taps {
    pub(crate) fn clear_live(&mut self) {
        self.slots
            .retain(|(_, slot)| matches!(slot, TapSlot::Requested(_)));
    }

    pub(crate) fn keys(&self) -> Vec<Tap> {
        self.slots.iter().map(|(tap, _)| *tap).collect()
    }

    pub(crate) fn remove(&mut self, tap: Tap) -> Option<TapSlot> {
        let index = self.slots.iter().position(|(entry, _)| *entry == tap)?;
        Some(self.slots.remove(index).1)
    }

    pub(crate) fn set(&mut self, tap: Tap, value: TapSlot) {
        if let Some(slot) = self.slot_mut(tap) {
            *slot = value;
        } else {
            self.slots.push((tap, value));
        }
    }

    pub(crate) fn slot(&self, tap: Tap) -> Option<&TapSlot> {
        self.slots
            .iter()
            .find_map(|(entry, slot)| (*entry == tap).then_some(slot))
    }

    pub(crate) fn slot_mut(&mut self, tap: Tap) -> Option<&mut TapSlot> {
        self.slots
            .iter_mut()
            .find_map(|(entry, slot)| (*entry == tap).then_some(slot))
    }
}
