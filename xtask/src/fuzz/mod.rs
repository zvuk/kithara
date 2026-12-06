//! The fuzz invocation layer.
//!
//! `tests/fuzz/Cargo.toml` owns every target's policy; this module resolves it,
//! refuses anything the policy does not cover, seals one versioned record of
//! the effective invocation before the process starts, and reports the outcome
//! as a separate record that refers to that seal.

mod command;
mod consts;
mod invoke;
mod policy;
mod record;

pub(crate) use command::{FuzzArgs, run};
