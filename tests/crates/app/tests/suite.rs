#![forbid(unsafe_code)]

use kithara_test_dylib as _;

mod advance_boundary_provenance;
mod app_fixture_ticks;
mod beat_tempo;
mod waveform_analyzer;

#[doc = include_str!("../README.md")]
mod readme_example;
