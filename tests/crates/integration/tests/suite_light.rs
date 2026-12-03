#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]
#![forbid(unsafe_code)]
//! `PlayerConfig<S>`'s generic depth, inside this crate's large aggregate of
//! async test modules, pushes the type-layout query past the default limit for
//! `run_crossfade_flac_case` and its kin.
#![recursion_limit = "256"]

#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
use kithara_test_dylib as _;

mod thread_budget;
mod waveform_shared_download;
