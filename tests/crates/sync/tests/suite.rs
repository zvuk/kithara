#![forbid(unsafe_code)]
#![recursion_limit = "256"]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod crossfade_duration;
#[cfg(not(target_arch = "wasm32"))]
#[path = "pop_mixing/controls.rs"]
mod pop_mixing_matrix;
mod progressive_continuity;
#[cfg(not(target_arch = "wasm32"))]
mod providers;
#[cfg(not(target_arch = "wasm32"))]
mod real_music_phase_oracle;
mod sync_fixture_census;
mod sync_listening;
#[cfg(not(target_arch = "wasm32"))]
mod sync_product_matrix;
mod sync_runtime_oracles;
mod sync_staging;
