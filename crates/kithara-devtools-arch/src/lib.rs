//! Architectural fitness functions for the workspace.
//!
//! Run via `just lint arch`. Reads declarative rules from `.config/arch/*.toml`,
//! evaluates them against the workspace, and ratchets results against
//! `.config/arch/baseline.toml`.

mod checks;
mod command;
mod config;
#[cfg(test)]
mod consts;

mod platform;

pub use command::{ArchArgs, redundant_accessor_keys, run};
pub use platform::test_targets_for_platform;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
