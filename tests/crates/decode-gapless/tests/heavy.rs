#![forbid(unsafe_code)]

pub use kithara_integration_tests::gapless as gapless_common;
#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod gapless_encoding_parity;
mod gapless_offline_e2e;
mod gapless_parity;
mod gapless_startup_regressions;
mod generated_gapless_hls;
