mod checks;
mod command;
mod config;
#[cfg(test)]
mod consts;
#[cfg(test)]
mod testing;

pub use command::{ArchArgs, redundant_accessor_keys, run, run_with_checks};
