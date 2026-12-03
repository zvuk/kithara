#![forbid(unsafe_code)]

#[cfg(target_os = "android")]
use kithara_test_dylib as _;

mod decoder_tests;
mod default_backend_tests;
mod factory_tests;
mod protocol_tests;
mod symphonia_seek_stale_duration;
mod timeline_tests;
