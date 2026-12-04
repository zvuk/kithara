mod facade;
mod policy;
pub(crate) mod rate;
mod selection;
mod session;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

pub use facade::AudioPlayer;
