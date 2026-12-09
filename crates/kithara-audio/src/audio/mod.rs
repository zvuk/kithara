mod build;
mod core;
mod cursor;
pub(crate) mod event;
#[cfg(not(target_arch = "wasm32"))]
mod native;
mod position;
#[cfg(test)]
mod seek;
#[cfg(target_arch = "wasm32")]
mod wasm;
pub use core::Audio;

#[cfg(not(target_arch = "wasm32"))]
use native::probe;
pub use position::source_lattice_position;
pub(crate) use position::{chunk_position, normalize_geometry};
#[cfg(target_arch = "wasm32")]
use wasm::probe;
