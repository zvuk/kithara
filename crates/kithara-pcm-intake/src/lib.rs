#![forbid(unsafe_code)]

//! Bounded stereo PCM and marker storage.

mod format;
mod stereo;

pub use format::{MarkerReader, MarkerWriter};
pub use stereo::{
    STEREO_CHANNELS, is_stereo_channels, pop_stereo_scratch, push_stereo_interleaved,
    stereo_sample_capacities,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
