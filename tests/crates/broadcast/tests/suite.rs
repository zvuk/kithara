#![forbid(unsafe_code)]
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate - unwraps are acceptable in test code"
)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod engine_e2e;
mod hls_conformance;
mod origin;
mod origin_tests;
mod route_handover;
mod vod_tail;
