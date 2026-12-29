use super::super::{Hit, Input, Key, Outcome};

/// A press that lands on the control and asks it to act. There is no state
/// and nothing to configure. The press point is the whole gesture, so later
/// events change nothing, and cursor rules stay with [`Hover`].
///
/// [`Hover`]: super::super::Hover
#[must_use]
pub fn on_input(input: Input<'_>, hit: &Hit) -> Outcome<()> {
    match input {
        Input::Pointer(pointer) if pointer.presses_primary() && hit.over() => Outcome::set(()),
        crate::unhandled_input!() => Outcome::IGNORED,
    }
}

/// Whether this input presses the control that holds the keyboard: Enter or
/// Space without a command, control or alt modifier.
#[must_use]
pub fn is_key(input: Input<'_>) -> bool {
    matches!(
        input,
        Input::KeyPressed {
            key: Key::Enter | Key::Space,
            modifiers,
            ..
        } if modifiers.is_plain()
    )
}
