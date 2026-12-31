use kithara_platform::time::Duration;

use super::{CustomWidget, Repaint, Size2, SizeLimits, Surface, TextMeasurer, surface::Contact};
use crate::{
    draw::{DrawListBuilder, FillRule, Pt, Rect, Rgba, Verb},
    interact::{Hit, Input, Key, Outcome, PointerInput, PointerOwnership, PointerPhase},
    render::CustomSkin,
};

/// Target and normalized values. Cancel carries the restored pair.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum PairAction {
    Preview(u64, [f32; 2]),
    Commit(u64, [f32; 2]),
    Cancel(u64, [f32; 2]),
    Activate(u64),
}

/// One step changes only the named coordinate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Axis {
    First,
    Second,
}

/// One normalized reading and its keyboard step.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct AxisValue {
    pub target: u64,
    pub axis: Axis,
    pub name: &'static str,
    pub value: f32,
    committed: f32,
    pub step: f32,
    pub focused: bool,
}

struct Capture {
    contact: Contact,
    owner: PointerInput,
}

/// An absolute editor for two normalized values.
#[non_exhaustive]
pub struct TwoAxis {
    focus: Axis,
    repaint: Repaint,
    capture: Option<Capture>,
    surface: Surface,
    names: [&'static str; 2],
    accepted: [f32; 2],
    step: f32,
    target: u64,
}

impl TwoAxis {
    /// Each axis needs a name, a value in the unit interval and a positive step.
    #[must_use]
    pub fn new(
        target: u64,
        names: [&'static str; 2],
        values: [f32; 2],
        step: f32,
        surface: Surface,
    ) -> Option<Self> {
        (names.iter().all(|name| !name.trim().is_empty())
            && values.iter().all(|value| (0.0..=1.0).contains(value))
            && step > 0.0
            && step <= 1.0)
            .then_some(Self {
                focus: Axis::First,
                repaint: Repaint::None,
                capture: None,
                surface,
                names,
                accepted: values,
                step,
                target,
            })
    }

    #[must_use]
    pub fn axis(&self, axis: Axis) -> (&'static str, f32, bool) {
        let index = usize::from(axis == Axis::Second);
        (self.names[index], self.values()[index], self.focus == axis)
    }

    /// Draw the control in its current allocation and skin.
    pub fn draw(&self, list: &mut DrawListBuilder, bounds: Rect, skin: &CustomSkin) {
        const TRACK: Rgba = Rgba {
            r: 0.16,
            g: 0.19,
            b: 0.24,
            a: 1.0,
        };
        const INK: Rgba = Rgba {
            r: 0.3,
            g: 0.85,
            b: 0.95,
            a: 1.0,
        };

        let Some(area) = self.surface.area(bounds) else {
            return;
        };
        let track = skin.color("ground").unwrap_or(TRACK);
        let ink = skin.color("ink").unwrap_or(INK);
        if let Some(arc) = area.band {
            let point = |x, y| Pt {
                x: arc.pole.x + x,
                y: arc.pole.y + arc.half.sign() * y,
            };
            let edge = |x: f32, r: f32| {
                const TANGENT: f32 = 0.552_284_8;
                [
                    Verb::CurveTo {
                        first: point(x, r * TANGENT),
                        second: point(x * TANGENT, r),
                        to: point(0.0, r),
                    },
                    Verb::CurveTo {
                        first: point(-x * TANGENT, r),
                        second: point(-x, r * TANGENT),
                        to: point(-x, 0.0),
                    },
                ]
            };
            let [left, right] = edge(-arc.outer, arc.outer);
            let [back, end] = edge(arc.inner, arc.inner);
            let band = list.path(
                FillRule::NonZero,
                [
                    Verb::MoveTo(point(-arc.outer, 0.0)),
                    left,
                    right,
                    Verb::LineTo(point(arc.inner, 0.0)),
                    back,
                    end,
                    Verb::Close,
                ],
            );
            list.fill_path(band, track);
            if let Some(radius) = arc.center {
                list.fill_circle(arc.pole, radius, skin.color("center").unwrap_or(ink));
            }
        } else {
            list.fill_rect(area.work, track);
        }
        let handle = area.handle(self.values());
        list.fill_rounded_rect(handle, handle.w.min(handle.h) * 0.5, ink);
        let (w, h) = match self.focus {
            Axis::First => (handle.w * 0.6, handle.h * 0.2),
            Axis::Second => (handle.w * 0.2, handle.h * 0.6),
        };
        list.fill_rect(
            Rect {
                x: handle.x + (handle.w - w) * 0.5,
                y: handle.y + (handle.h - h) * 0.5,
                w,
                h,
            },
            track,
        );
    }

    /// The local handle rectangle, absent when the allocation cannot fit the surface.
    #[must_use]
    pub fn handle(&self, bounds: Rect) -> Option<Rect> {
        Some(self.surface.area(bounds)?.handle(self.values()))
    }

    fn key(&mut self, key: Key<'_>) -> Outcome<PairAction> {
        let delta = match key {
            Key::ArrowLeft | Key::ArrowUp => -self.step,
            Key::ArrowRight | Key::ArrowDown => self.step,
            Key::Space => {
                self.focus = match self.focus {
                    Axis::First => Axis::Second,
                    Axis::Second => Axis::First,
                };
                return Outcome::captured();
            }
            _ => return Outcome::IGNORED,
        };
        let value = &mut self.accepted[usize::from(self.focus == Axis::Second)];
        *value = (*value + delta).clamp(0.0, 1.0);
        Outcome::set(PairAction::Commit(self.target, self.accepted))
    }

    fn pointer(&mut self, pointer: PointerInput, hit: Hit) -> Outcome<PairAction> {
        let area = self.surface.area(hit.area());
        let Some(capture) = &mut self.capture else {
            if !pointer.presses_primary() {
                return Outcome::IGNORED;
            }
            let Some(contact) = hit
                .inside()
                .and_then(|at| area?.contact(at, self.accepted[0], false))
            else {
                return Outcome::IGNORED;
            };
            let action = match contact {
                Contact::Center => PairAction::Activate(self.target),
                Contact::Edit(pair) => PairAction::Preview(self.target, pair),
            };
            self.capture = Some(Capture {
                contact,
                owner: pointer,
            });
            return Outcome::set(action).with_ownership(PointerOwnership::Claim);
        };
        if !capture.owner.owns(pointer) {
            return Outcome::IGNORED;
        }
        let cancel = pointer.phase == PointerPhase::Cancel || area.is_none();
        let release = matches!(pointer.phase, PointerPhase::Up | PointerPhase::DoubleClick);
        let moved = matches!(
            pointer.phase,
            PointerPhase::Move | PointerPhase::MoveLongPress
        );
        let mut outcome = Outcome::captured();
        if let Contact::Edit(pair) = &mut capture.contact {
            if cancel {
                outcome = Outcome::set(PairAction::Cancel(self.target, self.accepted));
            } else if moved || release {
                if let Some(Contact::Edit(next)) =
                    hit.at().and_then(|at| area?.contact(at, pair[0], true))
                {
                    *pair = next;
                    outcome = Outcome::set(PairAction::Preview(self.target, next));
                }
                if release {
                    self.accepted = *pair;
                    outcome = Outcome::set(PairAction::Commit(self.target, *pair));
                }
            }
        }
        if cancel || release {
            self.capture = None;
            outcome = outcome.with_ownership(PointerOwnership::Release);
        }
        outcome
    }

    #[must_use]
    pub fn values(&self) -> [f32; 2] {
        match &self.capture {
            Some(Capture {
                contact: Contact::Edit(pair),
                ..
            }) => *pair,
            _ => self.accepted,
        }
    }
}

impl CustomWidget for TwoAxis {
    type Action = PairAction;

    fn axes(&self) -> Option<[AxisValue; 2]> {
        Some([Axis::First, Axis::Second].map(|axis| {
            let (name, value, focused) = self.axis(axis);
            AxisValue {
                committed: self.accepted[usize::from(axis == Axis::Second)],
                axis,
                name,
                value,
                focused,
                target: self.target,
                step: self.step,
            }
        }))
    }

    fn focus_axis(&mut self, axis: Axis) {
        if self.focus != axis {
            self.focus = axis;
            self.repaint = Repaint::NextFrame;
        }
    }

    fn frame(&mut self, _elapsed: Duration) -> Option<PairAction> {
        self.repaint = Repaint::None;
        None
    }

    fn hit_test(&self, hit: Hit) -> bool {
        hit.inside()
            .and_then(|at| {
                self.surface
                    .area(hit.area())?
                    .contact(at, self.accepted[0], false)
            })
            .is_some()
    }

    fn input(&mut self, input: Input<'_>, hit: Hit) -> Outcome<PairAction> {
        let outcome = match input {
            Input::Pointer(pointer) => self.pointer(pointer, hit),
            Input::KeyPressed {
                key: Key::Escape, ..
            } if self.capture.is_some() => self.pointer(PointerInput::cancel_every(), hit),
            Input::KeyPressed { key, .. }
                if self.capture.is_none() && self.surface.area(hit.area()).is_some() =>
            {
                self.key(key)
            }
            _ => Outcome::IGNORED,
        };
        if outcome.is_captured() {
            self.repaint = Repaint::NextFrame;
        }
        outcome
    }

    fn measure(&mut self, _text: &mut TextMeasurer<'_>, _limits: SizeLimits) -> Size2 {
        self.surface.size
    }

    fn paint(
        &mut self,
        list: &mut DrawListBuilder,
        _text: &mut TextMeasurer<'_>,
        bounds: Rect,
        skin: &CustomSkin,
    ) {
        self.draw(list, bounds, skin);
    }

    fn repaint(&self) -> Repaint {
        self.repaint
    }

    fn restore_axes(&mut self, axes: [AxisValue; 2]) {
        if axes.map(|axis| axis.name) == self.names
            && axes
                .iter()
                .all(|axis| axis.target == self.target && (0.0..=1.0).contains(&axis.committed))
        {
            self.accepted = axes.map(|axis| axis.committed);
        }
    }
}
