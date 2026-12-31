use super::super::{Input, Key};

/// The press keys that are down, Enter and Space, each on its own.
///
/// A key that stays down repeats its press. Only the first press is a command.
#[derive(Default)]
pub struct HeldKeys {
    enter: bool,
    space: bool,
}

impl HeldKeys {
    /// Follows one input and answers whether it repeats a press key that is
    /// already down.
    pub fn repeats(&mut self, input: Input<'_>) -> bool {
        let (key, down) = match input {
            Input::KeyPressed { key, .. } => (key, true),
            Input::KeyReleased { key, .. } => (key, false),
            Input::InputMethod(_)
            | Input::ModifiersChanged(_)
            | Input::Pointer(_)
            | Input::Wheel(_) => return false,
        };
        let held = match key {
            Key::Enter => &mut self.enter,
            Key::Space => &mut self.space,
            _ => return false,
        };
        std::mem::replace(held, down) && down
    }
}
