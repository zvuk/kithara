#![forbid(unsafe_code)]

//! Integration tests for kithara-stream

use kithara_test_dylib as _;

mod source;
mod stalled_read;

#[doc = include_str!("../README.md")]
mod readme_example;
