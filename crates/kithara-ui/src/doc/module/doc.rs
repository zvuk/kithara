use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{Interaction, binding::BindingRef, node::ControlNode};
use crate::{
    envelope::{self, DocKind},
    error::UiDocError,
    ids::{DocId, SourceUri},
};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ModuleDoc {
    #[serde(default)]
    pub chrome: ChromeStyle,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub interactions: BTreeMap<String, Interaction>,
    pub root: ControlNode,
    pub id: DocId,
    #[serde(default)]
    pub chip: Option<String>,
    #[serde(default)]
    pub drop: Option<ModuleDrop>,
    #[serde(default)]
    pub footer: Option<BindingRef>,
    /// Written when the module's header is pressed to fold or unfold it.
    #[serde(default)]
    pub collapse: Option<BindingRef>,
    #[serde(default)]
    pub title: Option<String>,
    pub schema: String,
    #[serde(default)]
    pub assign: Vec<String>,
    #[serde(default)]
    pub parameters: Vec<String>,
    /// The values this document gives the item template that draws it as a
    /// fill.
    #[serde(default)]
    pub item: BTreeMap<String, String>,
    pub version: u32,
}

impl ModuleDoc {
    /// Creates a plain module using the current document schema.
    #[must_use]
    pub fn new(id: DocId, root: ControlNode) -> Self {
        Self {
            id,
            interactions: BTreeMap::new(),
            root,
            chrome: ChromeStyle::Plain,
            chip: None,
            drop: None,
            footer: None,
            collapse: None,
            title: None,
            schema: "kithara.module".to_owned(),
            assign: Vec::new(),
            parameters: Vec::new(),
            item: BTreeMap::new(),
            version: envelope::MODULE_VERSION,
        }
    }

    pub(crate) fn check(&self, origin: &SourceUri) -> Result<(), UiDocError> {
        let envelope = envelope::check(self.id.clone(), &self.schema, self.version, origin)?;
        check_kind(envelope.kind, origin)
    }
}

fn check_kind(kind: DocKind, origin: &SourceUri) -> Result<(), UiDocError> {
    if kind == DocKind::Module {
        return Ok(());
    }
    Err(UiDocError::WrongDocKind {
        origin: origin.clone(),
        expected: DocKind::Module.name(),
        found: kind.name(),
    })
}

/// Accepts rows dropped on this module. Dropping a table row here writes its
/// drag data to `write`.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ModuleDrop {
    pub write: BindingRef,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[non_exhaustive]
pub enum ChromeStyle {
    Full,
    #[default]
    Frame,
    Plain,
}

/// Parses a validated module document.
///
/// # Errors
/// Returns [`UiDocError`] when the envelope or module body is invalid.
pub fn parse_module(text: &str, origin: &SourceUri) -> Result<ModuleDoc, UiDocError> {
    envelope::parse_doc(text, origin, DocKind::Module)
}
