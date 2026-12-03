#![forbid(unsafe_code)]
#![recursion_limit = "256"]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

#[cfg(not(target_arch = "wasm32"))]
mod metronome;
#[cfg(not(target_arch = "wasm32"))]
mod metronome_grid;
