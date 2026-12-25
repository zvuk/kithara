mod build;
mod command;
mod error;
mod owner;
#[cfg(all(test, feature = "mock", feature = "gui"))]
mod reload_tests;
mod run;
mod serve;
mod snapshot;
#[cfg(all(test, feature = "mock", feature = "gui"))]
mod tests;
#[cfg(not(target_arch = "wasm32"))]
mod thread;

pub(crate) use build::build;
pub use command::AppCmd;
pub(crate) use command::{Command, DeckCmd, Envelope, MixCmd};
pub(crate) use error::EngineError;
pub(crate) use owner::Engine;
#[cfg(all(test, feature = "mock", feature = "gui"))]
pub(crate) use owner::mock;
#[cfg(all(test, feature = "mock", feature = "gui"))]
pub(crate) use owner::mock::render as render_fixture;
pub(crate) use run::run;
pub(crate) use serve::serve;
pub use snapshot::{BroadcastPhase, EngineSnapshot, OfflinePinView};
pub(crate) use snapshot::{DeckSnapshot, StreamView};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use thread::spawn;
