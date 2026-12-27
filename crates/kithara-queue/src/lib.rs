//! AVQueuePlayer-analogue orchestration layer on top of `kithara-play`.

mod config;
mod error;
mod event;
#[cfg(feature = "sources")]
mod loader;
#[cfg(feature = "sources")]
mod loading;
mod navigation;
#[cfg(feature = "sources")]
mod queue;
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
#[cfg(all(not(target_arch = "wasm32"), test))]
pub(crate) use queue::mock;
#[cfg(feature = "sources")]
mod track;

#[cfg(feature = "sources")]
pub use config::{QueueConfig, QueueConfigPatch};
pub use config::{QueueSettings, QueueSettingsChange};
pub use error::QueueError;
pub use event::{AdvanceReason, ItemEvent, QueueEvent, QueueRepeatMode, TrackStatus};
pub use kithara_events::TrackId;
pub use kithara_play::{CrossfadeCurve, CrossfadeEnvelope, CrossfadeLength, CrossfadeSettings};
#[cfg(feature = "sources")]
#[doc(hidden)]
pub use loading::LoadReport;
#[cfg(feature = "sources")]
pub use navigation::NavigationState;
pub use navigation::{ActionAtItemEnd, PlaybackOrder, RepeatMode};
#[cfg(feature = "sources")]
pub use queue::{
    OutputMeter, PlaybackView, Queue, QueueCommand, QueueControl, QueueSnapshot, Transition,
};
#[cfg(feature = "sources")]
pub use track::{TrackEntry, TrackSource};
#[cfg(feature = "sources")]
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
