#![forbid(unsafe_code)]
#![recursion_limit = "256"]

use kithara_test_dylib as _;

mod no_sync_real_media;

#[doc = include_str!("../README.md")]
mod readme_example;
