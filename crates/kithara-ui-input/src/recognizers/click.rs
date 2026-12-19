use super::super::{Hit, Input, Outcome};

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
