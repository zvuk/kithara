#![forbid(unsafe_code)]

//! Bounded stereo PCM intake beside a live output ring.

mod control;
mod format;
mod stereo;

pub use control::{LiveIntakeControl, WriteGuard};
pub use format::{FormatChange, FormatQueue, ReconfigurePolicy};
pub use stereo::{
    STEREO_CHANNELS, is_stereo_channels, pop_stereo_scratch, push_stereo_interleaved,
    stereo_sample_capacities,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
