#![forbid(unsafe_code)]
#![recursion_limit = "256"]

use kithara_test_dylib as _;

#[cfg(not(target_arch = "wasm32"))]
mod metronome;
#[cfg(not(target_arch = "wasm32"))]
mod metronome_grid;

#[doc = include_str!("../README.md")]
mod readme_example;
