use std::fmt;

use kithara_command::Seq;
use kithara_effects::{FxChoices, FxParamChange, FxParamDescriptor, FxSlotParam, MasterFx};

/// Where a session FX slot sits: in the rack every deck and shared send is
/// built from, or in the master chain. Each index starts at zero within its
/// target.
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

/// One manual edit addressed to a session FX slot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FxSlotChange {
    pub edit: FxSlotEdit,
    pub slot: FxSlotAddress,
}

impl FxSlotChange {
    /// Builds a change of parameter `index` on `slot` with a fixed processor.
    #[must_use]
    pub const fn new(slot: FxSlotAddress, index: usize, value: f64) -> Self {
        let edit = FxSlotEdit::Param(FxParamChange { index, value });
        Self { edit, slot }
    }
}

/// What a manual edit does to a session FX slot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FxSlotEdit {
    /// Sets a parameter of a slot with a fixed processor.
    Param(FxParamChange),
    /// Puts a processor in an assignable slot, or empties it for `None`. An
    /// occupied slot stays on or off as it is. An emptied slot is off. Every
    /// choice keeps its values.
    Select(Option<MasterFx>),
    /// Switches an assignable slot on or off. An empty slot stays off.
    Switch(bool),
    /// Sets a native parameter of one choice of an assignable slot, also
    /// while another processor stands there.
    Control(MasterFx, FxParamChange),
}

/// One manual edit resolved to a stable cell of a session FX slot.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct FxCellChange {
    pub change: FxParamChange,
    pub slot: FxSlotAddress,
}

impl FxCellChange {
    /// Builds a change of cell `index` on `slot`.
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
    #[error("FX {slot} does not offer that choice of processor")]
    UnsupportedChoice { slot: FxSlotAddress },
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

/// Published state of one session FX slot.
///
/// A slot with a fixed processor publishes all its parameters. An assignable
/// slot publishes its choice, and the native parameters of that choice alone
/// followed by Enabled.
#[derive(Clone, Debug, Default, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct FxSlotSnapshot {
    /// Every declared parameter in index order, with those of the choices
    /// that do not stand in the slot.
    #[field(get)]
    cells: Box<[FxSlotParamSnapshot]>,
    /// The layout of an assignable slot, also of one that offers nothing.
    pub(crate) choices: Option<FxChoices>,
}

impl FxSlotSnapshot {
    fn admit(&self, change: FxParamChange) -> f64 {
        match (&self.choices, self.cells.get(FxChoices::SELECTOR)) {
            (Some(_), Some(selector)) => FxChoices::admit(selector.value, change),
            _ => change.value,
        }
    }

    /// The processor that stands in the slot. A slot with a fixed processor
    /// or none in it answers `None`.
    #[must_use]
    pub fn choice(&self) -> Option<MasterFx> {
        let selector = self.cells.get(FxChoices::SELECTOR)?;
        self.choices.as_ref()?.at(selector.value)
    }

    /// The processors an assignable slot offers, in menu order.
    pub fn choices(&self) -> impl Iterator<Item = MasterFx> {
        self.choices.iter().flat_map(FxChoices::iter)
    }

    fn declared((params, choices): (Vec<FxSlotParam>, Option<FxChoices>)) -> Self {
        let param = |p: FxSlotParam| FxSlotParamSnapshot {
            descriptor: p.descriptor().clone(),
            authority: None,
            value: p.initial(),
        };
        Self {
            cells: params.into_iter().map(param).collect(),
            choices,
        }
    }

    /// Snapshot of parameter `index`, if this slot publishes it.
    #[must_use]
    pub fn parameter(&self, index: usize) -> Option<&FxSlotParamSnapshot> {
        self.params().nth(index)
    }

    /// The parameters the slot publishes. An empty slot publishes none.
    pub fn params(&self) -> impl Iterator<Item = &FxSlotParamSnapshot> {
        let shown = match (&self.choices, self.choice()) {
            (None, _) => [0..self.cells.len(), 0..0],
            (Some(_), None) => [0..0, 0..0],
            (Some(choices), Some(choice)) => [
                choices.controls(choice).unwrap_or_default(),
                FxChoices::ENABLED..FxChoices::ENABLED + 1,
            ],
        };
        let cells = shown.into_iter().flatten();
        cells.filter_map(|index| self.cells.get(index))
    }

    fn resolve(
        &self,
        slot: FxSlotAddress,
        edit: FxSlotEdit,
    ) -> Result<FxCellChange, FxSlotRefusal> {
        let unsupported = FxSlotRefusal::UnsupportedChoice { slot };
        let (index, cell, value) = match (edit, &self.choices) {
            (FxSlotEdit::Param(FxParamChange { index, value }), None) => {
                (index, Some(index), value)
            }
            (FxSlotEdit::Param(FxParamChange { index, value }), Some(_)) => (index, None, value),
            (_, None) => return Err(unsupported),
            (FxSlotEdit::Select(choice), Some(choices)) => {
                let selector = choices.selector(choice).ok_or(unsupported)?;
                (FxChoices::SELECTOR, Some(FxChoices::SELECTOR), selector)
            }
            (FxSlotEdit::Switch(on), Some(_)) => {
                (FxChoices::ENABLED, Some(FxChoices::ENABLED), f64::from(on))
            }
            (FxSlotEdit::Control(choice, FxParamChange { index, value }), Some(choices)) => {
                let mut controls = choices.controls(choice).ok_or(unsupported)?;
                (index, controls.nth(index), value)
            }
        };
        let declared = |cell: &usize| {
            let param = self.cells.get(*cell);
            param.is_some_and(|param| param.descriptor.contains(value))
        };
        cell.filter(declared)
            .map(|cell| FxCellChange::new(slot, cell, value))
            .ok_or(FxSlotRefusal::InvalidParam { slot, index })
    }

    fn restated_by(&self, negotiated: &Self) -> bool {
        let within = |(d, n): (&FxSlotParamSnapshot, &FxSlotParamSnapshot)| {
            d.descriptor == n.descriptor && d.descriptor.contains(n.value)
        };
        self.choices == negotiated.choices
            && self.cells.len() == negotiated.cells.len()
            && self.cells.iter().zip(&negotiated.cells).all(within)
    }
}

/// Published parameter snapshot and domain schema of the session FX slots,
/// grouped by target.
#[derive(Clone, Debug, Default, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct FxRackSnapshot {
    #[field(get)]
    rack: Box<[FxSlotSnapshot]>,
    #[field(get)]
    master: Box<[FxSlotSnapshot]>,
}

impl FxRackSnapshot {
    /// The declared parameters of the `rack` and `master` slots at their
    /// starting values. An assignable master slot also declares its choices.
    #[must_use]
    pub fn new<R, M>(rack: R, master: M) -> Self
    where
        R: IntoIterator<Item = Vec<FxSlotParam>>,
        M: IntoIterator<Item = (Vec<FxSlotParam>, Option<FxChoices>)>,
    {
        let rack = rack.into_iter().map(|params| (params, None));
        Self {
            rack: rack.map(FxSlotSnapshot::declared).collect(),
            master: master.into_iter().map(FxSlotSnapshot::declared).collect(),
        }
    }

    /// Updates one cell's confirmed value and root batch authority.
    pub fn apply(&mut self, FxCellChange { change, slot }: FxCellChange, authority: Option<Seq>) {
        let slot = match slot {
            FxSlotAddress::Rack(index) => self.rack.get_mut(index),
            FxSlotAddress::Master(index) => self.master.get_mut(index),
        };
        let Some(slot) = slot else {
            return;
        };
        let value = slot.admit(change);
        if let Some(cell) = slot.cells.get_mut(change.index) {
            (cell.value, cell.authority) = (value, authority);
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

    /// Checks a whole batch of edits and resolves it to cells.
    ///
    /// The last edit of a cell wins. The cells come in index order, so a
    /// selection precedes the switch of its slot.
    ///
    /// # Errors
    /// Returns [`FxSlotRefusal`] when a slot, choice or parameter is missing
    /// or a value lies outside its domain.
    pub fn resolve(&self, changes: &[FxSlotChange]) -> Result<Vec<FxCellChange>, FxSlotRefusal> {
        let mut cells: Vec<FxCellChange> = Vec::with_capacity(changes.len());
        for &FxSlotChange { edit, slot } in changes {
            let published = self.slot(slot).ok_or(FxSlotRefusal::MissingSlot { slot })?;
            let cleared = edit == FxSlotEdit::Select(None);
            let off = cleared.then(|| FxCellChange::new(slot, FxChoices::ENABLED, 0.0));
            for cell in [published.resolve(slot, edit)?].into_iter().chain(off) {
                let same = |set: &&mut FxCellChange| {
                    (set.slot, set.change.index) == (cell.slot, cell.change.index)
                };
                match cells.iter_mut().find(same) {
                    Some(set) => *set = cell,
                    None => cells.push(cell),
                }
            }
        }
        cells.sort_by_key(|cell| cell.change.index);
        Ok(cells)
    }

    /// Validates the starting values the slots negotiate at a sample rate
    /// against the declared schema.
    ///
    /// Each target must restate its declared slots in order.
    /// Each slot must restate its choices, and its parameters with matching
    /// descriptors and in-domain values.
    ///
    /// # Errors
    /// Returns [`FxSlotRefusal::NegotiatedMismatch`] for the first slot that has
    /// no counterpart, or whose negotiated choices or parameters differ, or
    /// start outside their declared domain.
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
