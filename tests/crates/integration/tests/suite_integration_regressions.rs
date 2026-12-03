#![forbid(unsafe_code)]
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate — unwraps are acceptable in test code"
)]

#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
use kithara_test_dylib as _;

mod integration_regressions;
