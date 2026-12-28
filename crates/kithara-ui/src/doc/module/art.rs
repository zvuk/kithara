use serde::{Deserialize, Serialize};

use super::IconName;

/// One image in a skin or the built-in icon set.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum ArtRef {
    Icon(IconName),
    Outline(String),
    Sprite { sheet: String, frame: usize },
    Artwork(String),
}

/// The first declared state in priority order supplies the image.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ArtState {
    Disabled,
    Pressed,
    Active,
    Normal,
}

/// A normal image and optional replacements.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct StateArt {
    pub normal: ArtRef,
    pub disabled: Option<ArtRef>,
    pub pressed: Option<ArtRef>,
    pub active: Option<ArtRef>,
}

/// A sector in control-local points. Angles run clockwise from positive X in degrees.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum SegmentHit {
    AnnularSector {
        center: (f32, f32),
        inner: f32,
        outer: f32,
        start: f32,
        sweep: f32,
    },
}

/// A graphical choice. The key stays fixed when the label or position changes.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Segment {
    pub key: String,
    pub label: String,
    pub art: StateArt,
    pub hit: Option<SegmentHit>,
}
