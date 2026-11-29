#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]
#![forbid(unsafe_code)]

use kithara_test_dylib as _;

#[cfg(not(target_arch = "wasm32"))]
mod analysis_offer_is_realtime_safe;
mod playback_warms_its_own_analysis;

#[doc = include_str!("../README.md")]
mod readme_example;
