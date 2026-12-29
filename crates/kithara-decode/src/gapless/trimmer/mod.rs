//! Gapless trimmer - applies leading/trailing trim to a decoded PCM stream.

pub(crate) mod buffer;
mod core;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

pub use core::{GaplessOutput, GaplessTrimmer};
