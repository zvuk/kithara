use serde::{Deserialize, Serialize};

use crate::{
    consts,
    geom::{Pt, Transform},
    layout::GeometryError,
};

/// How an object is offset from the box its container placed it in.
///
/// Composed as `translate(position)`, `rotate(rotation)`, `scale(scale)`, and
/// `translate(-anchor)`, read right to left. Rotation pivots on the anchor
/// measured from the box corner. Defaults leave the object unchanged.
///
/// A pose moves the picture and its input mask together.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Pose {
    /// The point of the object that `position` places, from the box's corner.
    pub anchor: (f32, f32),
    /// Where the anchor lands, in the box the container placed.
    pub position: (f32, f32),
    /// Scale factors, `1.0` being unscaled.
    pub scale: (f32, f32),
    /// Clockwise rotation in degrees, because y grows downward on a screen.
    pub rotation: f32,
}

impl Default for Pose {
    fn default() -> Self {
        Self {
            position: (0.0, 0.0),
            anchor: (0.0, 0.0),
            scale: (1.0, 1.0),
            rotation: 0.0,
        }
    }
}

impl Pose {
    /// This pose a fraction of the way toward `to`.
    ///
    /// `phase` is clamped to `0.0..=1.0`, so a model that overshoots settles at
    /// `to` rather than flying past it. Every field travels, the rotation in
    /// degrees, which is what makes `0.0` to `360.0` one full turn rather than
    /// no turn at all.
    #[must_use]
    pub fn between(&self, to: &Self, phase: f32) -> Self {
        let phase = phase.clamp(0.0, 1.0);
        let travel = |from: f32, to: f32| {
            if from.is_sign_negative() == to.is_sign_negative() {
                (to - from).mul_add(phase, from)
            } else {
                (1.0 - phase).mul_add(from, phase * to)
            }
        };
        let pair = |from: (f32, f32), to: (f32, f32)| (travel(from.0, to.0), travel(from.1, to.1));
        Self {
            position: pair(self.position, to.position),
            anchor: pair(self.anchor, to.anchor),
            scale: pair(self.scale, to.scale),
            rotation: travel(self.rotation, to.rotation),
        }
    }

    /// Whether this leaves the object at its container position. Lets callers
    /// skip work and keeps object-free documents emitting the exact same list.
    #[must_use]
    pub fn is_still(&self) -> bool {
        *self == Self::default()
    }

    /// This pose as one transform, in the coordinates the box was handed in.
    #[must_use]
    pub fn matrix(&self) -> Transform {
        Transform::translate(Pt {
            x: -self.anchor.0,
            y: -self.anchor.1,
        })
        .then(Transform::scale(Pt {
            x: self.scale.0,
            y: self.scale.1,
        }))
        .then(self.turn())
        .then(Transform::translate(Pt {
            x: self.position.0 + self.anchor.0,
            y: self.position.1 + self.anchor.1,
        }))
    }

    fn turn(&self) -> Transform {
        let (sin, cos) = match self.rotation.rem_euclid(consts::FULL_TURN) {
            0.0 => return Transform::IDENTITY,
            consts::QUARTER_TURN => (1.0, 0.0),
            consts::HALF_TURN => (0.0, -1.0),
            consts::THREE_QUARTER_TURN => (-1.0, 0.0),
            _ => return Transform::rotate(self.rotation.to_radians()),
        };
        Transform {
            xx: cos,
            xy: -sin,
            yx: sin,
            yy: cos,
            ..Transform::IDENTITY
        }
    }

    /// Whether this does anything but move its object.
    ///
    /// A move applies to a whole subtree, because every box in it shifts by the
    /// same vector. A turn or a scale does not: each box would turn about its
    /// own corner.
    #[must_use]
    pub fn turns(&self) -> bool {
        self.rotation != 0.0 || self.scale != (1.0, 1.0)
    }

    fn validate(self, interactive: bool) -> Result<(), GeometryError> {
        for (value, field) in [
            (self.anchor.0, "transform.anchor.x"),
            (self.anchor.1, "transform.anchor.y"),
            (self.position.0, "transform.position.x"),
            (self.position.1, "transform.position.y"),
            (self.rotation, "transform.rotation"),
        ] {
            GeometryError::check(value.is_finite(), field)?;
        }
        let valid = |scale: f32| scale.is_finite() && (!interactive || scale != 0.0);
        GeometryError::check(valid(self.scale.0), "transform.scale.x")?;
        GeometryError::check(valid(self.scale.1), "transform.scale.y")?;
        GeometryError::check(!interactive || self.matrix().is_invertible(), "transform")
    }

    pub(crate) fn validate_track(
        self,
        to: Option<&Self>,
        interactive: bool,
    ) -> Result<(), GeometryError> {
        self.validate(interactive)?;
        if let Some(to) = to {
            to.validate(interactive)?;
            let peak = |a: f32, b: f32| f64::from(a.abs().max(b.abs()));
            let x = peak(self.anchor.0, to.anchor.0);
            let y = peak(self.anchor.1, to.anchor.1);
            let sx = peak(self.scale.0, to.scale.0);
            let sy = peak(self.scale.1, to.scale.1);
            let offset = (x + peak(self.position.0, to.position.0))
                .max(y + peak(self.position.1, to.position.1));
            GeometryError::check(offset + x * sx + y * sy <= f64::from(f32::MAX), "transform")?;
            GeometryError::check(
                !interactive || sx * sy <= f64::from(f32::MAX),
                "transform.scale",
            )?;
            if interactive {
                let same_side = |a: f32, b: f32| a.is_sign_negative() == b.is_sign_negative();
                GeometryError::check(same_side(self.scale.0, to.scale.0), "transform.scale.x")?;
                GeometryError::check(same_side(self.scale.1, to.scale.1), "transform.scale.y")?;
            }
        }
        Ok(())
    }
}

/// What an object does when it reaches the end of its track.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum Repeat {
    /// Travel once, and stay at the far pose.
    #[default]
    Once,
    /// Begin again from the near pose, without end.
    Loop,
    /// Travel back to the near pose and out again, without end.
    PingPong,
}

/// The curve a motion travels its track along.
///
/// Named curves match CSS cubic Beziers from `(0, 0)` to `(1, 1)`, using one
/// solver with named control points. `Cubic` passes explicit points to the same
/// solver.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[non_exhaustive]
pub enum Easing {
    #[default]
    Linear,
    /// Leaves slowly and arrives at speed.
    In,
    /// Leaves at speed and arrives slowly.
    Out,
    /// Leaves and arrives slowly, quickest in between.
    InOut,
    /// The two control points of an arbitrary CSS `cubic-bezier`.
    Cubic { x1: f32, y1: f32, x2: f32, y2: f32 },
}

impl Easing {
    /// How far along its travel an object is, for a phase already in `0..=1`.
    #[must_use]
    pub fn at(self, phase: f32) -> f32 {
        let (x1, y1, x2, y2) = match self {
            Self::Linear => return phase,
            Self::In => (0.42, 0.0, 1.0, 1.0),
            Self::Out => (0.0, 0.0, 0.58, 1.0),
            Self::InOut => (0.42, 0.0, 0.58, 1.0),
            Self::Cubic { x1, y1, x2, y2 } => (x1, y1, x2, y2),
        };
        curve(y1, y2, parameter_at(phase, x1, x2))
    }
}

fn curve(first: f32, second: f32, t: f32) -> f32 {
    let rest = 1.0 - t;
    3.0 * rest * rest * t * first + 3.0 * rest * t * t * second + t * t * t
}

/// The parameter at which a curve's x axis reads `phase`.
///
/// A Bezier has two parametric axes, so y cannot be read directly. Solve x for
/// the parameter, then evaluate y. CSS curves rise monotonically, so bisection
/// always converges.
fn parameter_at(phase: f32, x1: f32, x2: f32) -> f32 {
    /// Halvings of the parameter range when solving a curve for its phase.
    ///
    /// Starting at unit width, 24 halvings reach `f32` precision. A 25th step
    /// changes nothing.
    const CURVE_STEPS: u32 = 24;

    let (x1, x2) = (x1.clamp(0.0, 1.0), x2.clamp(0.0, 1.0));
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..CURVE_STEPS {
        let mid = f32::midpoint(low, high);
        if curve(x1, x2, mid) < phase {
            low = mid;
        } else {
            high = mid;
        }
    }
    f32::midpoint(low, high)
}

/// A track's timing, and the clock that runs it.
///
/// This *computes* the phase instead of storing a second one. Objects pose from
/// one scalar: a `phase` endpoint gives it directly, while motion derives it
/// from seconds and a curve.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Motion<B> {
    /// The endpoint answering with the seconds this motion has been running.
    pub clock: B,
    #[serde(default)]
    pub easing: Easing,
    #[serde(default)]
    pub repeat: Repeat,
    /// How long one pass along the track takes, in seconds.
    pub duration: f32,
}

impl<B> Motion<B> {
    /// How far along its track an object is, `seconds` after this began.
    #[must_use]
    pub fn phase_at(&self, seconds: f32) -> f32 {
        if self.duration <= 0.0 || !self.duration.is_finite() {
            return 1.0;
        }
        let passes = seconds.max(0.0) / self.duration;
        let along = match self.repeat {
            Repeat::Once => passes.min(1.0),
            Repeat::Loop => passes.rem_euclid(1.0),
            Repeat::PingPong => {
                let there_and_back = passes.rem_euclid(2.0);
                if there_and_back > 1.0 {
                    2.0 - there_and_back
                } else {
                    there_and_back
                }
            }
        };
        self.easing.at(along)
    }

    /// This motion with its clock written another way, the timing untouched.
    ///
    /// Documents name clocks by endpoint reference; expanded ones use interned
    /// bindings. Duration, curve, and repeat stay identical in both forms.
    pub fn with_clock<C>(&self, clock: C) -> Motion<C> {
        Motion {
            clock,
            duration: self.duration,
            repeat: self.repeat,
            easing: self.easing,
        }
    }
}

/// Logical parent clip in the document.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::Mirror)]
#[mirror(into = crate::geom::Rect,from = crate::geom::Rect)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct LayerClip {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl LayerClip {
    pub(crate) fn valid(self) -> bool {
        let Self { x, y, w, h } = self;
        w >= 0.0 && h >= 0.0 && [x, y, x + w, y + h].into_iter().all(f32::is_finite)
    }
}
