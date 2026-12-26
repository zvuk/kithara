#[cfg(all(feature = "uniffi", not(target_arch = "wasm32")))]
uniffi::setup_scaffolding!();

#[cfg(all(feature = "uniffi", not(target_arch = "wasm32")))]
use kithara::events::TrackId;

#[cfg(all(feature = "uniffi", not(target_arch = "wasm32")))]
uniffi::custom_type!(TrackId, u64, { remote });

mod core;
pub mod master_slots;
#[cfg(feature = "mock")]
pub mod mock;
#[cfg(not(target_arch = "wasm32"))]
mod native;
pub mod player;
pub mod pools;
#[cfg(target_arch = "wasm32")]
pub mod web;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use core::registry;
pub use core::{analysis, item, layout, observer, types};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use native::{
    EventBridge, FFI_RUNTIME, Inner, Router, session::with_active as with_session,
};
#[cfg(not(target_arch = "wasm32"))]
pub use native::{asset, cipher, config, logging, meter, salt};
#[cfg(target_arch = "wasm32")]
pub(crate) use web::{bridge::with_session, inner::Inner};
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
