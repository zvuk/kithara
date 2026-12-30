use std::num::NonZeroU32;

use kithara_decode::DecodeError;
use kithara_platform::time::Duration;
#[cfg(any(test, feature = "mock"))]
use kithara_signal::AudioChunk;
use kithara_signal::{AudioChunkInfo, AudioSpec};

use crate::{AudioReadError, SeekOutcome, SourceEnd, TrackStep};

mod kithara {
    pub(crate) use kithara_test_macros::mock;
}

#[kithara::mock(api = AudioSourceMock, type Chunk = AudioChunk;)]
pub trait AudioSource: Send + 'static {
    type Chunk: Send + 'static;

    /// Release source-owned seek locks when a consumer rejects the landing.
    fn abort_seek(&mut self) {}

    fn cancel_source(&mut self) {}

    fn commit_source_end(&mut self, _source_end: SourceEnd, _meta: AudioChunkInfo) {}

    fn discontinuity(&self) -> Option<SourceDiscontinuity> {
        None
    }

    fn finish_deferred(&mut self) {}

    fn finish_segment(&mut self) {}

    fn host_sample_rate(&self) -> Option<NonZeroU32>;

    fn is_cancelled(&self) -> bool {
        false
    }

    fn media_end(&self) -> Option<Duration> {
        None
    }

    /// Raw decoded-source coordinate of content zero: track-media zero past the codec's leading frames, so every variant of one stream shares it.
    fn media_origin(&self) -> Option<Duration> {
        None
    }

    fn native_pcm_basis(&self) -> Option<AudioChunkInfo> {
        None
    }

    fn prepare_deferred(&mut self) -> Option<AudioSpec> {
        None
    }

    fn retire_chunk(&self, chunk: Self::Chunk) {
        drop(chunk);
    }

    /// Seek within the open source on the owning thread.
    ///
    /// # Errors
    ///
    /// Returns [`AudioReadError`] when the source cannot reposition to
    /// `position`.
    fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError>;

    /// Seeks for rendering while retaining native PCM before any rate conversion.
    ///
    /// The original position owns seek admission, including `PastEof`. Decoding
    /// sources retain a native predecessor before rate conversion and final trimming.
    ///
    /// # Errors
    /// Returns the source's repositioning failure.
    fn seek_for_render(&mut self, _position: Duration) -> Result<SeekOutcome, AudioReadError> {
        Err(DecodeError::SeekFailed {
            detail: "render-prefix seeking is unsupported",
        }
        .into())
    }

    fn set_host_sample_rate(&mut self, rate: NonZeroU32);

    fn step_track(&mut self) -> TrackStep<Self::Chunk>;

    /// Original raw coordinate of the first visible PCM frame.
    fn visible_origin(&self) -> Option<Duration> {
        None
    }

    fn warm_up(&mut self) {}
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get, copy)]
#[non_exhaustive]
pub struct SourceDiscontinuity {
    spec: AudioSpec,
    revision: u64,
}

impl SourceDiscontinuity {
    #[must_use]
    pub const fn new(revision: u64, spec: AudioSpec) -> Self {
        Self { spec, revision }
    }
}
