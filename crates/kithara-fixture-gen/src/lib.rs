#![forbid(unsafe_code)]

mod consts;
mod context;
mod defs;
mod flac;
mod generate;
mod graph;
#[cfg(feature = "remote")]
mod hls_hydrate;
mod reference;
mod registry;
#[cfg(feature = "library")]
mod remote_file;
#[cfg(feature = "remote")]
mod transfer;

pub use generate::generate;
#[cfg(feature = "packaged")]
use kithara_fixture_media::fmp4;
#[cfg(feature = "hls")]
use kithara_fixture_media::hls_manifest;
#[cfg(feature = "hls-inputs")]
use kithara_fixture_media::variant_input;
use kithara_fixture_media::{signal, store};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
