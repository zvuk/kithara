#[cfg(feature = "backend-cpal")]
mod callback;
mod client;
#[cfg(feature = "backend-cpal")]
mod config;
#[cfg(feature = "backend-cpal")]
mod cpal;
#[cfg(feature = "backend-cpal")]
mod device;
mod engine;
mod paced;
mod start;
mod stream;

pub(crate) use engine::{EngineMsg, SessionClient};
pub(crate) use start::spawn;
pub(crate) use stream::NativeStream;

#[cfg(all(test, any(feature = "offline", feature = "backend-cpal")))]
mod tests;
