use kithara::host::{FxParamChange, FxSlotAddress, FxSlotChange, FxSlotEdit, MasterFx};
use kithara_command::When;

use super::session::with_active;
use crate::{player::AudioPlayer, types::FfiError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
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
#[cfg_attr(feature = "uniffi", derive(uniffi::Enum))]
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
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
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

#[cfg_attr(feature = "uniffi", uniffi::export)]
impl AudioPlayer {
    /// Submit one atomic batch for the next session frame.
    /// # Errors
    /// Returns an error if the session is unavailable or refuses the batch.
    pub fn edit_master_slots(&self, edits: Vec<FfiMasterEdit>) -> Result<(), FfiError> {
        let changes = edits.into_iter().map(FxSlotChange::from).collect();
        with_active(|host| host.fx(When::Next, changes)).map_err(FfiError::from)
    }

    /// Read all assignable positions in signal order from one confirmed snapshot.
    /// # Errors
    /// Returns an error if the session or a processor is unavailable.
    pub fn master_slots(&self) -> Result<Vec<FfiMasterSlot>, FfiError> {
        let snapshot = with_active(|host| Ok(host.fx_snapshot()))?;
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

#[cfg(test)]
mod tests {
    use ::kithara::platform::{CancelScope, time::Duration};
    use kithara_test_utils::{kithara, wait_until_blocking};

    use super::*;
    use crate::{config::FfiPlayerConfig, mock};

    #[kithara::test(native)]
    fn master_edits_round_trip_through_the_active_session() {
        crate::native::session::mock::offline_master();
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("player");
        let scope = CancelScope::new(None);
        let mut cursor = 0;
        let mut confirm = |choice: Option<FfiMasterFx>, enabled: bool, controls: &[f64]| {
            wait_until_blocking(Duration::from_secs(2), "master edit", || {
                mock::render(cursor..cursor + 512, &scope.token()).expect("offline render");
                cursor += 512;
                let slots = player.master_slots().expect("confirmed positions");
                assert_eq!(slots.len(), 4);
                let current = &slots[0];
                current.choice == choice
                    && current.is_enabled == enabled
                    && current.controls == controls
            })
            .expect("confirmed master slot");
            let snapshot = with_active(|host| Ok(host.fx_snapshot())).expect("active session");
            let first = &snapshot.master()[0];
            assert_eq!(first.choice(), choice.map(MasterFx::from));
            let mut values: Vec<_> = first.params().map(|param| param.value()).collect();
            assert_eq!(values.pop(), choice.map(|_| f64::from(enabled)));
            assert_eq!(values, controls);
        };
        let glue = FfiMasterFx::Glue;
        let switch = |enabled| FfiMasterEdit::Switch { slot: 0, enabled };
        let select = |choice| FfiMasterEdit::Select { slot: 0, choice };
        let amount = |value| FfiMasterEdit::Control {
            slot: 0,
            choice: glue,
            index: 0,
            value,
        };
        player
            .edit_master_slots(vec![select(Some(glue)), amount(0.75), switch(true)])
            .expect("assign");
        confirm(Some(glue), true, &[0.75]);
        player
            .edit_master_slots(vec![switch(false)])
            .expect("bypass");
        confirm(Some(glue), false, &[0.75]);
        assert!(matches!(
            player.edit_master_slots(vec![switch(true), amount(1.5)]),
            Err(FfiError::InvalidArgument { .. })
        ));
        confirm(Some(glue), false, &[0.75]);
        player.edit_master_slots(vec![select(None)]).expect("clear");
        confirm(None, false, &[]);
        player
            .edit_master_slots(vec![select(Some(glue))])
            .expect("recall");
        confirm(Some(glue), false, &[0.75]);
    }
}
