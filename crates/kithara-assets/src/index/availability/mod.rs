#![forbid(unsafe_code)]

mod core;
#[cfg(not(target_arch = "wasm32"))]
mod disk;
#[cfg(target_arch = "wasm32")]
mod stub;

pub(crate) use core::{AvailabilityIndex, ScopedAvailabilityObserver};
