#![forbid(unsafe_code)]
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate - unwraps are acceptable in test code"
)]

use kithara_test_dylib as _;

mod fixture_integration;
mod initial_visible_duration;
mod mp3_grid_clock;
mod phase_continuity;
