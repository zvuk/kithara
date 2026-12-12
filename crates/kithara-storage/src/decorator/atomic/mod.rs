#![forbid(unsafe_code)]

pub(crate) mod core;
#[cfg(test)]
mod tests;

pub use core::Atomic;
