use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use super::viewport::{Fit, FittedViewport, GeometryError, Insets, Viewport};
use crate::{
    envelope::{self, DocKind},
    error::UiDocError,
    ids::{DocId, InstanceId, NodeId, SourceUri, StateId},
    module::{BindingRef, MeasureAxis},
    size::SizeSpec,
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct LayoutDoc {
    pub id: DocId,
    pub root: LayoutNode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewport: Option<Viewport>,
    pub schema: String,
    /// A window without system decorations has to be resized by its own edges;
    /// the renderer frames the root with them when this is set.
    #[serde(default)]
    pub resize_edges: bool,
    pub version: u32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum LayoutNode {
    /// Lays its children out along one axis. Declaring `measure` reads the box
    /// it is given on that axis, and each child stands while the band it names
    /// holds that number.
    Split {
        axis: Axis,
        #[serde(default)]
        measure: Option<MeasureAxis>,
        #[serde(default)]
        size: Option<SizeSpec>,
        children: Vec<SplitChild>,
    },
    /// Marks its node as a block the host can hide. While `hidden` reads true
    /// the node is not laid out.
    Optional {
        id: NodeId,
        hidden: BindingRef,
        node: Box<Self>,
    },
    /// Lays out the form that fits the room it is given: the last step whose
    /// threshold the measured axis reaches, and `base` below the first.
    Adaptive {
        id: NodeId,
        measure: MeasureAxis,
        size: SizeSpec,
        base: Box<Self>,
        steps: Vec<AdaptiveStep>,
    },
    Module {
        instance: InstanceId,
        source: String,
        #[serde(default)]
        with: BTreeMap<String, String>,
        #[serde(default)]
        size: Option<SizeSpec>,
        #[serde(default)]
        frame: FrameSides,
        /// Draws the decorative ticks at the top-left and bottom-right of the
        /// module frame.
        #[serde(default)]
        corners: bool,
    },
    /// Shows the one page its state stands at, and compiles no other.
    ///
    /// Body only. Controls switch state with
    /// [`crate::doc::module::BindingRef::Page`], letting documents control the
    /// page chrome.
    ///
    /// Each page is its own layout, whether a single module or a multi-way
    /// split.
    Tabs {
        state: StateId,
        /// The page a screen that has turned nothing stands at.
        initial: String,
        /// What each page shows, by the name a control writes.
        pages: BTreeMap<String, Self>,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct FrameSides {
    #[serde(default = "default_frame_side")]
    pub bottom: bool,
    #[serde(default = "default_frame_side")]
    pub left: bool,
    #[serde(default = "default_frame_side")]
    pub right: bool,
    #[serde(default = "default_frame_side")]
    pub top: bool,
}

impl Default for FrameSides {
    fn default() -> Self {
        Self {
            top: true,
            right: true,
            bottom: true,
            left: true,
        }
    }
}

/// Which of a box's four corners are the window's own.
///
/// The window has no frame to round; corner modules define its shape. Compiled
/// layouts pass root corners to each module for the skin's frame radius.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct FrameCorners {
    pub bottom_left: bool,
    pub bottom_right: bool,
    pub top_left: bool,
    pub top_right: bool,
}

impl FrameCorners {
    pub const ALL: Self = Self {
        bottom_left: true,
        bottom_right: true,
        top_left: true,
        top_right: true,
    };

    pub const EMPTY: Self = Self {
        bottom_left: false,
        bottom_right: false,
        top_left: false,
        top_right: false,
    };

    #[must_use]
    pub const fn any(self) -> bool {
        self.bottom_left || self.bottom_right || self.top_left || self.top_right
    }

    #[must_use]
    pub const fn bottom(self) -> Self {
        Self {
            top_left: false,
            top_right: false,
            ..self
        }
    }

    #[must_use]
    pub const fn left(self) -> Self {
        Self {
            bottom_right: false,
            top_right: false,
            ..self
        }
    }

    #[must_use]
    pub const fn right(self) -> Self {
        Self {
            bottom_left: false,
            top_left: false,
            ..self
        }
    }

    #[must_use]
    pub const fn top(self) -> Self {
        Self {
            bottom_left: false,
            bottom_right: false,
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AdaptiveStep {
    pub node: LayoutNode,
    pub from: f32,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SplitChild {
    pub node: LayoutNode,
    #[serde(default)]
    pub until: Option<f32>,
    /// The room the child stands from, and the room it stands until. Both
    /// answer the axis its split measures, and the pair a child keeps by
    /// default stands in every room.
    #[serde(default)]
    pub from: f32,
    #[serde(default = "default_weight")]
    pub weight: f32,
}

const fn default_weight() -> f32 {
    1.0
}

const fn default_frame_side() -> bool {
    true
}

/// Parses a validated layout document.
///
/// # Errors
/// Returns [`UiDocError`] when the envelope or layout body is invalid.
pub fn parse_layout(text: &str, origin: &SourceUri) -> Result<LayoutDoc, UiDocError> {
    let document: LayoutDoc = envelope::parse_doc(text, origin, DocKind::Layout)?;
    if let Some(viewport) = document.viewport {
        viewport.validate().map_err(|source| UiDocError::Geometry {
            origin: origin.clone(),
            path: "viewport".to_owned(),
            source,
        })?;
    }
    Ok(document)
}
