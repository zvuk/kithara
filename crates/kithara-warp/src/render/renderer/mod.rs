mod activation;
mod core;
mod lifecycle;
mod mapping;
mod native;
mod native_control;
mod projected;
mod render;
pub(in crate::render) mod residency;
mod target;
mod transition;

pub use core::WarpRenderer;

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(in crate::render) use projected::max_prime_history;

#[cfg(test)]
mod tests;
