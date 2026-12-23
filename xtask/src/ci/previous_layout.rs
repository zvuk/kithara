//! Cache paths for jobs that still use the previous layout.

use std::path::PathBuf;

#[derive(serde::Deserialize)]
pub(crate) struct PreviousLayout {
    pub(crate) linux: Linux,
    pub(crate) mac: Mac,
}

#[derive(serde::Deserialize)]
pub(crate) struct Linux {
    pub(crate) named: Named,
}

#[derive(serde::Deserialize)]
pub(crate) struct Named {
    pub(crate) cache_root: PathBuf,
}

#[derive(serde::Deserialize)]
pub(crate) struct Mac {
    pub(crate) cache_namespaces: Vec<String>,
}

pub(crate) fn previous_layout() -> PreviousLayout {
    toml::from_str(include_str!("previous_layout.toml")).expect("the previous layout parses")
}
