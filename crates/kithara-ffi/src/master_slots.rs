use kithara::host::{FxParamChange, FxSlotAddress, FxSlotChange, FxSlotEdit, MasterFx};
use kithara_command::When;

use crate::{player::AudioPlayer, types::FfiError, with_session};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

impl From<FfiMasterFx> for MasterFx {
    fn from(choice: FfiMasterFx) -> Self {
        match choice {
            FfiMasterFx::Sub => Self::Sub,
            FfiMasterFx::Tone => Self::Tone,
            FfiMasterFx::Glue => Self::Glue,
            FfiMasterFx::Drive => Self::Drive,
        }
    }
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
    Control {
        slot: u8,
        choice: FfiMasterFx,
        index: u8,
        value: f64,
    },
}

/// Confirmed native controls in processor order. Empty positions have no controls.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Record)
)]
#[non_exhaustive]
pub struct FfiMasterSlot {
    pub choice: Option<FfiMasterFx>,
    pub is_enabled: bool,
    pub controls: Vec<f64>,
}

impl From<FfiMasterEdit> for FxSlotChange {
    fn from(change: FfiMasterEdit) -> Self {
        let (slot, edit) = match change {
            FfiMasterEdit::Select { slot, choice } => {
                (slot, FxSlotEdit::Select(choice.map(MasterFx::from)))
            }
            FfiMasterEdit::Switch { slot, enabled } => (slot, FxSlotEdit::Switch(enabled)),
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
    /// Submit one atomic batch for the next session frame.
    /// # Errors
    /// Returns an error if the session is unavailable or refuses the batch.
    pub fn edit_master_slots(&self, edits: Vec<FfiMasterEdit>) -> Result<(), FfiError> {
        let changes = edits.into_iter().map(FxSlotChange::from).collect();
        with_session(|host| host.fx(When::Next, changes)).map_err(FfiError::from)
    }

    /// Read all assignable positions in signal order from one confirmed snapshot.
    /// # Errors
    /// Returns an error if the session or a processor is unavailable.
    pub fn master_slots(&self) -> Result<Vec<FfiMasterSlot>, FfiError> {
        let snapshot = with_session(|host| Ok(host.fx_snapshot()))?;
        snapshot
            .master()
            .iter()
            .filter(|slot| slot.choices().next().is_some())
            .map(|slot| {
                let choice = slot.choice().map(FfiMasterFx::try_from).transpose()?;
                let mut controls: Vec<_> = slot.params().map(|param| param.value()).collect();
                let enabled = controls.pop() == Some(1.0);
                Ok(FfiMasterSlot {
                    choice,
                    is_enabled: enabled,
                    controls,
                })
            })
            .collect()
    }
}
