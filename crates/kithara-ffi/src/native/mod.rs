#[cfg(target_os = "android")]
pub(crate) mod android;
pub mod asset;
pub(crate) mod bridge;
pub mod cipher;
pub mod config;
pub(crate) mod inner;
pub(crate) mod layout;
mod linked;
pub mod logging;
pub mod master_slots;
pub mod meter;
pub(crate) mod pools;
mod runtime;
pub mod salt;
pub(crate) mod session;
mod storage;

pub(crate) use bridge::{
    event::{EventBridge, Router},
    item::{ItemEventBridge, ItemTracker},
};
pub(crate) use inner::{Inner, probe_detached_item};
pub(crate) use runtime::FFI_RUNTIME;
