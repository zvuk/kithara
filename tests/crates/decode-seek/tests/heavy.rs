#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod common {
    pub(crate) use kithara_integration_tests::test_defaults;
}

mod stress_seek_random;
mod stress_timeline;
