mod config;
mod dynamics;
mod effect;
mod parameters;

pub use config::GlueCompressorConfig;
pub use effect::{GlueCompressor, GlueCompressorError};
pub use parameters::{Amount, GlueCompressorParam};
