#![forbid(unsafe_code)]
//! Bounded polyphonic sampler voices over resident and DFD stream backings.

mod bank;
mod consts;
mod control;
mod engine;
mod voice;

pub use bank::{AdmitError, Clip, DfdError, DfdSlice, SampleBacking, Slice, SliceError};
#[cfg(feature = "stream")]
pub use bank::{DfdClip, DfdLoad, DfdLoader, DfdProgress, Load, LoadError, Loader, Progress};
#[cfg(feature = "dfd")]
pub use bank::{DfdDispatcher, DfdLane, DfdOpen, DfdRequestError, DfdTail};
pub use control::{
    AppliedVoice, BatchBuilder, BusId, Command, Direction, Refusal, SamplerControl, SamplerOutcome,
    SamplerReceipt, Scheduled, SlotConfig, SlotId, Start, SubmitError, VoiceId, Voices,
    ZeroRateMode,
};
pub use engine::{
    BlockRange, Projected, RenderError, RenderReport, Sampler, SamplerConfig, SamplerError,
    SamplerRender, SamplerResult,
};
pub use kithara_command::{Outcome, Rejection, Seq, When};
pub use kithara_dsp::{
    curve::CurveShape,
    filter::{Response, Type},
};
pub use kithara_signal::{AudioSpec, OutputContext, SessionEpoch, SessionFrame};
pub use voice::{Adsr, FilterKind, Lfo, LfoWave, ModRoute, ModSource, ModTarget, VoiceFilter};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
