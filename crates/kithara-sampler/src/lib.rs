#![forbid(unsafe_code)]
//! Bounded polyphonic sampler voices over resident and DFD stream backings.

mod bank;
mod consts;
mod control;
mod engine;
mod voice;

pub use bank::{AdmitError, Clip, DfdError, DfdSlice, SampleBacking, Slice, SliceError};
#[cfg(feature = "dfd")]
pub use bank::{DfdDispatcher, DfdOpen, DfdTail};
#[cfg(feature = "stream")]
pub use bank::{DfdLoad, Load, LoadError, Loader, Progress};
pub use control::{
    Command, Control, Direction, Refusal, SlotId, Start, SubmitError, VoiceId, Voices, ZeroRateMode,
};
pub use engine::{RenderError, RenderReport, Sampler, SamplerConfig, SamplerError, sampler};
pub use voice::{Adsr, FilterKind, Lfo, LfoWave, ModRoute, ModSource, ModTarget, VoiceFilter};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
