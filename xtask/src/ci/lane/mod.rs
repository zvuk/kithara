pub(super) mod apple;
mod bench;
pub(super) mod declared;
pub(super) mod direct;
pub(super) mod gitlab;
mod nextest;
pub(super) mod plan;
pub(super) mod report;
pub(super) mod select;
mod tools;

use clap::ValueEnum;
use serde::Serialize;
pub(crate) use tools::ensure_nightly;

/// Whether a suite filter came from Ready affected selection.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum NarrowOrigin {
    Explicit,
    Automatic,
}

impl NarrowOrigin {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Automatic => "automatic",
        }
    }
}
