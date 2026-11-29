#![forbid(unsafe_code)]

pub use kithara_integration_tests::bufpool_ext;
use kithara_test_dylib as _;

mod flac_realtime_player_continuity;

#[doc = include_str!("../README.md")]
mod readme_example;
