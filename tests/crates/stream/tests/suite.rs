#![forbid(unsafe_code)]

//! Integration tests for kithara-stream

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod source;
mod stalled_read;
