use kithara_platform::time::Duration;

use crate::{
    atoms::button::VisualState,
    interact::{Hit, Input, PointerPhase},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PressTarget {
    Pending(u64),
    Held,
    Free,
}

impl PressTarget {
    pub(crate) fn hold(
        &mut self,
        elapsed: Duration,
        deadline: Option<Duration>,
        inclusive: bool,
    ) -> Option<u64> {
        let Self::Pending(key) = *self else {
            return None;
        };
        let limit = deadline?;
        if elapsed < limit || (!inclusive && elapsed == limit) {
            return None;
        }
        *self = Self::Held;
        Some(key)
    }

    pub(crate) fn take(&mut self) -> Option<u64> {
        let Self::Pending(key) = *self else {
            return None;
        };
        *self = Self::Free;
        Some(key)
    }
}

/// What the pointer is doing to a control right now, for the painters that draw
/// differently under it.
///
/// One tracker serves both hosts so hover and press rules live in one place.
/// The two fields update separately because hosts differ: retained hosts get
/// crossing out of band, while immediate hosts read it from the press input
/// stream.
#[derive(Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Press {
    hovered: bool,
    #[field(get = is_pressed, vis = "pub(crate)", copy)]
    pressed: bool,
}

impl Press {
    /// Records where the pointer is relative to the control, answering whether
    /// that changed the picture.
    pub(crate) fn hover(&mut self, hovered: bool) -> bool {
        std::mem::replace(&mut self.hovered, hovered) != hovered
    }

    /// Follows the pointer's button through one input, answering whether that
    /// changed the picture.
    pub(crate) fn press(&mut self, input: Input<'_>, hit: &Hit) -> bool {
        let Input::Pointer(pointer) = input else {
            return false;
        };
        let pressed = match pointer.phase {
            PointerPhase::Down => hit.over(),
            PointerPhase::Cancel
            | PointerPhase::DoubleClick
            | PointerPhase::Leave
            | PointerPhase::Up => false,
            PointerPhase::LongPress | PointerPhase::Move | PointerPhase::MoveLongPress => {
                self.pressed
            }
        };
        std::mem::replace(&mut self.pressed, pressed) != pressed
    }

    pub(crate) const fn visual(&self) -> VisualState {
        if self.pressed && self.hovered {
            VisualState::Pressed
        } else if self.hovered {
            VisualState::Hovered
        } else {
            VisualState::Idle
        }
    }
}
