//! Owned process groups, cancellation, and deadlines for control commands.

mod consts;
#[cfg(target_os = "macos")]
mod macos;
mod owned;
#[cfg(all(test, unix))]
mod tests;

pub use owned::{
    Cancel, ProcessOutcome, bounded_output, check, isolate, output, run, spawn, stop, supervise,
    supervise_observed, terminate, wait,
};

#[cfg(unix)]
mod parent;
#[cfg(unix)]
pub use parent::supervise_parent;
