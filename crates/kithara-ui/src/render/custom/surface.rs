use std::f32::consts::PI;

use super::Size2;
use crate::draw::{Pt, Rect};

/// The half of a circle in local coordinates with Y down.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Half {
    Upper,
    Lower,
}

impl Half {
    pub(super) const fn sign(self) -> f32 {
        match self {
            Self::Upper => -1.0,
            Self::Lower => 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Band {
    pub(super) half: Half,
    pub(super) center: Option<f32>,
    pub(super) pole: Pt,
    pub(super) inner: f32,
    pub(super) outer: f32,
}

/// Intrinsic size and local limits for an absolute pair.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Surface {
    pub(super) size: Size2,
    band: Option<Band>,
    handle: Size2,
    margins: [f32; 4],
}

#[derive(Clone, Copy)]
pub(super) struct Area {
    pub(super) work: Rect,
    pub(super) band: Option<Band>,
    handle: Size2,
}

impl Surface {
    pub(super) fn area(self, bounds: Rect) -> Option<Area> {
        let [top, right, bottom, left] = self.margins;
        let work = Rect {
            x: bounds.x + left + self.handle.w * 0.5,
            y: bounds.y + top + self.handle.h * 0.5,
            w: bounds.w - left - right - self.handle.w,
            h: bounds.h - top - bottom - self.handle.h,
        };
        if !(work.w > 0.0
            && work.h > 0.0
            && (bounds.x + bounds.w).is_finite()
            && (bounds.y + bounds.h).is_finite())
        {
            return None;
        }
        let mut band = self.band;
        if let Some(arc) = &mut band {
            arc.pole.x += bounds.x;
            arc.pole.y += bounds.y;
            let tip = arc.half.sign().mul_add(arc.outer, arc.pole.y);
            let button = arc.center.unwrap_or_default();
            if !(arc.pole.x - arc.outer >= work.x
                && arc.pole.x + arc.outer <= work.x + work.w
                && arc.pole.y.min(tip) >= work.y
                && arc.pole.y.max(tip) <= work.y + work.h
                && arc.pole.y - button >= bounds.y
                && arc.pole.y + button <= bounds.y + bounds.h)
            {
                return None;
            }
        }
        Some(Area {
            work,
            band,
            handle: self.handle,
        })
    }

    /// Margins run clockwise from the top. Each handle extent must be positive.
    #[must_use]
    pub fn rectangle(size: Size2, margins: [f32; 4], handle: Size2) -> Option<Self> {
        if !margins.iter().all(|m| m.is_finite() && *m >= 0.0)
            || !(handle.w > 0.0 && handle.h > 0.0)
        {
            return None;
        }
        let surface = Self {
            size,
            band: None,
            handle,
            margins,
        };
        surface.area(Rect {
            x: 0.0,
            y: 0.0,
            w: size.w,
            h: size.h,
        })?;
        Some(surface)
    }

    /// The pole is relative to the box origin. The optional button radius
    /// must leave a gap before the inner edge.
    #[must_use]
    pub fn semicircle(
        mut self,
        half: Half,
        pole: Pt,
        inner: f32,
        outer: f32,
        center: Option<f32>,
    ) -> Option<Self> {
        if !(0.0 <= inner && inner < outer && outer.is_finite())
            || center.is_some_and(|r| !(r > 0.0 && r < inner))
        {
            return None;
        }
        self.band = Some(Band {
            half,
            center,
            pole,
            inner,
            outer,
        });
        self.area(Rect {
            x: 0.0,
            y: 0.0,
            w: self.size.w,
            h: self.size.h,
        })?;
        Some(self)
    }
}

pub(super) enum Contact {
    Center,
    Edit([f32; 2]),
}

impl Area {
    pub(super) fn contact(self, at: Pt, previous: f32, held: bool) -> Option<Contact> {
        if !at.x.is_finite() || !at.y.is_finite() {
            return None;
        }
        let Some(arc) = self.band else {
            let x = (at.x - self.work.x) / self.work.w;
            let y = (at.y - self.work.y) / self.work.h;
            return (held || ((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)))
                .then_some(Contact::Edit([x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)]));
        };
        let x = at.x - arc.pole.x;
        let y = (at.y - arc.pole.y) * arc.half.sign();
        let distance = x.hypot(y);
        if !held {
            if arc.center.is_some_and(|r| distance <= r) {
                return Some(Contact::Center);
            }
            if y < 0.0 || !(arc.inner..=arc.outer).contains(&distance) {
                return None;
            }
        }
        let angle = if distance == 0.0 {
            previous
        } else if y <= 0.0 {
            if x > 0.0 { 1.0 } else { 0.0 }
        } else {
            y.atan2(-x) / PI
        };
        let radius = ((distance - arc.inner) / (arc.outer - arc.inner)).clamp(0.0, 1.0);
        Some(Contact::Edit([angle, radius]))
    }

    pub(super) fn handle(self, [u, v]: [f32; 2]) -> Rect {
        let work = self.work;
        let (x, y) = self.band.map_or_else(
            || (u.mul_add(work.w, work.x), v.mul_add(work.h, work.y)),
            |arc| {
                let r = v.mul_add(arc.outer - arc.inner, arc.inner);
                let (sin, cos) = (u * PI).sin_cos();
                (
                    (-r).mul_add(cos, arc.pole.x),
                    (arc.half.sign() * r).mul_add(sin.max(0.0), arc.pole.y),
                )
            },
        );
        Rect {
            x: x.clamp(work.x, work.x + work.w) - self.handle.w * 0.5,
            y: y.clamp(work.y, work.y + work.h) - self.handle.h * 0.5,
            w: self.handle.w,
            h: self.handle.h,
        }
    }
}
