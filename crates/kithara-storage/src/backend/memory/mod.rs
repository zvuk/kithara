#![forbid(unsafe_code)]

pub(crate) mod driver;
pub(crate) mod io;
#[cfg(test)]
mod tests;

pub use driver::{MemDriver, MemOptions, MemResource};
