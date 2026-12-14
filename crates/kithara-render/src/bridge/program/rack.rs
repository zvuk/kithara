use kithara_command::Seq;
use kithara_effects::{FxParamChange, FxParamDescriptor, FxSlotParam};

/// One manual parameter change addressed to a session FX rack slot.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct FxSlotChange {
    pub change: FxParamChange,
    pub slot: usize,
}

impl FxSlotChange {
    /// Builds a slot parameter change for `slot` parameter `index`.
    #[must_use]
    pub const fn new(slot: usize, index: usize, value: f64) -> Self {
        Self {
            change: FxParamChange { index, value },
            slot,
        }
    }
}

/// Refusal of an invalid session FX slot parameter batch before sending.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum FxSlotRefusal {
    #[error("FX slot {slot} is not in the session rack")]
    MissingSlot { slot: usize },
    #[error("FX slot {slot} rejected parameter {index}")]
    InvalidParam { slot: usize, index: usize },
}

/// Published state of one parameter on a session FX rack slot.
#[derive(Clone, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct FxSlotParamSnapshot {
    #[field(get)]
    descriptor: FxParamDescriptor,
    #[field(get, copy)]
    authority: Option<Seq>,
    #[field(get, copy)]
    value: f64,
}

/// Published parameter values of one session FX rack slot.
#[derive(Clone, Debug, Default, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct FxSlotSnapshot {
    #[field(get)]
    params: Box<[FxSlotParamSnapshot]>,
}

impl FxSlotSnapshot {
    /// Snapshot of parameter `index`, if declared by this slot.
    #[must_use]
    pub fn parameter(&self, index: usize) -> Option<&FxSlotParamSnapshot> {
        self.params.get(index)
    }
}

/// Published parameter snapshot and domain schema of the session FX rack.
#[derive(Clone, Debug, Default, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct FxRackSnapshot {
    #[field(get)]
    slots: Box<[FxSlotSnapshot]>,
}

impl FxRackSnapshot {
    /// Updates one parameter's confirmed value and root batch authority.
    pub fn apply(&mut self, change: FxSlotChange, authority: Option<Seq>) {
        if let Some(p) = self
            .slots
            .get_mut(change.slot)
            .and_then(|s| s.params.get_mut(change.change.index))
        {
            p.value = change.change.value;
            p.authority = authority;
        }
    }

    /// Builds the initial rack snapshot from each slot's declared parameters.
    #[must_use]
    pub fn from_slots(slots: Vec<Vec<FxSlotParam>>) -> Self {
        let to_param = |p: FxSlotParam| FxSlotParamSnapshot {
            descriptor: p.descriptor().clone(),
            authority: None,
            value: p.initial(),
        };
        let to_slot = |ps: Vec<FxSlotParam>| FxSlotSnapshot {
            params: ps.into_iter().map(to_param).collect(),
        };
        Self {
            slots: slots.into_iter().map(to_slot).collect(),
        }
    }

    /// Snapshot of parameter `index` on `slot`, if both exist.
    #[must_use]
    pub fn parameter(&self, slot: usize, index: usize) -> Option<&FxSlotParamSnapshot> {
        self.slots.get(slot)?.parameter(index)
    }

    /// Validates a whole batch of slot parameter changes against declared domains.
    ///
    /// # Errors
    /// Returns [`FxSlotRefusal`] when a slot or parameter is missing or out of domain.
    pub fn validate(&self, changes: &[FxSlotChange]) -> Result<(), FxSlotRefusal> {
        for e in changes {
            let slot = self
                .slots
                .get(e.slot)
                .ok_or(FxSlotRefusal::MissingSlot { slot: e.slot })?;
            if !slot
                .parameter(e.change.index)
                .is_some_and(|p| p.descriptor.contains(e.change.value))
            {
                return Err(FxSlotRefusal::InvalidParam {
                    slot: e.slot,
                    index: e.change.index,
                });
            }
        }
        Ok(())
    }

    /// Effective manual value of parameter `index` on `slot`, if both exist.
    #[must_use]
    pub fn value(&self, slot: usize, index: usize) -> Option<f64> {
        self.parameter(slot, index).map(FxSlotParamSnapshot::value)
    }
}
