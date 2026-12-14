#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]

//! Render stages for Kithara playback: the producer side that renders decoded
//! audio through Warp, and the deck that mixes loaded tracks on the audio
//! thread.

pub mod bridge;
mod consts;
mod crossfade;
mod dispatcher;
mod envelope;
mod lane;
#[cfg(any(test, feature = "mock"))]
pub mod mock;
mod node;
mod offline;
mod priority;
pub mod rt;
mod source;
mod worker;
pub use bridge::OfflineDeckError;
pub use crossfade::{
    CrossfadeCurve, CrossfadeLength, CrossfadeSettings, CrossfadeSettingsPatch,
    CrossfadeSettingsPatchError, InvalidCrossfade,
};
pub use dispatcher::{
    Dispatched, DispatcherCommand, DispatcherProtocol, LaneId, LaneStart, LaneTask, LoadRequest,
    Loaded, Open, OpenResult, dispatch,
};
pub use envelope::{CrossfadeEnvelope, FadeEnd};
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
pub use lane::{LaneApplied, LaneCommand, LaneFrame, LaneProtocol, LaneSetup, LaneTarget};
pub use node::{MAX_FX_UNITS, PlayerNode, PlayerNodePreparationError, SendNode};
pub use offline::OfflineDeck;
pub use priority::ServiceClass;
pub use source::WarpSource;
pub use worker::{
    DecoderNode, EngineLoad, EngineLoadSnapshot, LoadRefusal, OpenedPcm, PcmPacket, PcmReceiver,
    PlayWorker, PlayWorkerConfig, PlayWorkerConfigPatch, StreamWake, TrackConfig, TrackConfigPatch,
    pcm_quantum,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

#[cfg(doctest)]
#[doc = include_str!("../../../docs/guides/performance/realtime.md")]
mod guide_perf_realtime {}
