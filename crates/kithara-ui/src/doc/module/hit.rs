use serde::{Deserialize, Serialize};

use crate::{
    consts,
    geom::{FillPath, FillRule, Pt, Rect},
    layout::GeometryError,
};

/// An object's local input mask.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum HitRegion {
    /// Includes the top and left edges.
    Rect { x: f32, y: f32, w: f32, h: f32 },
    /// Includes the circumference.
    Disk { center: (f32, f32), radius: f32 },
    /// Clockwise degrees from positive X. Includes the inner radius and start.
    AnnularSector {
        center: (f32, f32),
        inner: f32,
        outer: f32,
        start: f32,
        end: f32,
    },
    /// SVG path data in local points.
    Path {
        data: FillPath,
        #[serde(default)]
        rule: FillRule,
    },
}

impl HitRegion {
    #[cfg(any(feature = "iced", feature = "masonry"))]
    pub(crate) fn admit(&self, hit: kithara_ui_input::Hit) -> kithara_ui_input::Hit {
        let area = hit.area();
        if hit.inside().is_some_and(|p| {
            !self.contains(Pt {
                x: p.x - area.x,
                y: p.y - area.y,
            })
        }) {
            hit.exclude()
        } else {
            hit
        }
    }

    #[must_use]
    pub fn contains(&self, at: Pt) -> bool {
        if !at.x.is_finite() || !at.y.is_finite() {
            return false;
        }
        match *self {
            Self::Rect { x, y, w, h } => Rect { x, y, w, h }.contains(at),
            Self::Disk {
                center: (x, y),
                radius,
            } => at.distance(Pt { x, y }) <= radius,
            Self::AnnularSector {
                center: (x, y),
                inner,
                outer,
                start,
                end,
            } => {
                if !(inner..outer).contains(&at.distance(Pt { x, y })) {
                    return false;
                }
                let angle = (at.y - y)
                    .atan2(at.x - x)
                    .to_degrees()
                    .rem_euclid(consts::FULL_TURN);
                let from = start.rem_euclid(consts::FULL_TURN);
                let to = end.rem_euclid(consts::FULL_TURN);
                if from < to {
                    (from..to).contains(&angle)
                } else {
                    angle >= from || angle < to
                }
            }
            Self::Path { ref data, rule } => data.contains(at, rule),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), GeometryError> {
        match *self {
            Self::Rect { x, y, w, h } => check_rect(Rect { x, y, w, h }),
            Self::Disk { center, radius } => {
                check_center(center)?;
                GeometryError::check(radius.is_finite() && radius >= 0.0, "hit_region.radius")
            }
            Self::AnnularSector {
                center,
                inner,
                outer,
                start,
                end,
            } => {
                check_center(center)?;
                GeometryError::check(inner.is_finite() && inner >= 0.0, "hit_region.inner")?;
                GeometryError::check(outer.is_finite() && outer > inner, "hit_region.outer")?;
                GeometryError::check(start.is_finite(), "hit_region.start")?;
                GeometryError::check(end.is_finite() && end != start, "hit_region.end")
            }
            Self::Path { .. } => Ok(()),
        }
    }
}

fn check_rect(Rect { x, y, w, h }: Rect) -> Result<(), GeometryError> {
    GeometryError::check(x.is_finite(), "hit_region.x")?;
    GeometryError::check(y.is_finite(), "hit_region.y")?;
    GeometryError::check(w >= 0.0 && (x + w).is_finite(), "hit_region.w")?;
    GeometryError::check(h >= 0.0 && (y + h).is_finite(), "hit_region.h")
}

fn check_center((x, y): (f32, f32)) -> Result<(), GeometryError> {
    GeometryError::check(x.is_finite(), "hit_region.center.x")?;
    GeometryError::check(y.is_finite(), "hit_region.center.y")
}
