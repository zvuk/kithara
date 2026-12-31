use kithara_platform::time::Instant;

use super::retained::Component;
use crate::{
    engine::model::{EngineEvent, Kind, KnobInput, SignedInput},
    interact::{
        CursorShape, Hit, Input, Outcome, PointerPhase,
        recognizers::{Scalar, ScalarState},
    },
};

pub(crate) struct ScalarComponent {
    kind: Kind,
    pub(crate) current: Option<f32>,
    drag_step: Option<f64>,
    owner_resets: bool,
    signed: Option<SignedInput>,
    /// The endpoint a signed dial turns.
    owner: Option<String>,
    /// The position before the first edit of the gesture under way.
    before: Option<f64>,
    scalar: Scalar,
    state: ScalarState,
    path: String,
}

impl ScalarComponent {
    pub(super) fn new(
        path: String,
        kind: Kind,
        scalar: Scalar,
        drag_step: Option<f64>,
        current: Option<f32>,
    ) -> Self {
        Self {
            path,
            kind,
            scalar,
            drag_step,
            current,
            before: None,
            owner: None,
            owner_resets: false,
            signed: None,
            state: ScalarState::default(),
        }
    }

    pub(super) fn knob(path: String, knob: KnobInput, owner: Option<String>) -> Self {
        Self {
            owner,
            signed: knob.signed,
            owner_resets: knob.owner_resets,
            ..Self::new(path, Kind::Knob, knob.scalar(), None, None)
        }
    }

    pub(super) fn reconcile(mut self, next: Self) -> Self {
        if self.kind != next.kind {
            return next;
        }
        self.path = next.path;
        self.scalar = next.scalar;
        self.drag_step = next.drag_step;
        self.owner_resets = next.owner_resets;
        self.signed = next.signed;
        if !self.state.captures_pointer() {
            self.current = next.current;
        }
        self
    }

    /// What a signed dial publishes. A primary press is a command of its own,
    /// and a cancelled gesture gives back the position its first edit found.
    fn turn(
        &mut self,
        signed: SignedInput,
        input: Input<'_>,
        held: bool,
        outcome: Outcome,
    ) -> Outcome<EngineEvent> {
        let holds = self.state.captures_pointer();
        if let Input::Pointer(pointer) = input {
            if pointer.phase == PointerPhase::Cancel && held && !holds {
                return self.before.take().map_or(Outcome::IGNORED, |position| {
                    Outcome::set(EngineEvent::Scalar(position))
                });
            }
            if pointer.phase == PointerPhase::Down {
                self.before = None;
                if signed.presses && holds {
                    return Outcome::set(EngineEvent::Activate);
                }
            }
        }
        if holds && outcome.has_value() {
            self.before.get_or_insert(signed.position);
        }
        outcome.map(|travel| EngineEvent::Scalar(SignedInput::position_at(travel)))
    }

    /// Whether the dial turned the same endpoint before.
    pub(super) fn turns(&self, owner: Option<&str>) -> bool {
        self.owner.as_deref() == owner
    }
}

impl Component for ScalarComponent {
    fn cursor(&self, hit: &Hit) -> CursorShape {
        self.scalar.cursor(&self.state, hit)
    }

    fn focusable(&self) -> bool {
        self.kind == Kind::Knob
    }

    fn handle(
        &mut self,
        input: Input<'_>,
        hit: &Hit,
        _index: Option<usize>,
        now: Instant,
    ) -> (Outcome<EngineEvent>, Option<&'static str>) {
        if self.kind == Kind::Knob
            && let Input::Pointer(pointer) = input
        {
            if pointer.is_other_button() {
                return (Outcome::IGNORED, None);
            }
            if pointer.phase == PointerPhase::Down && self.state.captures_pointer() {
                return (Outcome::captured(), None);
            }
        }
        let held = self.state.captures_pointer();
        let outcome = self.scalar.on_input(&mut self.state, input, hit, now);
        if let Some(signed) = self.signed {
            return (self.turn(signed, input, held, outcome), None);
        }
        if self.owner_resets && self.state.was_reset() {
            return (outcome.map(|_| EngineEvent::Activate), None);
        }
        if self.current.is_some()
            && let Some(value) = outcome.value()
        {
            self.current = Some(value);
        }
        (
            outcome.map(|value| EngineEvent::Scalar(scalar_value(input, value, self.drag_step))),
            None,
        )
    }

    fn handle_key(&mut self, input: Input<'_>) -> (Outcome<EngineEvent>, Option<&'static str>) {
        self.handle(input, &Hit::NOWHERE, None, Instant::now())
    }

    fn kind(&self) -> Kind {
        self.kind
    }

    fn path(&self) -> &str {
        &self.path
    }

    delegate::delegate! {
        to self.state {
            fn blur(&mut self);
            fn captures_pointer(&self) -> bool;
            fn cancel_pointer(&mut self);
        }
    }
}

pub(crate) fn scalar_value(input: Input<'_>, value: f32, drag_step: Option<f64>) -> f64 {
    let value = f64::from(value);
    if value == 0.0 || value == 1.0 {
        return value;
    }
    match (input, drag_step) {
        (Input::Pointer(pointer), Some(step))
            if matches!(pointer.phase, PointerPhase::Down | PointerPhase::Move) =>
        {
            ((value / step).round() * step).min(1.0)
        }
        _ => value,
    }
}
