#![forbid(unsafe_code)]

use kithara_test_dylib as _;

mod aac_he_v2_hls_decode;
mod aac_priming_regression;
mod apple_mp3_priming_probe;

#[doc = include_str!("../README.md")]
mod readme_example;
