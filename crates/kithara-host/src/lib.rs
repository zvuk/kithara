#![forbid(unsafe_code)]
#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]

//! Multi-player session ownership and output-graph runtime.

pub mod api;
pub mod bridge;
mod error;
mod host;
pub mod owner;
mod rt;
mod session;

#[cfg(target_arch = "wasm32")]
pub mod wasm;

pub use api::{CrossfaderBus, Tap, crossfader_gain};
pub use error::PlayError;
pub use host::{
    Host, HostConfig, HostOwned, HostPoster, HostSettings, HostSettingsChange, HostSettingsControl,
    HostSettingsExec, RealtimeOutput,
};
pub use kithara_play::SessionSampleRate;
pub use rt::{MetronomeConfig, MetronomeConfigChange, MetronomeConfigControl};
pub use session::TransportEvent;
mod consts;
#[cfg(all(feature = "offline", feature = "mock", not(target_arch = "wasm32")))]
pub mod mock;

pub use owner::{
    DeckControl, DeckId, HostCommand, HostCore, HostOwner, HostRegistration, HostSettled, PassClock,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
