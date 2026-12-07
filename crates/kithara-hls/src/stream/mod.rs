#![forbid(unsafe_code)]

mod coord;
mod hls;
mod inactive;
mod session;
mod source;
mod transition;

pub(crate) use coord::HlsCoord;
#[cfg(test)]
pub(crate) use coord::HlsCoordEnv;
pub use hls::{Hls, HlsMetadata};
pub(crate) use session::HlsSession;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod live_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod probe_tests;
#[cfg(test)]
pub(crate) use coord::tests::switch_coord;
