#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod wasm;

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::serve_preparations;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::{PreparationRequests, preparation_channel, spawn_preparation};
#[cfg(test)]
#[cfg(target_arch = "wasm32")]
pub(crate) use wasm::serve_preparations;
#[cfg(target_arch = "wasm32")]
pub(crate) use wasm::{PreparationRequests, preparation_channel, spawn_preparation};
