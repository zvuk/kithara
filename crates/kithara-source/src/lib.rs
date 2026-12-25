#![forbid(unsafe_code)]
//! Source protocol resolution and retained initial-response handoff.

mod resolve;

pub use resolve::{
    PROBE_PREFIX_BYTES, ResolveError, ResolvedSource, ResourceSrc, SourceProtocol,
    SourceResolution, SourceType, resolve_source,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
