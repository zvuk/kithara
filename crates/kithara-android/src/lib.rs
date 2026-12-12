#[cfg(target_os = "android")]
mod buffer;
mod channel_mask;
mod error;
#[cfg(target_os = "android")]
mod http;
/// The media bindings carry `#[link(name = "mediandk")]`, which reaches the
/// link of every artifact that compiles them.
#[cfg(target_os = "android")]
pub mod media;
#[cfg(target_os = "android")]
mod method;
mod runtime;

pub use channel_mask::OutputChannelMask;
pub use error::AndroidBackendError;
pub use runtime::{attach_current_thread, initialize};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
