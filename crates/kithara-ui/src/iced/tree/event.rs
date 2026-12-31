use std::any::Any;

use iced::{
    Element, Event, Rectangle,
    advanced::{
        Shell,
        widget::{self, Operation, Tree},
    },
    mouse::{Button, Cursor, Event as MouseEvent},
    time::Instant,
    widget::canvas::Action,
    window::{Event as WindowEvent, RedrawRequest},
};
use kithara_platform::{sync::Arc, time::Duration};

use crate::{
    engine::{Engine, EngineEvent},
    hosts::event::{carry_event, control_event, press_events},
    iced::immediate::{Retired, reconcile_captures},
    interact::{
        Input, MOUSE, Outcome, PointerButton, PointerInput, PointerPhase, PressEvent,
        PressKind::{Cancel, Down, Up},
        iced as iced_interact,
        recognizers::DragEvent,
    },
    render::{Carry, ControlAction, Published, WindowCommand},
    view::Routes,
};

/// Shared view contract: a built control renders itself into the event tree.
pub(crate) trait Widget<'a> {
    fn view(self) -> Element<'a, Published>;
}

pub(in crate::iced) fn publish_presses(
    mut events: Vec<(String, PressEvent)>,
    shell: &mut Shell<'_, Published>,
) {
    events.sort_by(|(a, x), (b, y)| (x.at, a).cmp(&(y.at, b)));
    for (key, event) in events {
        if matches!(event.kind, Down | Up | Cancel) {
            shell.request_redraw();
        }
        press_events(key, event, |e| shell.publish(e));
    }
}

pub(super) struct PressClock {
    now: Duration,
    pub(super) last: Option<Instant>,
    pub(super) deferred: Vec<(Event, Cursor, Option<Instant>)>,
    replaying: bool,
    /// Iced forwards uncaptured events after the overlay batch.
    forwarded: usize,
    bubbling: bool,
    routes: Arc<Routes>,
}

impl PressClock {
    pub(super) fn new(now: Duration, routes: &Arc<Routes>) -> Self {
        Self {
            now,
            routes: Arc::clone(routes),
            last: None,
            deferred: Vec::new(),
            replaying: false,
            forwarded: 0,
            bubbling: false,
        }
    }

    pub(super) fn advance(&mut self, event: &Event, overlay: bool) {
        if overlay && std::mem::take(&mut self.bubbling) {
            return;
        }
        if !overlay && self.forwarded > 0 {
            self.forwarded -= 1;
            return;
        }
        if !self.replaying {
            self.step(match event {
                Event::Window(WindowEvent::RedrawRequested(at)) => *at,
                _ => Instant::now(),
            });
        }
    }

    pub(super) fn forward(&mut self, nested: bool) {
        self.bubbling = nested;
        self.forwarded += usize::from(!nested);
    }

    pub(super) fn reconcile(
        &mut self,
        child: &mut Tree,
        element: &Element<'_, Published>,
        (elapsed, routes): (Duration, &Arc<Routes>),
        pending: &mut Vec<Published>,
    ) -> Retired {
        self.replay(self.deferred.first().and_then(|entry| entry.2), elapsed);
        let replaced = !Arc::ptr_eq(&self.routes, routes);
        let mut due = Vec::new();
        let retired = reconcile_captures(child, element, self.now, replaced, &mut due);
        publish_presses(due, &mut Shell::new(pending));
        if replaced {
            pending.retain_mut(|e| self.routes.bind_expired(e));
            self.routes = Arc::clone(routes);
        }
        retired
    }

    pub(super) fn replay(&mut self, arrival: Option<Instant>, elapsed: Duration) {
        self.replaying = arrival.is_some();
        if let Some(at) = arrival {
            self.step(at);
        } else if elapsed > self.now {
            let step = elapsed.saturating_sub(self.now);
            self.now = elapsed;
            self.last = self.last.and_then(|last| last.checked_add(step));
        }
    }

    fn step(&mut self, at: Instant) {
        let last = self.last.unwrap_or(at);
        self.now = self.now.saturating_add(at.saturating_duration_since(last));
        self.last = Some(at.max(last));
    }

    pub(super) fn timers(
        &self,
        event: &Event,
        shell: &mut Shell<'_, Published>,
        after: bool,
        operate: impl FnOnce(&mut dyn Operation),
    ) {
        let mut timers = Timers {
            now: self.now,
            inclusive: after && matches!(event, Event::Window(WindowEvent::RedrawRequested(_))),
            blur: after && matches!(event, Event::Window(WindowEvent::Unfocused)),
            ..Timers::default()
        };
        operate(&mut timers);
        publish_presses(timers.events, shell);
        if after
            && let (Some(base), Some(at)) = (self.last, timers.next)
            && let Some(wake) = base.checked_add(at.saturating_sub(self.now))
        {
            shell.request_redraw_at(RedrawRequest::At(wake));
        }
    }
}

#[derive(Default)]
struct Timers {
    now: Duration,
    inclusive: bool,
    blur: bool,
    next: Option<Duration>,
    events: Vec<(String, PressEvent)>,
}

impl Operation for Timers {
    fn custom(&mut self, _: Option<&widget::Id>, _: Rectangle, state: &mut dyn Any) {
        let Some(engine) = state.downcast_mut::<Engine>() else {
            return;
        };
        engine.set_press_time(self.now);
        if self.blur {
            engine.retire_presses();
        }
        while let Some((at, path)) = engine.deadline() {
            if at > self.now || (at == self.now && !self.inclusive) {
                self.next = Some(self.next.map_or(at, |old| old.min(at)));
                break;
            }
            let key = path.to_owned();
            engine.fire_press(&key);
        }
        self.events.extend(engine.take_presses());
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        operate(self);
    }
}

pub(super) fn host_input(event: &Event, cursor: Cursor, menu_open: bool) -> Option<Input<'_>> {
    if menu_open {
        document_input(event, cursor)
    } else {
        iced_interact::input_at(event, cursor)
    }
}

pub(super) fn document_input(event: &Event, cursor: Cursor) -> Option<Input<'_>> {
    let (button, phase) = match event {
        Event::Mouse(MouseEvent::ButtonPressed(button)) => (button, PointerPhase::Down),
        Event::Mouse(MouseEvent::ButtonReleased(button)) => (button, PointerPhase::Up),
        _ => return iced_interact::input_at(event, cursor),
    };
    let button = match *button {
        Button::Left | Button::Right => {
            return iced_interact::input_at(event, cursor);
        }
        Button::Middle => PointerButton::Auxiliary,
        Button::Back => PointerButton::Back,
        Button::Forward => PointerButton::Forward,
        Button::Other(id) => PointerButton::Other(u32::from(id)),
    };
    Some(Input::Pointer(PointerInput::new(
        MOUSE,
        Some(button),
        phase,
        cursor.position().map(Into::into),
        1,
    )))
}

pub(super) fn captures_event(
    input: Option<Input<'_>>,
    answered: bool,
    scroll_answered: bool,
    control_pointer_answered: bool,
    pointer_captured: bool,
) -> bool {
    let routed_answered = answered
        && matches!(
            input,
            Some(
                Input::InputMethod(_)
                    | Input::KeyPressed { .. }
                    | Input::KeyReleased { .. }
                    | Input::Wheel(_)
            )
        );
    let pointer_retained = pointer_captured && matches!(input, Some(Input::Pointer(_)));
    scroll_answered || routed_answered || control_pointer_answered || pointer_retained
}

pub(super) fn control_pointer_answered(
    engine: &Engine,
    input: Input<'_>,
    path: &str,
    answered: bool,
) -> bool {
    answered
        && matches!(
            input,
            Input::Pointer(pointer)
                if matches!(pointer.phase, PointerPhase::Down | PointerPhase::Move | PointerPhase::Up)
        )
        && (engine.picker_snapshot(path).is_some() || engine.text_input_snapshot(path).is_some())
}

pub(super) fn pointer_down(input: Option<Input<'_>>) -> bool {
    matches!(input, Some(Input::Pointer(pointer)) if pointer.phase == PointerPhase::Down)
}

/// Carry a recognizer's verdict out to the toolkit. The recognizer decides
/// whether the gesture took the pointer; this only names the event it produced.
fn action<T>(outcome: Outcome<T>, event: impl FnOnce(T) -> Published) -> Option<Action<Published>> {
    let captured = outcome.is_captured();
    let Some(value) = outcome.value() else {
        return captured.then(Action::capture);
    };
    let published = Action::publish(event(value));
    Some(if captured {
        published.and_capture()
    } else {
        published
    })
}

pub(crate) fn publish(outcome: Outcome<Published>) -> Option<Action<Published>> {
    action(outcome, |event| event)
}

fn set_scalar(path: &str, value: f64) -> Published {
    control_event(path, ControlAction::SetScalar(value))
}

pub(crate) fn scalar(path: &str, outcome: Outcome<f64>) -> Option<Action<Published>> {
    action(outcome, |value| set_scalar(path, value))
}

pub(crate) fn step(path: &str, outcome: Outcome<ControlAction>) -> Option<Action<Published>> {
    action(outcome, |event| control_event(path, event))
}

pub(crate) fn activate(path: &str, outcome: Outcome<()>) -> Option<Action<Published>> {
    action(outcome, |()| control_event(path, ControlAction::Activate))
}

pub(crate) fn window(command: WindowCommand, outcome: Outcome<()>) -> Option<Action<Published>> {
    action(outcome, |()| Published::window(command))
}

pub(crate) fn index(path: &str, outcome: Outcome<usize>) -> Option<Action<Published>> {
    action(outcome, |index| {
        control_event(path, ControlAction::SelectIndex(index))
    })
}

pub(crate) fn engine(
    path: &str,
    child: Option<&str>,
    outcome: Outcome<EngineEvent>,
) -> Option<Action<Published>> {
    let captured = outcome.is_captured();
    match outcome.value() {
        Some(EngineEvent::Scalar(value)) => child.map_or_else(
            || scalar(path, typed_outcome(value, captured)),
            |child| Some(scalar_child(path, child, value)),
        ),
        Some(EngineEvent::Activate) => activate(path, typed_outcome((), captured)),
        Some(EngineEvent::SecondaryActivate) => step(
            path,
            typed_outcome(ControlAction::SecondaryActivate, captured),
        ),
        Some(EngineEvent::DoubleActivate) => {
            step(path, typed_outcome(ControlAction::DoubleActivate, captured))
        }
        Some(EngineEvent::Crossing(over)) => {
            carry(path, typed_outcome(Carry::Over(over), captured))
        }
        Some(EngineEvent::Index(selected)) => index(path, typed_outcome(selected, captured)),
        Some(EngineEvent::Drag { event, index }) => {
            drag(path, index, typed_outcome(event, captured))
        }
        Some(EngineEvent::Text(query)) => action(typed_outcome(query, captured), |query| {
            control_event(path, ControlAction::Text(query))
        }),
        None => captured.then(Action::capture),
    }
}

fn typed_outcome<T>(value: T, captured: bool) -> Outcome<T> {
    if captured {
        Outcome::set(value)
    } else {
        Outcome::observed(value)
    }
}

/// A value a control decides for itself, addressed under one of its own
/// endpoints rather than the one its gesture writes.
pub(crate) fn scalar_child(path: &str, child: &str, value: f64) -> Action<Published> {
    Action::publish(set_scalar(&format!("{path}/{child}"), value)).and_capture()
}

pub(crate) fn drag(
    path: &str,
    index: usize,
    outcome: Outcome<DragEvent>,
) -> Option<Action<Published>> {
    carry(
        path,
        outcome.map(|event| match event {
            DragEvent::Started => Carry::Start(index),
            DragEvent::Dropped => Carry::Drop,
        }),
    )
}

fn carry(path: &str, outcome: Outcome<Carry>) -> Option<Action<Published>> {
    action(outcome, |step| carry_event(path, step))
}

#[cfg(test)]
mod tests {
    use iced::{event, window::RedrawRequest};
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn an_engine_child_emission_binds_under_the_control_path() {
        let action = engine(
            "deck-a/wave",
            Some("loop_start"),
            Outcome::set(EngineEvent::Scalar(0.14)),
        )
        .expect("a child scalar emission must publish");

        assert_eq!(
            action.into_inner().0,
            Some(Published::Gesture {
                path: "deck-a/wave/loop_start".to_owned(),
                action: ControlAction::SetScalar(0.14),
            })
        );
    }

    #[kithara::test]
    fn an_engine_index_emission_binds_to_select_index() {
        let action = engine("cells/beat", None, Outcome::set(EngineEvent::Index(3)))
            .expect("an index emission must publish");

        assert_eq!(
            action.into_inner().0,
            Some(Published::Gesture {
                path: "cells/beat".to_owned(),
                action: ControlAction::SelectIndex(3),
            })
        );
    }

    #[kithara::test]
    fn an_engine_item_drag_uses_the_existing_index_binder() {
        let action = engine(
            "library/tracks",
            None,
            Outcome::observed(EngineEvent::Drag {
                event: DragEvent::Started,
                index: 3,
            }),
        )
        .expect("an item drag must publish through the existing binder");

        assert_eq!(
            action.into_inner().0,
            Some(Published::Carry {
                path: "library/tracks".to_owned(),
                step: Carry::Start(3),
            })
        );
    }

    #[kithara::test]
    fn engine_crossings_bind_to_uncaptured_drag_over_events() {
        for over in [true, false] {
            let action = engine(
                "deck-a/drop",
                None,
                Outcome::observed(EngineEvent::Crossing(over)),
            )
            .expect("a crossing must publish");

            assert_eq!(
                action.into_inner(),
                (
                    Some(Published::Carry {
                        path: "deck-a/drop".to_owned(),
                        step: Carry::Over(over),
                    }),
                    RedrawRequest::Wait,
                    event::Status::Ignored,
                )
            );
        }
    }
}
