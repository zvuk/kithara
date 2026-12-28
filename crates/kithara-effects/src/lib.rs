#![forbid(unsafe_code)]
#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]

//! Deck and master audio effects.

/// Prepared stereo chorus and its ranged controls.
pub mod chorus;
mod deck_effect;
pub mod delay;
mod dsp;
pub mod eq;
pub mod filter;
mod gain_db;
/// Prepared stereo glue compressor and its ranged amount control.
pub mod glue_compressor;
/// Prepared stereo graphic EQ and its dB controls.
pub mod graphic_eq;
mod limiter;
mod master;
pub mod node;
/// Prepared stereo phaser and its ranged controls.
pub mod phaser;
/// Prepared stereo reverb and its ranged controls.
pub mod reverb;
/// Prepared stereo saturator and its ranged control.
pub mod saturator;
mod slot;
/// Prepared stereo spectral delay and its ranged controls.
pub mod spectral;
/// Prepared stereo sub-bass mono processor and its ranged control.
pub mod sub_mono;
mod switch;
/// Prepared stereo three-band tone control and its ranged gains.
pub mod tone;

pub use deck_effect::{
    DeckEffect, EffectFormat, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit,
};
pub use gain_db::GainDb;
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
pub use limiter::{
    Ceiling, CeilingError, CeilingGlide, LimiterConfig, LimiterControls, LimiterError, LookaheadMs,
    LookaheadMsError, LowestGain, PeakLimiter, ReleaseMs, ReleaseMsError, TypedLimiter,
};
pub use master::{FxChoices, MasterFx, MasterSlot};
pub use slot::{FxPrepareError, FxSlot, FxSlotParam, TypedSlot};
pub use switch::Switch;
mod consts;
#[cfg(test)]
mod spectral_delay_tests;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
