use kithara_platform::time::{Duration, Instant};

use super::IndexPress;
use crate::{
    atoms::{button::VisualState, painter::IndexedVisual},
    interact::{
        Hit, Input, Key, Outcome, PointerButton, PointerInput, PointerOwnership, PointerPhase,
        recognizers::{DoubleClick, HeldKeys, click},
    },
    render::{ArtFrame, ControlAction},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PressTarget {
    Child,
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
    focus: Option<Box<str>>,
    held: Option<(Box<str>, Hit)>,
    keys: HeldKeys,
    clicks: DoubleClick,
    double: bool,
    #[field(get = is_pressed, vis = "pub(crate)", copy)]
    pressed: bool,
}

impl Press {
    pub(crate) fn artwork(
        &mut self,
        frame: &ArtFrame,
        index: &mut IndexPress,
        input: Input<'_>,
        hit: &Hit,
        has_focus: bool,
    ) -> Option<Outcome<ControlAction>> {
        let held = self.held.is_some();
        if frame.disabled {
            *self = Self::default();
            *index = IndexPress::default();
            return Some(if held {
                Outcome::IGNORED.with_ownership(PointerOwnership::Release)
            } else {
                Outcome::IGNORED
            });
        }
        let Input::Pointer(pointer) = input else {
            return self.artwork_key(frame, input, has_focus, held);
        };
        if pointer.phase == PointerPhase::Cancel {
            self.reset_clicks();
        }
        if let Some((key, position)) = &mut self.held {
            *position = *hit;
            index.pressed_origin = frame.control.index_of(key);
            if matches!(
                pointer.phase,
                PointerPhase::Up
                    | PointerPhase::DoubleClick
                    | PointerPhase::Leave
                    | PointerPhase::Cancel
            ) {
                self.held = None;
                if index.pressed_origin.is_none() {
                    return Some(Outcome::captured().with_ownership(PointerOwnership::Release));
                }
            }
        }
        match pointer.phase {
            PointerPhase::Down => {
                return self.artwork_down(frame, pointer, hit);
            }
            PointerPhase::Leave => self.double = false,
            PointerPhase::Up | PointerPhase::DoubleClick if std::mem::take(&mut self.double) => {
                return Some(Outcome::set(ControlAction::DoubleActivate));
            }
            _ => {}
        }
        None
    }

    fn artwork_down(
        &mut self,
        frame: &ArtFrame,
        pointer: PointerInput,
        hit: &Hit,
    ) -> Option<Outcome<ControlAction>> {
        let at = hit
            .inside()
            .and_then(|at| frame.index_at(hit.area(), at).map(|index| (at, index)));
        self.focus_item(frame, at.map(|(_, index)| index));
        let (at, item) = at?;
        if frame.control.keyed && pointer.presses_primary() {
            self.held = Some((frame.control.items()[item].key.as_str().into(), *hit));
        }
        if pointer.button == Some(PointerButton::Secondary) && frame.control.presses.secondary {
            return Some(Outcome::set(ControlAction::SecondaryActivate));
        }
        self.double = frame.control.presses.double
            && pointer.presses_primary()
            && self.clicks.register(at, Instant::now());
        None
    }

    fn artwork_key(
        &mut self,
        frame: &ArtFrame,
        input: Input<'_>,
        has_focus: bool,
        held: bool,
    ) -> Option<Outcome<ControlAction>> {
        if !frame.control.presses.keys || (!has_focus && self.focus.is_none()) {
            return None;
        }
        let repeats = self.keys.repeats(input);
        let Input::KeyPressed { key, .. } = input else {
            return None;
        };
        if matches!(key, Key::Enter | Key::Space) && !click::is_key(input) {
            return Some(Outcome::IGNORED);
        }
        if repeats {
            return Some(Outcome::captured());
        }
        let action = frame.key_action(key, self.focus.as_deref())?;
        self.reset_clicks();
        if !held && let ControlAction::Text(key) = &action {
            self.focus = Some(key.as_str().into());
        }
        Some(Outcome::set(action))
    }

    pub(crate) fn clear_focus(&mut self) {
        self.focus = None;
        self.keys = HeldKeys::default();
    }

    fn focus_item(&mut self, frame: &ArtFrame, index: Option<usize>) {
        if let Some(index) = index.filter(|_| frame.control.presses.keys) {
            self.focus = Some(frame.control.items()[index].key.as_str().into());
        } else {
            self.clear_focus();
        }
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn focused(&self, frame: &ArtFrame) -> Option<usize> {
        frame.control.index_of(self.focus.as_deref()?)
    }

    /// Records where the pointer is relative to the control, answering whether
    /// that changed the picture.
    pub(crate) fn hover(&mut self, hovered: bool) -> bool {
        std::mem::replace(&mut self.hovered, hovered) != hovered
    }

    pub(crate) fn indexed_visual(
        &self,
        index: &IndexPress,
        frame: Option<&ArtFrame>,
    ) -> IndexedVisual {
        let (Some((key, hit)), Some(frame)) = (&self.held, frame) else {
            return index.visual();
        };
        IndexedVisual {
            pressed_origin: frame.control.index_of(key),
            hovered: hit.inside().and_then(|at| frame.index_at(hit.area(), at)),
        }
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

    fn reset_clicks(&mut self) {
        self.double = false;
        self.clicks = DoubleClick::default();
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
