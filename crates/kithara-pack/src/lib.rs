//! Deterministic regular-file USTAR packs; emitted bytes remain staged until verification.
mod decoder;
mod directory;
mod format;
mod writer;

#[cfg(all(feature = "web", target_arch = "wasm32"))]
mod web;

pub use decoder::{Decoder, Event};
pub use directory::{Directory, Entry, PackPin};
pub use format::{Error, Limits};
#[cfg(all(feature = "web", target_arch = "wasm32"))]
pub use web::WebDecoder;
pub use writer::Writer;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
