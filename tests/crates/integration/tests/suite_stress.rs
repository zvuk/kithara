#![forbid(unsafe_code)]
#![recursion_limit = "256"]

#[cfg(not(any(target_arch = "wasm32", target_os = "android")))]
use kithara_test_dylib as _;

mod hls_seek_middle_stress_long;
