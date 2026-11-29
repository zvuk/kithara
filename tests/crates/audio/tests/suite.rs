#![forbid(unsafe_code)]

use kithara_test_dylib as _;

mod common {
    pub(crate) use kithara_integration_tests::test_defaults;
}
pub use kithara_integration_tests::gapless as gapless_common;

mod audio_tests;
mod file_ephemeral_mp3;
mod forward_withheld_segment_busy_spin;
#[cfg(not(target_arch = "wasm32"))]
mod gapless_crossfade;
#[cfg(not(target_arch = "wasm32"))]
mod gapless_pipeline;
mod stream_source_tests;

#[doc = include_str!("../README.md")]
mod readme_example;
