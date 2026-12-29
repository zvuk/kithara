mod config;
mod delay;
mod history;
mod parameters;
mod tail;
mod typed;

pub use config::SpectralDelayConfig;
pub use delay::{SpectralDelay, SpectralDelayError};
pub use parameters::{Longest, Tilt};
