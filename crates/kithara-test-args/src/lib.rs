#[cfg(feature = "discovery")]
pub mod discovery;

mod args;
mod case;
mod platform;

pub use args::{CLOCK_TEST_MARKER, TestArgs, TestFlags};
pub use case::CaseArgs;
pub use platform::{
    DEFAULT_TEST_PLATFORMS, PlatformEntry, PlatformSelector, TestPlatform, default_platforms,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
