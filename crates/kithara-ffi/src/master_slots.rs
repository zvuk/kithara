use kithara::host::{
    FxParamChange, FxParamMapping, FxParamUnit, FxSlotAddress, FxSlotChange, FxSlotEdit,
    FxSlotParamSnapshot, MasterFx,
};

use crate::{player::AudioPlayer, types::FfiError, with_session};

#[derive(Clone, Copy, Debug, Eq, PartialEq, kithara_derive::Mirror)]
#[mirror(into = MasterFx)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Enum)
)]
#[non_exhaustive]
pub enum FfiMasterFx {
    Sub,
    Tone,
    Glue,
    Drive,
}

impl TryFrom<MasterFx> for FfiMasterFx {
    type Error = FfiError;

    fn try_from(choice: MasterFx) -> Result<Self, Self::Error> {
        match choice {
            MasterFx::Sub => Ok(Self::Sub),
            MasterFx::Tone => Ok(Self::Tone),
            MasterFx::Glue => Ok(Self::Glue),
            MasterFx::Drive => Ok(Self::Drive),
            _ => Err(FfiError::Internal {
                description: format!("unknown master processor {choice:?}"),
            }),
        }
    }
}

/// Slot and control indices start at zero. Select None to clear a position.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Enum)
)]
#[non_exhaustive]
pub enum FfiMasterEdit {
    Select {
        slot: u8,
        choice: Option<FfiMasterFx>,
    },
    Switch {
        slot: u8,
        enabled: bool,
    },
    Param {
        slot: u8,
        index: u8,
        value: f64,
    },
    Control {
        slot: u8,
        choice: FfiMasterFx,
        index: u8,
        value: f64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, kithara_derive::Mirror)]
#[mirror(from = FxParamMapping)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Enum)
)]
pub enum FfiMasterMapping {
    Linear,
    Log,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, kithara_derive::Mirror)]
#[mirror(from = FxParamUnit)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Enum)
)]
pub enum FfiMasterUnit {
    Ratio,
    Seconds,
    Frames,
    Hertz,
    Decibels,
}

/// A missing mapping indicates integral steps.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Record)
)]
#[non_exhaustive]
pub struct FfiMasterParam {
    pub value: f64,
    pub min: f64,
    pub max: f64,
    pub unit: FfiMasterUnit,
    pub mapping: Option<FfiMasterMapping>,
}

impl From<&FxSlotParamSnapshot> for FfiMasterParam {
    fn from(param: &FxSlotParamSnapshot) -> Self {
        let domain = param.descriptor();
        Self {
            value: param.value(),
            min: *domain.range().start(),
            max: *domain.range().end(),
            unit: domain.unit().into(),
            mapping: domain.mapping().map(Into::into),
        }
    }
}

/// Fixed slots have no choices. Empty assignable slots retain the menu.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Record)
)]
#[non_exhaustive]
pub struct FfiMasterSlot {
    pub choices: Vec<FfiMasterFx>,
    pub choice: Option<FfiMasterFx>,
    pub params: Vec<FfiMasterParam>,
}

impl From<FfiMasterEdit> for FxSlotChange {
    fn from(change: FfiMasterEdit) -> Self {
        let (slot, edit) = match change {
            FfiMasterEdit::Select { slot, choice } => {
                (slot, FxSlotEdit::Select(choice.map(MasterFx::from)))
            }
            FfiMasterEdit::Switch { slot, enabled } => (slot, FxSlotEdit::Switch(enabled)),
            FfiMasterEdit::Param { slot, index, value } => (
                slot,
                FxSlotEdit::Param(FxParamChange {
                    index: usize::from(index),
                    value,
                }),
            ),
            FfiMasterEdit::Control {
                slot,
                choice,
                index,
                value,
            } => (
                slot,
                FxSlotEdit::Control(
                    choice.into(),
                    FxParamChange {
                        index: usize::from(index),
                        value,
                    },
                ),
            ),
        };
        Self {
            slot: FxSlotAddress::Master(usize::from(slot)),
            edit,
        }
    }
}

#[cfg_attr(all(feature = "uniffi", not(target_arch = "wasm32")), uniffi::export)]
impl AudioPlayer {
    /// Read all master slots in signal order from one confirmed snapshot.
    /// # Errors
    /// Returns an error if the session or a processor is unavailable.
    pub fn master_slots(&self) -> Result<Vec<FfiMasterSlot>, FfiError> {
        let snapshot = with_session(|host| Ok(host.fx_snapshot()))?;
        snapshot
            .master()
            .iter()
            .map(|slot| {
                Ok(FfiMasterSlot {
                    choices: slot
                        .choices()
                        .map(FfiMasterFx::try_from)
                        .collect::<Result<_, _>>()?,
                    choice: slot.choice().map(FfiMasterFx::try_from).transpose()?,
                    params: slot.params().map(FfiMasterParam::from).collect(),
                })
            })
            .collect()
    }
}
