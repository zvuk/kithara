#![forbid(unsafe_code)]

//! Storage-neutral recording over Kithara's continuous encoder sessions.

#[cfg(feature = "assets")]
pub mod assets;
mod config;
mod core;
mod error;
mod live;
mod sink;

pub use core::{MixSidecarWriter, RecordingCore};

pub use config::{LiveRecordingConfig, RecordingConfig};
pub use error::{LiveRecordingError, RecordingError, RecordingResult};
pub use live::{
    LiveRecorder, LiveRecordingHandle, LiveRecordingReport, LiveRecordingStatus, PartCommitted,
    PartCommittedCallback, RecordingOutput,
};
pub use sink::{PartSinkFactory, RecordingSink};
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
