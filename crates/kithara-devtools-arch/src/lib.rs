//! Architectural fitness functions for the workspace.
//!
//! Run via `just lint arch`. Reads declarative rules from `.config/arch/*.toml`,
//! evaluates them against the workspace, and ratchets results against
//! `.config/arch/baseline.toml`.

mod apple_cfg;
mod checks;
mod command;
mod config;
#[cfg(test)]
mod consts;

mod platform;

pub use command::{ArchArgs, redundant_accessor_keys, run};
pub use platform::{apple_cfg_targets, test_targets_for_platform};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
