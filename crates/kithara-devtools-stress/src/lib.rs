//! Portable repeated-test runs and independent evidence verification.

mod artifacts;
mod command;
mod consts;
#[cfg(test)]
mod coverage_tests;
mod environment;
mod manifest;
mod output;
pub mod pressure;
pub mod report;
pub mod run;
mod selection;
mod system;
#[cfg(test)]
mod testing;

pub use command::{
    ReportArgs, RunArgs, StressCommand, run as run_command, run_output, run_stderr_output,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
