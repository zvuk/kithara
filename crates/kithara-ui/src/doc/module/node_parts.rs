use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{
    binding::BindingRef,
    node::ControlNode,
    style::{Deck, TextAlign},
};
use crate::{ids::NodeId, param::Param};

/// One side of a crossfader: the deck its tag names and the flags that tag reads.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CrossfaderSide {
    /// The deck this side names.
    pub deck: Deck,
    /// Binds the flag that names the tempo master.
    #[serde(default)]
    pub master: Option<BindingRef>,
    /// Binds the flag that says the deck sounds; a false flag dims the tag.
    #[serde(default)]
    pub active: Option<BindingRef>,
}

/// The name and the state of a pressable that is a button. Only a host that
/// builds an accessibility tree reads them.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct PressButton {
    pub name: String,
    /// Binds the flag that says the button is pressed in.
    #[serde(default)]
    pub active: Option<BindingRef>,
}

/// Slot item template. Its `content` slot receives the fill document.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Include {
    pub source: String,
}

/// Adaptive branch selected when the measured value reaches `from`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct AdaptiveStep {
    pub node: ControlNode,
    pub from: f32,
}

/// What a placement snaps onto while the pointer carries it.
/// Targets are the named placements in its own stage.
/// `within` states how close their centres must come before a target takes it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Magnet {
    pub to: Vec<NodeId>,
    pub within: f32,
}

/// The context menu a node answers with, and the scope it applies to.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ContextMenu {
    /// The menu id the application answers a request with.
    pub menu: String,
    /// The scope pairs the request carries, with `$parameter` values.
    #[serde(default)]
    pub with: BTreeMap<String, String>,
    /// Long-press threshold on the UI clock. Absent means the default.
    #[serde(default)]
    pub hold_ms: Option<u64>,
}

pub(super) const fn empty_items() -> Param<Vec<String>> {
    Param::Fixed(Vec::new())
}

pub(super) const fn default_framed() -> bool {
    true
}

pub(super) fn route_codes() -> Option<[String; 3]> {
    ["SND", "OFF", "INS"].map(str::to_owned).into()
}

pub(super) const fn centred() -> TextAlign {
    TextAlign::Center
}

/// The last section of a vertical scroll. The header pins above the moving rows.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ScrollSection {
    pub header: ControlNode,
    pub rows: ControlNode,
}
