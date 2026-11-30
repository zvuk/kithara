mod args;
mod case;
mod platform;

pub use args::{TestArgs, TestFlags};
pub use case::CaseArgs;
pub use platform::TestPlatform;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
