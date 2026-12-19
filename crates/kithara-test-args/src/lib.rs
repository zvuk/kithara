#[cfg(feature = "discovery")]
pub mod discovery;

mod args;
mod case;
mod platform;

/// Delimits immutable clock-test identities in compiled native test binaries.
pub const CLOCK_TEST_MARKER: &str = "\0KITHARA_CLOCK_TEST\0";

pub use args::{TestArgs, TestFlags};
pub use case::CaseArgs;
pub use platform::{
    DEFAULT_TEST_PLATFORMS, PlatformEntry, PlatformSelector, TestPlatform, default_platforms,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
