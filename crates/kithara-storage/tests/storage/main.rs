#![forbid(unsafe_code)]

//! Integration tests for kithara-storage

mod atomic;
#[cfg(not(target_arch = "wasm32"))]
mod availability;
mod streaming;
mod support;
