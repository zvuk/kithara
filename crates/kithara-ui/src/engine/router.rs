use kithara_platform::time::Instant;

use super::{
    component::RetainedComponent,
    model::{Emission, EngineEvent, Kind, Target},
};
use crate::interact::{
    CursorShape, Hit, Input, Key, Modifiers, Outcome, PointerInput, PointerPhase,
};

fn native_hit(target: &Target<'_>) -> bool {
    target.native && target.hit.over()
}

fn pointer_down(input: Input<'_>) -> bool {
    matches!(input, Input::Pointer(p) if p.phase == PointerPhase::Down)
}

#[derive(Default)]
pub(crate) struct Router {
    focus: Option<String>,
    choices: Option<usize>,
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

    /// What the control that holds the pointer writes when it loses the hand.
    fn cancel_captured(
        components: &mut [RetainedComponent],
        input: Input<'_>,
        now: Instant,
    ) -> Option<Emission> {
        let component = components.iter_mut().find(|c| c.captures_pointer())?;
        let (outcome, child) = component.handle(input, &Hit::NOWHERE, None, now);
        emission(component.event_path().to_owned(), child, outcome)
            .filter(|emission| emission.outcome.has_value())
    }

    pub(crate) fn clear_focus(&mut self, components: &mut [RetainedComponent]) {
        self.blur(components);
        self.focus = None;
        self.choices = None;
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
            .take_while(|target| !native_hit(target))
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

    pub(crate) fn focus_choices(&mut self, selected: &str, count: usize) {
        self.focus.get_or_insert_with(|| selected.to_owned());
        self.choices = Some(count);
    }

    fn focus_on_press(
        &mut self,
        components: &mut [RetainedComponent],
        input: Input<'_>,
        targets: &[Target<'_>],
    ) {
        if !pointer_down(input) {
            return;
        }
        self.keyed = false;
        let hit = targets.iter().rfind(|target| target.hit.over());
        let focus = hit.and_then(|target| {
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
            let given_back = Self::cancel_captured(components, input, now);
            self.blur(components);
            self.modifiers = Modifiers::default();
            for component in components {
                component.cancel_pointer();
            }
            return given_back;
        }
        if let Input::ModifiersChanged(modifiers) = input {
            self.modifiers = modifiers;
        }
        if let Some(index) = components
            .iter()
            .position(RetainedComponent::captures_pointer)
        {
            let held_press = pointer_down(input) && components[index].holds_selection();
            if !held_press {
                self.focus_on_press(components, input, targets);
            }
            let component = &mut components[index];
            let mut own = targets
                .iter()
                .filter(|target| target.path == component.path());
            let target = if held_press {
                own.rfind(|target| target.index.is_none() || target.hit.over())
            } else {
                own.next()
            }?;
            return Self::handle_captured(component, input, target, now);
        }
        if matches!(input, Input::ModifiersChanged(_)) {
            return None;
        }
        self.hit_test(components, input, targets, now)
    }

    fn handle_captured(
        component: &mut RetainedComponent,
        input: Input<'_>,
        target: &Target<'_>,
        now: Instant,
    ) -> Option<Emission> {
        let hit = match input {
            Input::Pointer(p) if p.phase == PointerPhase::Move && target.hit.at().is_none() => {
                Hit::new(p.at, target.hit.area())
            }
            _ => target.hit,
        };
        let (outcome, child) = component.handle(input, &hit, target.index, now);
        emission(component.event_path().to_owned(), child, outcome)
    }

    fn handle_key(
        &mut self,
        components: &mut [RetainedComponent],
        input: Input<'_>,
    ) -> Option<Emission> {
        let path = self.focus.as_deref()?;
        if self.choices == Some(components.len())
            && let Input::KeyPressed { key, modifiers, .. } = input
            && modifiers == Modifiers::default()
            && matches!(key, Key::ArrowUp | Key::ArrowDown)
        {
            let index = components.iter().position(|row| row.path() == path)?;
            let next = match key {
                Key::ArrowUp => index.saturating_sub(1),
                _ => (index + 1).min(components.len() - 1),
            };
            self.blur(components);
            let path = components[next].path();
            self.focus(path);
            self.keyed = true;
            return emission(path.to_owned(), None, Outcome::captured());
        }
        let component = components
            .iter_mut()
            .find(|component| component.path() == path && component.focusable())?;
        let (outcome, child) = component.handle_key(input);
        self.keyed |= outcome.is_captured();
        emission(component.event_path().to_owned(), child, outcome)
    }

    fn hit_test(
        &mut self,
        components: &mut [RetainedComponent],
        input: Input<'_>,
        targets: &[Target<'_>],
        now: Instant,
    ) -> Option<Emission> {
        let press = pointer_down(input);
        let targeting = press || matches!(input, Input::Wheel(_));
        for target in targets.iter().rev() {
            let target = if targeting && native_hit(target) {
                let Some(parent) = targets
                    .iter()
                    .find(|t| press && Some(t.path) == target.parent)
                else {
                    break;
                };
                parent
            } else {
                target
            };
            let Some(component) = components
                .iter_mut()
                .find(|component| component.path() == target.path)
            else {
                continue;
            };
            if press {
                let held = Input::ModifiersChanged(self.modifiers);
                let _ = component.handle(held, &target.hit, target.index, now);
            }
            let (outcome, child) = component.handle(input, &target.hit, target.index, now);
            if outcome == Outcome::IGNORED {
                if targeting && target.blocks {
                    self.focus_on_press(components, input, targets);
                    return None;
                }
                continue;
            }
            let dismissed = press
                && !target.hit.over()
                && component.kind() == Kind::Route
                && outcome.is_captured();
            let result = emission(component.event_path().to_owned(), child, outcome);
            if !dismissed {
                self.focus_on_press(components, input, std::slice::from_ref(target));
            }
            return result;
        }
        self.focus_on_press(components, input, &[]);
        None
    }

    pub(super) fn keyed_path(&self) -> Option<&str> {
        self.focused_path().filter(|_| self.keyed)
    }

    pub(super) fn reconcile(&mut self, components: &[RetainedComponent]) {
        let missing = self.focus.as_ref().is_some_and(|path| {
            !components
                .iter()
                .any(|component| component.path() == path && component.focusable())
        });
        if missing {
            self.focus = None;
            self.choices = None;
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
