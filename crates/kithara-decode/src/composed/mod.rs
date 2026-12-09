#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
use fixtures::{
    counting as test_counting_codec, drain as test_eof_drain_codec, frame as test_frame,
    stub as test_stub_codec,
};
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
use kithara_platform::time::Duration;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
use kithara_signal::AudioSpec;
#[cfg(all(test, any(feature = "symphonia", android_backend)))]
#[cfg(not(target_arch = "wasm32"))]
use kithara_stream::PendingReason;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
use kithara_stream::{AudioCodec, NotReadyCause};
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
use kithara_test_utils::kithara;
pub(crate) use state::{ComposedDecoder, DecoderRuntime};
use state::{HeadStrip, PcmOriginState, Prefill};
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
use test_frame::write_silent_test_frame;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
use trim::frames_to_trim;

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
use crate::{PcmOrigin, demuxer::Demuxer, error::DecodeResult, traits::DecoderChunkOutcome};
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
use crate::{consts, traits::DecoderSeekOutcome};
#[cfg(all(test, any(feature = "symphonia", android_backend)))]
#[cfg(not(target_arch = "wasm32"))]
use crate::{error::DecodeError, traits::Decoder};

mod decoder;
mod presentation;
mod state;
mod trim;

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
#[macro_use]
mod fixtures;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
#[cfg(any(feature = "symphonia", android_backend))]
mod default_priming_tests;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod eof_drain_tests;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod hook_tests;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod pool_budget_tests;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod seek_trim_tests;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
#[cfg(any(feature = "symphonia", android_backend))]
mod smoke_tests;

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
mod media_time_tests;
#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod origin_tests;
