#![forbid(unsafe_code)]
#![cfg_attr(all(rtsan, not(rtsan_standalone)), feature(sanitize))]

mod audio;
mod cached;
mod event;
#[cfg(any(test, feature = "mock"))]
pub mod mock;
mod pipeline;
mod producer;
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
mod traits;

pub use audio::{
    Audio, ReadBuffer, ReadChunk, event::map_decode_error_kind, source_lattice_position,
};
pub use cached::{AudioCacheExt, CachedAudioReader, CachedChunk};
pub use event::{
    AudioEvent, DecodeErrorClass, DecodeErrorKind, DecoderBackend, DecoderChangeCause,
    DecoderEvent, FrameDomain, PlaybackResamplerKind, ResamplerKind, SeekLifecycleStage,
    SegmentLocation, TrackFailureKind,
};
pub use kithara_audio_cache::TrackScope;
#[cfg(feature = "resample-glide")]
pub use kithara_resampler::glide::{GlideBackend, GlideConfig};
#[cfg(feature = "resample-rubato")]
pub use kithara_resampler::rubato::{RubatoAlgorithm, RubatoBackend, RubatoConfig};
pub use kithara_resampler::{
    NoResamplerBackend, ResamplerBackend, ResamplerOptions, ResamplerQuality,
};
pub use kithara_signal::SourceSpan;
pub use pipeline::{
    config::{
        AudioConfig, AudioConfigPatch, AudioDecoderConfig, AudioDecoderConfigPatch,
        DecoderResamplerSettings,
    },
    fetch::{Fetch, SourceEnd},
    track::{TrackStep, WaitingReason},
};
#[doc(hidden)]
pub use producer::AudioLaneEvent;
pub use traits::{
    AudioControl, AudioObserveError, AudioObserver, AudioObserverRelay, AudioObserverSlot,
    AudioRead, AudioReadError, AudioReader, AudioSession, AudioSource, ChunkOutcome, DecodeError,
    DecodeResult, FailureSource, PendingReason, ReadOutcome, SeekOutcome, SourceDiscontinuity,
    SourceRead,
};
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
