#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod fixture_integration;
mod initial_visible_duration;
mod mp3_grid_clock;
mod phase_continuity;
