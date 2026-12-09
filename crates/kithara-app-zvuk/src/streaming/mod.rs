mod core;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod wasm;

pub(crate) use self::core::Streaming;
#[cfg(not(target_arch = "wasm32"))]
use self::native::persisted;
#[cfg(target_arch = "wasm32")]
use self::wasm::persisted;
