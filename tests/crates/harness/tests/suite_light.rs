#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]
#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

#[cfg(not(target_arch = "wasm32"))]
mod audio_artifact;
#[cfg(not(target_arch = "wasm32"))]
mod audio_cache;
mod browser_runner_smoke;
mod cochlea_continuity_oracle;
#[cfg(not(target_arch = "wasm32"))]
mod fixture_server;
mod flash_mode;
#[cfg(all(rtsan, not(target_arch = "wasm32")))]
mod negative_control;
#[cfg(all(not(target_arch = "wasm32"), feature = "no-block"))]
mod no_block;
mod offline_harness_smoke;
#[cfg(all(not(target_arch = "wasm32"), feature = "no-block"))]
mod scoped_fixture;
