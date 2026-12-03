#![forbid(unsafe_code)]
#![recursion_limit = "256"]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod no_sync_real_media;
