#![forbid(unsafe_code)]

use kithara_test_dylib as _;

mod common {
    pub(crate) use kithara_integration_tests::test_defaults;
}

mod decoder_seek_tests;
mod timeline_tests;

#[doc = include_str!("../README.md")]
mod readme_example;
