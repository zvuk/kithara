use kithara_ui_draw::{Pt, Rect};

use super::super::{CursorShape, Hit, Hover, Input, Outcome, PointerPhase};

/// Which end of a two-handled interval a gesture drives.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Edge {
    Min,
    Max,
}

/// A drag over an interval with a handle at each end.
///
/// The press picks the nearer handle and the gesture keeps it until release.
/// Re-deciding on each move would swap handles on crossing and fold the
/// interval. A tie goes to the lower handle, so the interval opens
/// downward from a press exactly between the two.
///
/// Handles are named instead of counted because each publishes under its
/// own endpoint. Numbered handles would force the host to map indices back
/// to existing names.
#[derive(Clone, Copy)]
pub struct Span {
    hover: Hover,
    max: f32,
    min: f32,
}

#[derive(Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct SpanState {
    held: Option<Edge>,
}

impl SpanState {
    pub fn cancel_pointer(&mut self) {
        self.held = None;
    }

    #[must_use]
    pub const fn captures_pointer(&self) -> bool {
        self.held.is_some()
    }
}

impl Span {
    #[must_use]
    pub const fn new(hover: Hover, min: f32, max: f32) -> Self {
        Self { hover, max, min }
    }

    #[must_use]
    pub fn cursor(&self, state: &SpanState, hit: &Hit) -> CursorShape {
        self.hover.cursor(state.captures_pointer(), hit)
    }

    /// Selects the closer edge. Focus breaks ties before declaration order.
    #[must_use]
    pub fn nearest(&self, value: f32, focus: Option<Edge>) -> Edge {
        let left = (value - self.min).abs();
        let right = (value - self.max).abs();
        if left == right {
            focus.unwrap_or(Edge::Min)
        } else if left < right {
            Edge::Min
        } else {
            Edge::Max
        }
    }

    pub fn on_input(
        &self,
        state: &mut SpanState,
        input: Input<'_>,
        hit: &Hit,
    ) -> Outcome<(Edge, f32)> {
        match input {
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Down => {
                let Some(position) = hit.inside() else {
                    return Outcome::IGNORED;
                };
                let Some(value) = across(position, hit.area()) else {
                    return Outcome::IGNORED;
                };
                let edge = self.nearest(value, None);
                state.held = Some(edge);
                Outcome::set((edge, value))
            }
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Move => {
                let Some(edge) = state.held else {
                    return Outcome::IGNORED;
                };
                hit.at()
                    .and_then(|position| across(position, hit.area()))
                    .map_or_else(Outcome::captured, |value| Outcome::set((edge, value)))
            }
            Input::Pointer(pointer)
                if matches!(pointer.phase, PointerPhase::Leave | PointerPhase::Up)
                    && state.held.is_some() =>
            {
                state.held = None;
                Outcome::captured()
            }
            Input::Pointer(pointer) if pointer.phase == PointerPhase::Cancel => {
                state.held = None;
                Outcome::IGNORED
            }
            crate::unhandled_input!() => Outcome::IGNORED,
        }
    }
}

/// Returns the position across the box, or nothing if width is zero. A
/// zero-pixel control has no value, and clamping to zero would invent one.
fn across(position: Pt, area: Rect) -> Option<f32> {
    (area.w > 0.0).then(|| ((position.x - area.x) / area.w).clamp(0.0, 1.0))
}
