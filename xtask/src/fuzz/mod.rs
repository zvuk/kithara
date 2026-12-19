//! The fuzz invocation layer.
//!
//! `tests/fuzz/Cargo.toml` owns every target's policy. This module resolves
//! that policy and refuses uncovered cases. It seals one versioned invocation
//! record before start and reports the outcome separately.

mod command;
mod consts;
mod custody;
mod invoke;
mod policy;
mod record;

pub(crate) use command::{FuzzArgs, run};
pub(crate) use custody::{CustodyArgs, run as run_custody};
