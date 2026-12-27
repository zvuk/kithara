use kithara_platform::time::Instant;

use super::{
    component::RetainedComponent,
    model::{Emission, EngineEvent, Target},
};
use crate::interact::{CursorShape, Input, Modifiers, Outcome, PointerInput, PointerPhase};

#[derive(Default)]
pub(crate) struct Router {
    focus: Option<String>,
    /// The focused component handled a key since the last press.
    keyed: bool,
    /// Each press and each active gesture receives the current modifiers.
    modifiers: Modifiers,
}

impl Router {
    fn blur(&mut self, components: &mut [RetainedComponent]) {
        self.keyed = false;
        if let Some(component) = self.focus.as_deref().and_then(|path| {
            components
                .iter_mut()
                .find(|component| component.path() == path && component.focusable())
        }) {
            component.blur();
        }
    }

    pub(crate) fn clear_focus(&mut self, components: &mut [RetainedComponent]) {
        self.blur(components);
        self.focus = None;
    }

    pub(super) fn cursor(components: &[RetainedComponent], targets: &[Target<'_>]) -> CursorShape {
        if let Some(component) = components
            .iter()
            .find(|component| component.captures_pointer())
        {
            return targets
                .iter()
                .find(|target| target.path == component.path())
                .map_or(CursorShape::None, |target| component.cursor(&target.hit));
        }

        targets
            .iter()
            .rev()
            .take_while(|target| !target.native || !target.hit.over())
            .filter_map(|target| {
                components
                    .iter()
                    .find(|component| component.path() == target.path)
                    .map(|component| component.cursor(&target.hit))
            })
            .find(|cursor| *cursor != CursorShape::None)
            .unwrap_or(CursorShape::None)
    }

    pub(super) fn focus(&mut self, path: &str) {
        self.focus = Some(path.to_owned());
    }

    fn focus_on_press(
        &mut self,
        components: &mut [RetainedComponent],
        input: Input<'_>,
        targets: &[Target<'_>],
    ) {
        if !matches!(
            input,
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Down
        ) {
            return;
        }
        self.keyed = false;
        let focus = targets.iter().rev().find_map(|target| {
            if !target.hit.over() {
                return None;
            }
            components
                .iter()
                .find(|component| component.path() == target.path && component.focusable())
                .map(|component| component.path().to_owned())
        });
        if self.focus != focus {
            self.clear_focus(components);
            self.focus = focus;
        }
    }

    pub(crate) fn focused_path(&self) -> Option<&str> {
        self.focus.as_deref()
    }

    pub(super) fn handle(
        &mut self,
        components: &mut [RetainedComponent],
        input: Input<'_>,
        targets: &[Target<'_>],
        now: Instant,
    ) -> Option<Emission> {
        if matches!(
            input,
            Input::InputMethod(_) | Input::KeyPressed { .. } | Input::KeyReleased { .. }
        ) {
            return self.handle_key(components, input);
        }
        if matches!(input, Input::Pointer(pointer) if pointer == PointerInput::cancel_every()) {
            self.blur(components);
            self.modifiers = Modifiers::default();
        }
        if let Input::ModifiersChanged(modifiers) = input {
            self.modifiers = modifiers;
        }
        if let Some(index) = components
            .iter()
            .position(RetainedComponent::captures_pointer)
        {
            self.focus_on_press(components, input, targets);
            return Self::handle_captured(&mut components[index], input, targets, now);
        }
        let press = match input {
            Input::ModifiersChanged(_) => return None,
            Input::Pointer(pointer) => pointer.phase == PointerPhase::Down,
            _ => false,
        };

        for target in targets.iter().rev() {
            let Some(target) = routed(target, targets, input) else {
                break;
            };
            let Some(component) = components
                .iter_mut()
                .find(|component| component.path() == target.path)
            else {
                continue;
            };
            if matches!(input, Input::Wheel(_))
                && target.hit.over()
                && matches!(component, RetainedComponent::Activation(_))
            {
                break;
            }
            if press {
                let held = Input::ModifiersChanged(self.modifiers);
                let _ = component.handle(held, &target.hit, target.index, now);
            }
            let (outcome, child) = component.handle(input, &target.hit, target.index, now);
            if outcome == Outcome::IGNORED {
                continue;
            }
            let result = emission(component.event_path().to_owned(), child, outcome);
            self.focus_on_press(components, input, std::slice::from_ref(target));
            return result;
        }
        self.focus_on_press(components, input, &[]);
        None
    }

    fn handle_captured(
        component: &mut RetainedComponent,
        input: Input<'_>,
        targets: &[Target<'_>],
        now: Instant,
    ) -> Option<Emission> {
        let target = targets
            .iter()
            .find(|target| target.path == component.path())?;
        let (outcome, child) = component.handle(input, &target.hit, target.index, now);
        emission(component.event_path().to_owned(), child, outcome)
    }

    fn handle_key(
        &mut self,
        components: &mut [RetainedComponent],
        input: Input<'_>,
    ) -> Option<Emission> {
        let path = self.focus.as_deref()?;
        let component = components
            .iter_mut()
            .find(|component| component.path() == path && component.focusable())?;
        let (outcome, child) = component.handle_key(input);
        self.keyed |= outcome.is_captured();
        emission(component.event_path().to_owned(), child, outcome)
    }

    pub(super) fn keyed_path(&self) -> Option<&str> {
        if self.keyed {
            self.focused_path()
        } else {
            None
        }
    }

    pub(super) fn reconcile(&mut self, components: &[RetainedComponent]) {
        let missing = self.focus.as_ref().is_some_and(|path| {
            !components
                .iter()
                .any(|component| component.path() == path && component.focusable())
        });
        if missing {
            self.focus = None;
        }
    }
}

fn emission(
    path: String,
    child: Option<&'static str>,
    outcome: Outcome<EngineEvent>,
) -> Option<Emission> {
    (outcome != Outcome::IGNORED).then_some(Emission {
        child,
        outcome,
        path,
    })
}

fn routed<'t, 'p>(
    target: &'t Target<'p>,
    targets: &'t [Target<'p>],
    input: Input<'_>,
) -> Option<&'t Target<'p>> {
    if !target.native || !target.hit.over() {
        return Some(target);
    }
    match input {
        Input::Wheel(_) => None,
        Input::Pointer(p) if p.phase == PointerPhase::Down => {
            targets.iter().find(|t| Some(t.path) == target.parent)
        }
        _ => Some(target),
    }
}
