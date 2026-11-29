mod args;
mod platform;

pub use args::{TestArgs, TestFlags};
pub use platform::TestPlatform;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
