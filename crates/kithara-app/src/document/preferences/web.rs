use std::path::{Path, PathBuf};

use serde_yaml_ng::Value;

use super::super::LoadError;

#[derive(Clone, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, vis = "pub(in crate::document)")]
pub(crate) struct Preferences {
    #[field(get, deref = Path)]
    path: PathBuf,
    #[field(get)]
    patch: Value,
}

impl Preferences {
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
