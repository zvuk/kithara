mod discontinuity_tests;
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "stretch-signalsmith", feature = "stretch-bungee")
))]
mod latency_tests;
mod mapping_tests;
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "stretch-signalsmith", feature = "stretch-bungee")
))]
mod native_curves;
#[cfg(all(not(target_arch = "wasm32"), feature = "stretch-signalsmith"))]
mod native_tests;
mod quantum_tests;
#[cfg(not(target_arch = "wasm32"))]
mod residency_tests;
#[cfg(all(not(target_arch = "wasm32"), feature = "stretch-signalsmith"))]
mod source_gap_tests;

use std::num::NonZeroU32;

use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec};
use kithara_stretch::StretchKind;
#[cfg(not(target_arch = "wasm32"))]
use kithara_test_macros as kithara;

use super::*;
use crate::{WarpConfig, consts};
