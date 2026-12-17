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
        let change = FxParamChange { index, value };
        Self { change, slot }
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
    #[error("FX slot {slot} parameters at the negotiated rate disagree with the declared schema")]
    NegotiatedMismatch { slot: usize },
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

impl FromIterator<Vec<FxSlotParam>> for FxRackSnapshot {
    fn from_iter<I: IntoIterator<Item = Vec<FxSlotParam>>>(slots: I) -> Self {
        let param = |p: FxSlotParam| FxSlotParamSnapshot {
            descriptor: p.descriptor().clone(),
            authority: None,
            value: p.initial(),
        };
        let slot = |ps: Vec<FxSlotParam>| FxSlotSnapshot {
            params: ps.into_iter().map(param).collect(),
        };
        let slots = slots.into_iter().map(slot).collect();
        Self { slots }
    }
}

impl FxRackSnapshot {
    /// Updates one parameter's confirmed value and root batch authority.
    pub fn apply(&mut self, c: FxSlotChange, authority: Option<Seq>) {
        let Some(s) = self.slots.get_mut(c.slot) else {
            return;
        };
        if let Some(p) = s.params.get_mut(c.change.index) {
            (p.value, p.authority) = (c.change.value, authority);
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
        for &FxSlotChange { change, slot } in changes {
            let sl = &self.slots;
            let s = sl.get(slot).ok_or(FxSlotRefusal::MissingSlot { slot })?;
            let index = change.index;
            let ok = s
                .parameter(index)
                .is_some_and(|p| p.descriptor.contains(change.value));
            if !ok {
                return Err(FxSlotRefusal::InvalidParam { slot, index });
            }
        }
        Ok(())
    }

    /// Validates the starting values a rack negotiates at a sample rate against
    /// the declared schema.
    ///
    /// Every slot must restate its declared parameters in order, each with an
    /// equal descriptor and a starting value inside the declared domain.
    ///
    /// # Errors
    /// Returns [`FxSlotRefusal::MissingSlot`] when `defaults` covers fewer slots
    /// than this rack, and [`FxSlotRefusal::NegotiatedMismatch`] for the first
    /// slot whose negotiated parameters differ in count or descriptor, or start
    /// outside their declared domain.
    pub fn validate_defaults(&self, defaults: &FxRackSnapshot) -> Result<(), FxSlotRefusal> {
        for (slot, (declared, negotiated)) in self.slots.iter().zip(&defaults.slots).enumerate() {
            let same_count = declared.params.len() == negotiated.params.len();
            let within = |(d, n): (&FxSlotParamSnapshot, &FxSlotParamSnapshot)| {
                d.descriptor == n.descriptor && d.descriptor.contains(n.value)
            };
            if !same_count || !declared.params.iter().zip(&negotiated.params).all(within) {
                return Err(FxSlotRefusal::NegotiatedMismatch { slot });
            }
        }
        if defaults.slots.len() < self.slots.len() {
            return Err(FxSlotRefusal::MissingSlot {
                slot: defaults.slots.len(),
            });
        }
        Ok(())
    }

    /// Effective manual value of parameter `index` on `slot`, if both exist.
    #[must_use]
    pub fn value(&self, slot: usize, index: usize) -> Option<f64> {
        self.parameter(slot, index).map(FxSlotParamSnapshot::value)
    }
}
