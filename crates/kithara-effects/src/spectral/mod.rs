mod config;
mod delay;
mod parameters;

pub use config::SpectralDelayConfig;
pub use delay::{SpectralDelay, SpectralDelayError};
pub use parameters::{Longest, Tilt};
