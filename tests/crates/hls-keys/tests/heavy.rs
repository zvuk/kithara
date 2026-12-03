#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod drm_stream_integrity;
