mod checks;
mod command;
mod config;
#[cfg(test)]
mod testing;

pub use checks::RedundantAccessorsLookup;
pub use command::{IdiomsArgs, run, run_with_checks};
