mod adapter;
mod cli;
mod config;
mod execution;
mod manifest;
mod native;
mod orchestrator;
mod report;
mod workspace;

pub(crate) use cli::unwired_callback_tail;
pub use cli::{LabCommand, run, run_with_callback_tail};
pub use manifest::{CallbackTailRunner, LabProfileOutcome};
