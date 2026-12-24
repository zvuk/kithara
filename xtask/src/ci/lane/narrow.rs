use clap::ValueEnum;
use serde::Serialize;

/// Source of a suite filter.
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
