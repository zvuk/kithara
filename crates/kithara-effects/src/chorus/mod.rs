mod config;
mod effect;
mod math;
mod parameters;

pub use config::ChorusConfig;
pub use effect::{Chorus, ChorusError};
pub use parameters::{BaseDelay, Depth, Rate, StereoPhase};
