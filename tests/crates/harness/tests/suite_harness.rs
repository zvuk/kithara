#![forbid(unsafe_code)]
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate — unwraps are acceptable in test code"
)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod timeout_guard;
