//! Independent namespace execution over shared checker contracts.

mod runner;

pub use runner::{baseline, fix_checks, run_checks, select_checks};

#[cfg(test)]
mod tests;
