use fixtures::{
    counting as test_counting_codec, drain as test_eof_drain_codec, frame as test_frame,
    stub as test_stub_codec,
};
use kithara_platform::time::Duration;
use kithara_signal::AudioSpec;
use kithara_stream::{AudioCodec, NotReadyCause};
use kithara_test_utils::kithara;
use test_frame::write_silent_test_frame;

use super::{ComposedDecoder, DecoderRuntime, state, trim::frames_to_trim};
use crate::{
    PcmOrigin, consts,
    demuxer::Demuxer,
    error::DecodeResult,
    test_pools::TestPools,
    traits::{DecoderChunkOutcome, DecoderSeekOutcome},
};

#[macro_use]
mod fixtures;
#[cfg(apple_backend)]
mod apple_tests;
#[cfg(any(feature = "symphonia", android_backend))]
mod default_priming_tests;
mod eof_drain_tests;
mod hook_tests;
mod media_time_tests;
pub(crate) mod origin_tests;
mod pool_budget_tests;
mod seek_trim_tests;
#[cfg(any(feature = "symphonia", android_backend))]
mod smoke_tests;
