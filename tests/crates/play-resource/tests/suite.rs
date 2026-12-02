#![forbid(unsafe_code)]
#![recursion_limit = "256"]

pub use kithara_integration_tests::bufpool_ext;
#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod common {
    pub(crate) use kithara_integration_tests::test_defaults;
}

#[cfg(not(target_arch = "wasm32"))]
mod resource_regressions;
