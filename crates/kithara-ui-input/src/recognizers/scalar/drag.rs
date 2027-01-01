use kithara_platform::time::Instant;
use kithara_ui_draw::{Pt, Rect};
use num_traits::AsPrimitive;

use super::{
    super::{
        super::{CursorShape, Hit, Hover, Input, Key, Outcome, PointerInput, PointerPhase, Scroll},
        CurvedScalar, DoubleClick, HeldKeys, wheel,
    },
    curve::Sample,
};

/// How a pointer position becomes a value. A relative track counts travel
/// from the press, so the press arms it. An absolute track reads the
/// position directly and seeks there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Track {
    /// Vertical travel divided by `range` and added to `value`; up is positive.
    /// While Shift is held the travel is multiplied by `fine`, when it is set.
    RelativeVertical {
        range: f32,
        value: f32,
        fine: Option<f32>,
    },
    /// Horizontal travel over the area's width, scaled and *subtracted* from
    /// `value`. Content follows the pointer under a fixed playhead, so dragging
    /// right walks backward.
    RelativeHorizontal { scale: f32, value: f32 },
    /// Pixel travel scaled by `direction`, with width bounds.
    HorizontalPixels {
        minimum: f32,
        maximum: Option<f32>,
        direction: f32,
        value: f32,
    },
    /// The position normalized against the area's height, bottom at zero.
    AbsoluteVertical,
    /// The position normalized against the area's width.
    AbsoluteHorizontal,
    /// The position normalized against the area's width, once: the press seeks
    /// and never arms, so the pointer stays free for whoever wants it next.
    HorizontalClick,
}

impl Track {
    const fn arms(self) -> bool {
        !matches!(self, Self::HorizontalClick)
    }
}

#[derive(bon::Builder)]
pub struct Scalar {
    /// The reach of the detent on each side of the middle of the travel. Inside
    /// it an edit gives the exact middle, a step across the middle stops there,
    /// and the `0` key resets.
    detent: Option<f32>,
    hover: Hover,
    /// The value the arrow keys step from, and the step.
    keys: Option<WheelStep>,
    /// The value that the second press of a double click sets and, where the
    /// keys drive the control, Enter or Space.
    reset: Option<f32>,
    wheel: Option<WheelStep>,
    track: Track,
    #[builder(skip)]
    curve: Option<(CurvedScalar, f32)>,
}

/// Opt-in stepping by the wheel or the arrow keys: the current normalized value
/// plus the step.
#[derive(Clone, Copy)]
pub struct WheelStep {
    pub step: f32,
    pub value: f32,
}

#[derive(Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct ScalarState {
    double_click: DoubleClick,
    held: HeldKeys,
    owner: Option<PointerInput>,
    fine: bool,
    /// Whether the last input was a reset. The owner of the value reads it when
    /// the owner, and not the recognizer, knows the value to reset to.
    #[field(get = was_reset)]
    reset: bool,
    position: f32,
    /// The value the control last showed or published.
    shown: f32,
    value: f32,
    start_position: f32,
    start_value: f32,
    start_direction: f32,
    maximum: Option<f32>,
    wheel_accum: f32,
    sample: Sample,
}

impl ScalarState {
    fn arm(&mut self, position: f32, value: f32) {
        self.start_position = position;
        self.position = position;
        self.start_value = value;
        self.value = value;
    }

    /// Forgets the keys that are down, for a control that lost the keyboard.
    pub fn blur(&mut self) {
        self.held = HeldKeys::default();
    }

    pub fn cancel_pointer(&mut self) {
        self.owner = None;
        self.double_click = DoubleClick::default();
    }

    #[must_use]
    pub const fn captures_pointer(&self) -> bool {
        self.owner.is_some()
    }

    /// Counts the travel from here on at another speed, from the value the
    /// drag stands at.
    fn refine(&mut self, fine: bool) {
        if self.fine != fine {
            self.fine = fine;
            self.arm(self.position, self.value);
        }
    }

    /// A reset stops the drag until the next press.
    fn reset_to(&mut self, value: f32) -> Outcome {
        self.owner = None;
        self.reset = true;
        Outcome::set(value)
    }
}

impl Scalar {
    const MIDDLE: f32 = 0.5;

    /// Takes the hand to `next` and publishes what the control shows there. A
    /// hand that made no travel publishes nothing.
    fn carry(&self, state: &mut ScalarState, next: f32) -> Outcome {
        if std::mem::replace(&mut state.value, next) == next {
            return Outcome::captured();
        }
        moved(&mut state.shown, self.settled(next))
    }

    fn absolute(&self, state: &mut ScalarState, position: Pt, area: Rect) -> Outcome {
        let Some((spec, _)) = self.curve else {
            return seek_down(position, area);
        };
        let local = Pt {
            x: position.x - area.x,
            y: position.y - area.y,
        };
        let Some((sample, value)) = spec.drag(local, state.sample) else {
            return Outcome::IGNORED;
        };
        state.sample = sample;
        Outcome::set(value.as_())
    }

    #[must_use]
    pub fn cursor(&self, state: &ScalarState, hit: &Hit) -> CursorShape {
        self.hover.cursor(state.captures_pointer(), hit)
    }

    #[must_use]
    pub fn curved(hover: Hover, spec: CurvedScalar, current: f32) -> Self {
        Self {
            curve: Some((spec, current)),
            ..Self::builder()
                .hover(hover)
                .track(Track::AbsoluteVertical)
                .build()
        }
    }

    fn handle_pointer(
        &self,
        state: &mut ScalarState,
        pointer: PointerInput,
        hit: &Hit,
        now: Instant,
    ) -> Outcome {
        if state.owner.is_some_and(|down| !down.owns(pointer)) {
            return Outcome::IGNORED;
        }
        match (pointer.phase, pointer.at) {
            (PointerPhase::Down, _) => {
                let Some(position) = hit.inside() else {
                    return Outcome::IGNORED;
                };
                if let Some(value) = self.reset
                    && state.double_click.register(position, now)
                {
                    return state.reset_to(value);
                }
                if let Some((_, current)) = self.curve {
                    if !current.is_finite() || !position.x.is_finite() || !position.y.is_finite() {
                        return Outcome::IGNORED;
                    }
                    state.sample = (f64::from(current.clamp(0., 1.)), None);
                }
                let travel_position = pointer.at.unwrap_or(position);
                state.owner = self.track.arms().then_some(pointer);
                match self.track {
                    Track::RelativeVertical { value, .. } => {
                        state.arm(travel_position.y, value);
                        state.shown = value;
                        Outcome::captured()
                    }
                    Track::RelativeHorizontal { value, .. } => {
                        state.start_position = travel_position.x;
                        state.start_value = value;
                        Outcome::captured()
                    }
                    Track::HorizontalPixels {
                        value,
                        direction,
                        maximum,
                        ..
                    } => {
                        state.start_position = travel_position.x;
                        state.start_value = value;
                        state.start_direction = direction;
                        state.maximum = maximum;
                        Outcome::captured()
                    }
                    Track::AbsoluteVertical => self.absolute(state, position, hit.area()),
                    Track::AbsoluteHorizontal | Track::HorizontalClick => {
                        seek_across(position, hit.area())
                    }
                }
            }
            (PointerPhase::Move, Some(at)) if state.captures_pointer() => match self.track {
                Track::RelativeVertical { range, fine, .. } => {
                    let scale = fine.filter(|_| state.fine).unwrap_or(1.0);
                    let travel = (state.start_position - at.y) / range * scale;
                    state.position = at.y;
                    let next = (state.start_value + travel).clamp(0.0, 1.0);
                    self.carry(state, next)
                }
                Track::RelativeHorizontal { scale, .. } => {
                    let width = hit.area().w;
                    if width > 0.0 {
                        Outcome::set(
                            (state.start_value - (at.x - state.start_position) / width * scale)
                                .clamp(0.0, 1.0),
                        )
                    } else {
                        Outcome::IGNORED
                    }
                }
                Track::HorizontalPixels { minimum, .. } => {
                    let value = (state.start_value
                        + (at.x - state.start_position) * state.start_direction)
                        .max(minimum);
                    Outcome::set(state.maximum.map_or(value, |maximum| value.min(maximum)))
                }
                Track::AbsoluteVertical => hit.at().map_or(Outcome::IGNORED, |position| {
                    self.absolute(state, position, hit.area())
                }),
                Track::AbsoluteHorizontal | Track::HorizontalClick => {
                    hit.at().map_or(Outcome::IGNORED, |position| {
                        seek_across(position, hit.area())
                    })
                }
            },
            (PointerPhase::Up | PointerPhase::DoubleClick, _) if state.captures_pointer() => {
                state.owner = None;
                Outcome::captured()
            }
            (PointerPhase::Cancel, _) => {
                state.cancel_pointer();
                Outcome::IGNORED
            }
            _ => Outcome::IGNORED,
        }
    }

    pub fn on_input(
        &self,
        state: &mut ScalarState,
        input: Input<'_>,
        hit: &Hit,
        now: Instant,
    ) -> Outcome {
        state.reset = false;
        match input {
            Input::Pointer(p) => self.handle_pointer(state, p, hit, now),
            Input::Wheel(scroll) if hit.over() => self.on_wheel(state, scroll),
            Input::ModifiersChanged(modifiers)
                if matches!(self.track, Track::RelativeVertical { fine: Some(_), .. }) =>
            {
                state.refine(modifiers.shift());
                Outcome::IGNORED
            }
            Input::KeyPressed { .. } | Input::KeyReleased { .. } => self.on_key(state, input),
            Input::InputMethod(_) | Input::ModifiersChanged(_) | Input::Wheel(_) => {
                Outcome::IGNORED
            }
        }
    }

    /// A key is a command of its own, so it ends the click series before it.
    fn on_key(&self, state: &mut ScalarState, input: Input<'_>) -> Outcome {
        let repeats = state.held.repeats(input);
        let (Some(WheelStep { step, mut value }), Input::KeyPressed { key, modifiers, .. }) =
            (self.keys, input)
        else {
            return Outcome::IGNORED;
        };
        if !modifiers.is_plain() {
            return Outcome::IGNORED;
        }
        state.double_click = DoubleClick::default();
        let next = match key {
            Key::ArrowUp | Key::ArrowRight => self.stepped(value, value + step),
            Key::ArrowDown | Key::ArrowLeft => self.stepped(value, value - step),
            Key::Home => 0.0,
            Key::End => 1.0,
            Key::Enter | Key::Space if repeats => return Outcome::captured(),
            Key::Enter | Key::Space => {
                return self
                    .reset
                    .map_or(Outcome::IGNORED, |value| state.reset_to(value));
            }
            Key::Character { text: "0", .. } if self.detent.is_some() => {
                return self
                    .reset
                    .map_or(Outcome::IGNORED, |value| state.reset_to(value));
            }
            _ => return Outcome::IGNORED,
        };
        let next = next.clamp(0.0, 1.0);
        self.rebase(state, next);
        moved(&mut value, next)
    }

    fn rebase(&self, state: &mut ScalarState, next: f32) {
        if state.captures_pointer() && matches!(self.track, Track::RelativeVertical { .. }) {
            state.arm(state.position, next);
            state.shown = next;
        }
    }

    /// A wheel edit steps the value and, where a detent is set, counts the
    /// travel of an active drag from here on.
    fn on_wheel(&self, state: &mut ScalarState, scroll: Scroll) -> Outcome {
        let Some(wheel) = self.wheel else {
            return Outcome::IGNORED;
        };
        let steps = wheel::steps(&mut state.wheel_accum, scroll);
        if steps == 0.0 {
            return Outcome::captured();
        }
        let value = wheel.step.mul_add(steps, wheel.value);
        let next = self.stepped(wheel.value, value).clamp(0.0, 1.0);
        if self.detent.is_some() {
            self.rebase(state, next);
        }
        Outcome::set(next)
    }

    /// The value an edit gives where it lands on `value`.
    fn settled(&self, value: f32) -> f32 {
        match self.detent {
            Some(detent) if (value - Self::MIDDLE).abs() + f32::EPSILON < detent => Self::MIDDLE,
            _ => value,
        }
    }

    /// The value a discrete step gives, which stops at a detent it crosses.
    fn stepped(&self, from: f32, to: f32) -> f32 {
        let crossed = (from - Self::MIDDLE) * (to - Self::MIDDLE) < 0.0;
        if self.detent.is_some() && crossed {
            Self::MIDDLE
        } else {
            self.settled(to)
        }
    }
}

/// An edit that leaves the value where it stands writes nothing.
fn moved(value: &mut f32, next: f32) -> Outcome {
    if std::mem::replace(value, next) == next {
        Outcome::captured()
    } else {
        Outcome::set(next)
    }
}

fn seek_down(position: Pt, area: Rect) -> Outcome {
    (area.h > 0.0)
        .then(|| (1.0 - (position.y - area.y) / area.h).clamp(0.0, 1.0))
        .map_or(Outcome::IGNORED, Outcome::set)
}

fn seek_across(position: Pt, area: Rect) -> Outcome {
    (area.w > 0.0)
        .then(|| ((position.x - area.x) / area.w).clamp(0.0, 1.0))
        .map_or(Outcome::IGNORED, Outcome::set)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{MOUSE, PointerButton, Scroll};

    fn dial(detent: Option<f32>) -> Scalar {
        Scalar {
            curve: None,
            detent,
            hover: Hover::new(CursorShape::None),
            keys: None,
            reset: None,
            wheel: Some(WheelStep {
                step: 0.05,
                value: 0.5,
            }),
            track: Track::RelativeVertical {
                range: 100.0,
                value: 0.5,
                fine: None,
            },
        }
    }

    fn hit(at: f32) -> Hit {
        Hit::new(
            Some(Pt { x: 10.0, y: at }),
            Rect {
                x: 0.0,
                y: 0.0,
                w: 20.0,
                h: 100.0,
            },
        )
    }

    fn pointer(phase: PointerPhase, at: f32) -> Input<'static> {
        Input::Pointer(PointerInput::new(
            MOUSE,
            Some(PointerButton::Primary),
            phase,
            Some(Pt { x: 10.0, y: at }),
            1,
        ))
    }

    #[kithara::test]
    fn a_wheel_edit_keeps_the_drag_of_a_knob_without_a_detent() {
        let recognizer = dial(None);
        let mut state = ScalarState::default();
        let _ = recognizer.on_input(
            &mut state,
            pointer(PointerPhase::Down, 50.0),
            &hit(50.0),
            Instant::now(),
        );
        let _ = recognizer.on_input(
            &mut state,
            pointer(PointerPhase::Move, 25.0),
            &hit(25.0),
            Instant::now(),
        );
        let _ = recognizer.on_input(
            &mut state,
            Input::Wheel(Scroll::lines(-1.0)),
            &hit(25.0),
            Instant::now(),
        );
        let after = recognizer
            .on_input(
                &mut state,
                pointer(PointerPhase::Move, 30.0),
                &hit(30.0),
                Instant::now(),
            )
            .value();

        assert!(
            after.is_some_and(|value| (value - 0.7).abs() < 1.0e-5),
            "the drag still counts from its press: {after:?}"
        );
    }

    #[kithara::test]
    fn a_wheel_edit_rebases_the_drag_of_a_detented_dial() {
        let recognizer = dial(Some(0.04));
        let mut state = ScalarState::default();
        let _ = recognizer.on_input(
            &mut state,
            pointer(PointerPhase::Down, 50.0),
            &hit(50.0),
            Instant::now(),
        );
        let wheel = recognizer
            .on_input(
                &mut state,
                Input::Wheel(Scroll::lines(-1.0)),
                &hit(50.0),
                Instant::now(),
            )
            .value();
        let Some(start) = wheel else {
            panic!("the wheel edits the value");
        };
        let after = recognizer
            .on_input(
                &mut state,
                pointer(PointerPhase::Move, 40.0),
                &hit(40.0),
                Instant::now(),
            )
            .value();
        let expected = recognizer.settled((start + 0.1).clamp(0.0, 1.0));

        assert!(
            after.is_some_and(|value| (value - expected).abs() < 1.0e-5),
            "the drag counts from the wheel edit: {after:?} instead of {expected}"
        );
    }
}
