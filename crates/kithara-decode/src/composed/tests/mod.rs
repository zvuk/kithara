use fixtures::{
    counting as test_counting_codec, drain as test_eof_drain_codec, frame as test_frame,
    stub as test_stub_codec,
};
use kithara_platform::time::Duration;
use kithara_signal::AudioSpec;
#[cfg(any(feature = "symphonia", android_backend))]
use kithara_stream::PendingReason;
use kithara_stream::{AudioCodec, NotReadyCause};
use kithara_test_utils::kithara;
use test_frame::write_silent_test_frame;

use super::{trim::frames_to_trim, *};
use crate::{
    PcmOrigin, consts,
    demuxer::Demuxer,
    error::DecodeResult,
    test_pools::TestPools,
    traits::{DecoderChunkOutcome, DecoderSeekOutcome},
};
#[cfg(any(feature = "symphonia", android_backend))]
use crate::{error::DecodeError, traits::Decoder};

#[macro_use]
mod fixtures;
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

impl DecoderRuntime<TestPools> {
    /// Test-only runtime with a crate-local typed pool region.
    pub(crate) fn for_test() -> Self {
        Self {
            pools: crate::test_pools::pools(),
            byte_len_handle: None,
            hooks: None,
        }
    }
}
