mod config;
mod effect;
mod parameters;

pub use config::PhaserConfig;
pub use effect::{Phaser, PhaserError};
pub use parameters::{Center, Depth, PhaserFeedback, Rate};
