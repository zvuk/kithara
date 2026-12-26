use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::{EndpointId, StateId};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub enum BindingRef {
    Command {
        id: EndpointId,
        #[serde(default)]
        with: BTreeMap<String, String>,
    },
    Parameter {
        id: EndpointId,
        #[serde(default)]
        with: BTreeMap<String, String>,
    },
    Telemetry {
        id: EndpointId,
        #[serde(default)]
        with: BTreeMap<String, String>,
    },
    Model {
        id: EndpointId,
        #[serde(default)]
        with: BTreeMap<String, String>,
    },
    /// State the view keeps for itself, hidden from applications. `set` runs on
    /// press and only applies on the write side of a slot.
    View {
        id: StateId,
        #[serde(default)]
        set: ViewSet,
        /// Reads the flag as its opposite, so a block that stands hidden
        /// while a group is closed reads the group's open flag.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        invert: bool,
    },
    /// One page of a [`crate::doc::layout::LayoutNode::Tabs`], named by the
    /// state that says which page stands. A read answers whether the state
    /// stands at this page, a write stands it here. Without a page name a read
    /// answers the page the state stands at, as text.
    Page {
        id: StateId,
        #[serde(default)]
        name: Option<String>,
    },
}

/// The words of a hover title: written in the document, or read as text.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum HintSource {
    Text(String),
    Read(BindingRef),
}

/// What a write on a [`BindingRef::View`] does to the state it names.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum ViewSet {
    #[default]
    Toggle,
    On,
    Off,
}
