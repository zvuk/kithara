//! Owned process groups, cancellation, and deadlines for control commands.

#[cfg(target_os = "macos")]
mod macos;
mod process;
#[cfg(all(test, unix))]
mod tests;

pub(crate) use process::{
    Cancel, bounded_output, check, isolate, output, run, spawn, stop, supervise,
    supervise_observed, terminate,
};
