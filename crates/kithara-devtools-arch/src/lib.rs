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
#[cfg(test)]
mod testing;

pub use command::{ArchArgs, redundant_accessor_keys, run, run_with_checks};
