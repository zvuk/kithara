#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod alloc_free_hotpath;
mod live_stress_real_mp3;
