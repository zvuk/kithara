mod consts;
mod core;
mod dispatcher;

#[cfg(all(feature = "all", not(target_arch = "wasm32")))]
pub mod gapless;

#[cfg(all(feature = "all", not(target_arch = "wasm32")))]
mod ramped;

pub use core::{LaneAudio, load_audio, load_source_audio, wait_for_preload, with_blocking_reads};
#[cfg(all(any(feature = "all", feature = "offline"), not(target_arch = "wasm32")))]
pub use core::{PcmDeck, open_resource};

pub use consts::{PRELOAD_READY_RETRIES, READ_PENDING_POLL};
pub use dispatcher::LaneLoader;
#[cfg(all(feature = "all", not(target_arch = "wasm32")))]
pub use ramped::{InjectedFactory, RampedFactory};

#[cfg(all(test, feature = "all", not(target_arch = "wasm32")))]
mod tests;
