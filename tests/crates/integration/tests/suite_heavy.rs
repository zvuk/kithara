#![forbid(unsafe_code)]

#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
use kithara_test_dylib as _;

mod common;

#[cfg(not(target_arch = "wasm32"))]
mod multi_instance;

mod offline_browser;
