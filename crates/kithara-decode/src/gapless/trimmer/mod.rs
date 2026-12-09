//! Gapless trimmer — applies leading/trailing trim to a decoded PCM stream.

mod buffer;
mod core;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests;

pub use core::{GaplessOutput, GaplessTrimmer};
