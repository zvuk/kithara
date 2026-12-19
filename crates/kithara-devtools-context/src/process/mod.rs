//! Owned process groups, cancellation, and deadlines for control commands.

mod consts;
#[cfg(target_os = "macos")]
mod macos;
mod process;
#[cfg(all(test, unix))]
mod tests;

pub use process::{
    Cancel, ProcessOutcome, bounded_output, check, isolate, output, run, spawn, stop, supervise,
    supervise_observed, terminate, wait,
};

#[cfg(unix)]
mod parent;
#[cfg(unix)]
pub use parent::supervise_parent;
