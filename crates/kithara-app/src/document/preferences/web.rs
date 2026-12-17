use std::path::PathBuf;

use serde_yaml_ng::{Mapping, Value};

use super::super::LoadError;

#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, vis = "pub(in crate::document)")]
pub(crate) struct Preferences {
    #[field(get)]
    path: PathBuf,
    #[field(get)]
    patch: Value,
}

impl Preferences {
    /// The two layers a settings row reads, which a web build keeps empty.
    pub(in crate::document) fn layers(&self) -> (Value, Value) {
        (
            Value::Mapping(Mapping::new()),
            Value::Mapping(Mapping::new()),
        )
    }

    pub(in crate::document) fn default_path() -> Option<PathBuf> {
        None
    }

    pub(in crate::document) fn read(
        _: PathBuf,
        _: Value,
        _: &dyn Fn(&str) -> Option<String>,
    ) -> Result<(Self, Vec<String>), LoadError> {
        Err(LoadError::Schema {
            resource: "preferences".to_string(),
            detail: "file preferences are unavailable in the browser".to_string(),
        })
    }
}

/// Whether the document admits a value for a key, which a web build always
/// does because it writes no preferences.
pub(crate) fn admits(
    _base: &Value,
    _patch: &Value,
    _key: &str,
    _value: &Value,
) -> Result<(), String> {
    Ok(())
}
