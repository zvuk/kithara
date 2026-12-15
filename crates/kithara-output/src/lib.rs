#![forbid(unsafe_code)]

//! Neutral master-output and finite offline-rendering protocols.

mod intake;
mod live;
mod offline;

pub use intake::{
    FormatChange, FormatQueue, LiveIntakeControl, ReconfigurePolicy, WriteGuard,
    is_stereo_channels, next_format_chunk_frames, pop_stereo_scratch, push_stereo_interleaved,
    stereo_sample_capacities,
};
pub use live::{LiveOutput, OutputGroup, STEREO_CHANNELS};
pub use offline::{
    OfflineRenderError, OfflineRenderReport, OfflineRenderRequest, OfflineRenderer, RenderSink,
    RenderSinkError,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
