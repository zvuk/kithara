//! The library plugins this build can mount and their registration.

mod core;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(target_arch = "wasm32")]
mod wasm;

pub use self::core::{FACTORIES, grants, mount};
#[cfg(not(target_arch = "wasm32"))]
use self::native::settings_root;
#[cfg(target_arch = "wasm32")]
use self::wasm::settings_root;
