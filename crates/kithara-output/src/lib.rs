#![forbid(unsafe_code)]
#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]

//! Neutral master-output intake and finite offline rendering.

mod intake;
mod live;
mod offline;

pub use intake::{Drain, LiveConsumer, LiveIntakeControl, LiveProducer, LiveReceiver, LiveSender};
pub use live::{LiveOutput, OutputGroup};
pub use offline::{
    OfflineRenderError, OfflineRenderReport, OfflineRenderRequest, OfflineRenderer, RenderSink,
    RenderSinkError,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
