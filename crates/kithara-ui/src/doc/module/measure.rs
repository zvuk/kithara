use serde::{Deserialize, Serialize};

use super::binding::BindingRef;

/// Value used to select an adaptive branch.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum Measure {
    /// The width the node is given, in logical pixels.
    Width,
    /// The height the node is given, in logical pixels.
    Height,
    /// Scalar read from the host.
    Read(BindingRef),
}

impl Measure {
    pub(crate) const fn axis(&self) -> Option<MeasureAxis> {
        match self {
            Self::Width => Some(MeasureAxis::Width),
            Self::Height => Some(MeasureAxis::Height),
            Self::Read(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum MeasureAxis {
    Width,
    Height,
}

impl MeasureAxis {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Width => "width",
            Self::Height => "height",
        }
    }
}

/// Which end of a row stands first when a mirrored strip lays out its columns.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum RowSide {
    /// Children keep their declared left-to-right order.
    #[default]
    #[serde(alias = "left")]
    Left,
    /// Children lay out in reverse horizontal order.
    #[serde(alias = "right")]
    Right,
}
