#![forbid(unsafe_code)]

mod core;
#[cfg(test)]
mod tests;

pub use core::{LaneError, LaneTask, SerialLane};
