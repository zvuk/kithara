#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod common {
    pub(crate) use kithara_integration_tests::test_defaults;
}

mod hls_abr_variant_switch;
mod saw_chunk;
mod stress_chunk_integrity;
mod stress_seek_random;
