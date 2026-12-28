use kurbo::{BezPath, PathEl, Point, Shape};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::Pt;

/// How the inside of an outline that crosses itself is decided.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub enum FillRule {
    /// Inside where the winding number is not zero.
    #[default]
    NonZero,
    /// Inside where a ray crosses the outline an odd number of times.
    EvenOdd,
}

/// SVG path data with implicit closing edges for fill queries.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct FillPath(BezPath);

/// Invalid local coordinates or SVG commands.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum FillPathError {
    #[error("invalid SVG commands in path data")]
    Commands,
    #[error("path data must contain finite coordinates")]
    Coordinates,
}

impl TryFrom<String> for FillPath {
    type Error = FillPathError;

    fn try_from(data: String) -> Result<Self, Self::Error> {
        let path = BezPath::from_svg(&data).map_err(|_| FillPathError::Commands)?;
        if path.is_empty() || !path.is_finite() {
            return Err(FillPathError::Coordinates);
        }
        let mut closed = BezPath::new();
        let mut open = false;
        for element in path.elements() {
            if open && matches!(element, PathEl::MoveTo(_)) {
                closed.close_path();
            }
            closed.push(*element);
            open = !matches!(element, PathEl::ClosePath);
        }
        if open {
            closed.close_path();
        }
        Ok(Self(closed))
    }
}

impl From<FillPath> for String {
    fn from(path: FillPath) -> Self {
        path.0.to_svg()
    }
}

impl FillPath {
    #[must_use]
    pub fn contains(&self, point: Pt, rule: FillRule) -> bool {
        let winding = self.0.winding(Point::new(point.x.into(), point.y.into()));
        match rule {
            FillRule::NonZero => winding != 0,
            FillRule::EvenOdd => winding % 2 != 0,
        }
    }
}
