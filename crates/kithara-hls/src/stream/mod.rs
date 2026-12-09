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
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod tests;
#[cfg(test)]
pub(crate) use coord::tests::switch_coord;
