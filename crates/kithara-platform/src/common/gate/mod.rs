#![forbid(unsafe_code)]

#[cfg(any(target_arch = "wasm32", not(feature = "flash")))]
pub(crate) mod backend;
mod core;

pub use core::{CondvarGate, ExclusiveGate, ExclusiveGuard, ThreadGate, WaitGate};
