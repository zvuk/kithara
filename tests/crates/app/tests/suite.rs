#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod advance_boundary_provenance;
mod app_fixture_ticks;
mod beat_tempo;
mod waveform_analyzer;
