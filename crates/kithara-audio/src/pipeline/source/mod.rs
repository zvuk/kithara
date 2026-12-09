mod change;
mod core;
#[cfg(not(target_arch = "wasm32"))]
mod native;
mod seek;
#[cfg(test)]
mod tests;
mod variant;
#[cfg(target_arch = "wasm32")]
mod wasm;

pub(crate) use core::{SourceDecoderConfig, StreamAudioSource};

#[cfg(not(target_arch = "wasm32"))]
use native::spawn_rebuild;
#[cfg(target_arch = "wasm32")]
use wasm::spawn_rebuild;
