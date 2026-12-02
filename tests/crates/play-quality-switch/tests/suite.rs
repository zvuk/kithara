#![forbid(unsafe_code)]
#![recursion_limit = "256"]

pub use kithara_integration_tests::bufpool_ext;
#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod quality_switch_continuity;
