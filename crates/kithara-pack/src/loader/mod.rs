mod acquisition;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod worker;

pub use acquisition::{LoadError, PackLoader};
