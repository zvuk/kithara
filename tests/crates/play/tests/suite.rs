#![forbid(unsafe_code)]
#![recursion_limit = "256"]

pub use kithara_integration_tests::bufpool_ext;
use kithara_test_dylib as _;

mod common {
    pub(crate) use kithara_integration_tests::test_defaults;
}
pub use kithara_integration_tests::gapless as gapless_common;

mod bare_deck;
mod crossfade_hls_to_mp3_repeats;
mod non_leading_track_completion;
mod parameter_smoothing;
mod player;
mod seamless_queue_advance;
mod track_replay_after_switch;
mod worker_load;

#[doc = include_str!("../README.md")]
mod readme_example;
