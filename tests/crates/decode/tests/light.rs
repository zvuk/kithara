#![forbid(unsafe_code)]

#[cfg(not(target_os = "android"))]
use kithara_test_dylib as _;

mod aac_he_v2_hls_decode;
mod aac_priming_regression;
mod apple_mp3_priming_probe;
mod live_radio;
mod native_parser_controls;
mod stream_startup;
