use std::fmt;

use kithara_command::Seq;
use kithara_effects::{FxParamChange, FxParamDescriptor, FxSlotParam};

/// Where a session FX slot sits: in the rack every deck and shared send is
/// built from, or in the fixed master chain. Each index starts at zero
/// within its target.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum FxSlotAddress {
    Rack(usize),
    Master(usize),
}

impl fmt::Display for FxSlotAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rack(index) => write!(formatter, "rack slot {index}"),
            Self::Master(index) => write!(formatter, "master slot {index}"),
        }
    }
}

/// One manual parameter change addressed to a session FX slot.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct FxSlotChange {
    pub change: FxParamChange,
    pub slot: FxSlotAddress,
}

impl FxSlotChange {
    /// Builds a change of parameter `index` on `slot`.
    #[must_use]
    pub const fn new(slot: FxSlotAddress, index: usize, value: f64) -> Self {
        let change = FxParamChange { index, value };
        Self { change, slot }
    }
}

/// Refusal of an invalid session FX slot parameter batch before sending.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum FxSlotRefusal {
    #[error("FX {slot} is not in the session")]
    MissingSlot { slot: FxSlotAddress },
    #[error("FX {slot} rejected parameter {index}")]
    InvalidParam { slot: FxSlotAddress, index: usize },
    #[error("FX {slot} parameters at the negotiated rate disagree with the declared schema")]
    NegotiatedMismatch { slot: FxSlotAddress },
}

/// Published state of one parameter on a session FX slot.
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

/// Published parameter values of one session FX slot.
#[derive(Clone, Debug, Default, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct FxSlotSnapshot {
    #[field(get)]
    params: Box<[FxSlotParamSnapshot]>,
}

impl FxSlotSnapshot {
    fn declared(params: Vec<FxSlotParam>) -> Self {
        let param = |p: FxSlotParam| FxSlotParamSnapshot {
            descriptor: p.descriptor().clone(),
            authority: None,
            value: p.initial(),
        };
        Self {
            params: params.into_iter().map(param).collect(),
        }
    }

    /// Snapshot of parameter `index`, if declared by this slot.
    #[must_use]
    pub fn parameter(&self, index: usize) -> Option<&FxSlotParamSnapshot> {
        self.params.get(index)
    }

    /// Whether `negotiated` restates every declared parameter in order, each
    /// with an equal descriptor and a value inside it.
    fn restated_by(&self, negotiated: &Self) -> bool {
        let within = |(d, n): (&FxSlotParamSnapshot, &FxSlotParamSnapshot)| {
            d.descriptor == n.descriptor && d.descriptor.contains(n.value)
        };
        self.params.len() == negotiated.params.len()
            && self.params.iter().zip(&negotiated.params).all(within)
    }
}

/// Published parameter snapshot and domain schema of the session FX slots,
/// grouped by target.
#[derive(Clone, Debug, Default, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct FxRackSnapshot {
    /// The rack slots, in rack order.
    #[field(get)]
    rack: Box<[FxSlotSnapshot]>,
    /// The master chain slots, in signal order.
    #[field(get)]
    master: Box<[FxSlotSnapshot]>,
}

impl FxRackSnapshot {
    /// The declared parameters of the `rack` and `master` slots at their starting values.
    #[must_use]
    pub fn new<R, M>(rack: R, master: M) -> Self
    where
        R: IntoIterator<Item = Vec<FxSlotParam>>,
        M: IntoIterator<Item = Vec<FxSlotParam>>,
    {
        Self {
            rack: rack.into_iter().map(FxSlotSnapshot::declared).collect(),
            master: master.into_iter().map(FxSlotSnapshot::declared).collect(),
        }
    }

    /// Updates one parameter's confirmed value and root batch authority.
    pub fn apply(&mut self, c: FxSlotChange, authority: Option<Seq>) {
        let slot = match c.slot {
            FxSlotAddress::Rack(index) => self.rack.get_mut(index),
            FxSlotAddress::Master(index) => self.master.get_mut(index),
        };
        if let Some(p) = slot.and_then(|s| s.params.get_mut(c.change.index)) {
            (p.value, p.authority) = (c.change.value, authority);
        }
    }

    /// Snapshot of parameter `index` on `slot`, if both exist.
    #[must_use]
    pub fn parameter(&self, slot: FxSlotAddress, index: usize) -> Option<&FxSlotParamSnapshot> {
        self.slot(slot)?.parameter(index)
    }

    /// The slot at `address`, if its target holds it.
    #[must_use]
    pub fn slot(&self, address: FxSlotAddress) -> Option<&FxSlotSnapshot> {
        match address {
            FxSlotAddress::Rack(index) => self.rack.get(index),
            FxSlotAddress::Master(index) => self.master.get(index),
        }
    }

    /// Every slot with its address, the rack first.
    pub fn slots(&self) -> impl Iterator<Item = (FxSlotAddress, &FxSlotSnapshot)> {
        let rack = self.rack.iter().enumerate();
        let master = self.master.iter().enumerate();
        rack.map(|(index, slot)| (FxSlotAddress::Rack(index), slot))
            .chain(master.map(|(index, slot)| (FxSlotAddress::Master(index), slot)))
    }

    /// Validates a whole batch of slot parameter changes against declared domains.
    ///
    /// # Errors
    /// Returns [`FxSlotRefusal`] when a slot or parameter is missing or out of domain.
    pub fn validate(&self, changes: &[FxSlotChange]) -> Result<(), FxSlotRefusal> {
        for &FxSlotChange { change, slot } in changes {
            let s = self.slot(slot).ok_or(FxSlotRefusal::MissingSlot { slot })?;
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

    /// Validates the starting values the slots negotiate at a sample rate
    /// against the declared schema.
    ///
    /// Each target must restate its declared slots in order, every slot its
    /// parameters, each with an equal descriptor and a starting value inside
    /// the declared domain.
    ///
    /// # Errors
    /// Returns [`FxSlotRefusal::NegotiatedMismatch`] for the first slot that has
    /// no counterpart, or whose negotiated parameters differ in count or
    /// descriptor, or start outside their declared domain.
    pub fn validate_defaults(&self, defaults: &Self) -> Result<(), FxSlotRefusal> {
        restated(&self.rack, &defaults.rack, FxSlotAddress::Rack)?;
        restated(&self.master, &defaults.master, FxSlotAddress::Master)
    }

    /// Effective manual value of parameter `index` on `slot`, if both exist.
    #[must_use]
    pub fn value(&self, slot: FxSlotAddress, index: usize) -> Option<f64> {
        self.parameter(slot, index).map(FxSlotParamSnapshot::value)
    }
}

/// Refuses the first of the `declared` slots of one target, each found at
/// `address`, that `negotiated` does not restate.
fn restated(
    declared: &[FxSlotSnapshot],
    negotiated: &[FxSlotSnapshot],
    address: fn(usize) -> FxSlotAddress,
) -> Result<(), FxSlotRefusal> {
    let differs = declared
        .iter()
        .zip(negotiated)
        .position(|(d, n)| !d.restated_by(n));
    let missing =
        (declared.len() != negotiated.len()).then_some(declared.len().min(negotiated.len()));
    differs.or(missing).map_or(Ok(()), |slot| {
        Err(FxSlotRefusal::NegotiatedMismatch {
            slot: address(slot),
        })
    })
}
