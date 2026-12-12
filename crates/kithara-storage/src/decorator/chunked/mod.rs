#![forbid(unsafe_code)]

pub(crate) mod core;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

pub use core::{AtomicChunked, Barrier, OpenIntent};
