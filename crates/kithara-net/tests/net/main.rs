#![forbid(unsafe_code)]
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate - unwraps are acceptable in test code"
)]

//! Integration tests for kithara-net

#[cfg(target_os = "android")]
use kithara_test_dylib as _;

mod client_contract;
mod http_client;
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "flash", not(feature = "client-host"), target_os = "android")
))]
mod supplied_transport;
