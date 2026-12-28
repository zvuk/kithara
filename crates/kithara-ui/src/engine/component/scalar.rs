use kithara_platform::time::Instant;

use super::retained::Component;
use crate::{
    draw::Rect,
    engine::model::{EngineEvent, Kind, KnobInput},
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
            owner_resets: false,
            state: ScalarState::default(),
        }
    }

    pub(super) fn knob(path: String, knob: KnobInput) -> Self {
        Self {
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
        if !self.state.captures_pointer() {
            self.current = next.current;
        }
        self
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
        let outcome = self.scalar.on_input(&mut self.state, input, hit, now);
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
        /// A key lands on the focused control and on no point.
        const NOWHERE: Hit = Hit::new(
            None,
            Rect {
                h: 0.0,
                w: 0.0,
                x: 0.0,
                y: 0.0,
            },
        );
        self.handle(input, &NOWHERE, None, Instant::now())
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
