mod facade;
#[cfg(all(test, feature = "apple", target_os = "macos"))]
mod live_startup_tests;
mod policy;
pub(crate) mod rate;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod rate_response_tests;
mod selection;
mod session;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

pub use facade::AudioPlayer;
