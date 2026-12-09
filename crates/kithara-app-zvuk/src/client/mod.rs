mod core;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests;

pub use core::Client;
