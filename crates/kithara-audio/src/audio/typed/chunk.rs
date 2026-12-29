use std::ops::{Deref, Range};

use kithara_dsp::{deinterleave_channels_into_at, deinterleave_typed_into_at};
use kithara_signal::{
    AudioChunk, AudioChunkInfo, Chunk, FrameCount, InterleavedView, Sample, SamplePolicy,
    SampleRepr, SignalError, SourceSpan,
};

use super::super::normalize_geometry;
use crate::{AudioSource, DecodeErrorKind, DecodeResult, TrackFailureKind};

/// Bind the reader element and the chunk that owns its frame interval.
pub trait ReadChunk: Sized + Send + 'static {
    type Element: Copy;

    /// # Errors
    /// Returns an error for an invalid source timeline.
    fn geometry(&mut self) -> DecodeResult<SourceSpan>;

    fn info(&self) -> AudioChunkInfo;

    /// # Errors
    /// Returns an error for invalid sample storage.
    fn interleaved(&self) -> DecodeResult<impl Deref<Target = [Self::Element]> + '_>;

    /// # Errors
    /// Returns an error for an invalid range or destination.
    fn planar(
        &self,
        frames: Range<usize>,
        planes: &mut [&mut [Self::Element]],
        offset: usize,
    ) -> Result<(), SignalError>;

    /// # Errors
    /// Returns an error if the source mapping cannot represent the tail.
    fn remaining(self, consumed: u64) -> DecodeResult<Option<Self>>;

    /// # Errors
    /// Rejects a format change within the current source revision.
    fn stale(
        meta: AudioChunkInfo,
        _source: &dyn AudioSource<Chunk = Self>,
    ) -> Result<bool, TrackFailureKind> {
        meta.spec
            .channel_count()
            .map(|_| false)
            .map_err(|_| TrackFailureKind::Decode {
                kind: DecodeErrorKind::InvalidData,
            })
    }
}

fn float_view(chunk: &AudioChunk) -> Result<InterleavedView<'_>, SignalError> {
    let frames = usize::try_from(chunk.meta.frames).map_err(|_| SignalError::ChunkMetadata)?;
    InterleavedView::new(&chunk.samples, chunk.spec(), FrameCount::new(frames))
}

impl ReadChunk for AudioChunk {
    type Element = f32;

    fn geometry(&mut self) -> DecodeResult<SourceSpan> {
        normalize_geometry(&mut self.meta)
    }

    fn info(&self) -> AudioChunkInfo {
        self.meta
    }

    fn interleaved(&self) -> DecodeResult<impl Deref<Target = [f32]> + '_> {
        Ok(float_view(self)?.samples())
    }

    fn planar(
        &self,
        frames: Range<usize>,
        planes: &mut [&mut [f32]],
        offset: usize,
    ) -> Result<(), SignalError> {
        deinterleave_channels_into_at(float_view(self)?.range(frames)?, planes, offset)
    }

    fn remaining(self, mut consumed: u64) -> DecodeResult<Option<Self>> {
        crate::pipeline::seek::skip::apply_frames(self, &mut consumed)
    }
}

impl<T: SampleRepr, P: SamplePolicy<T>> ReadChunk for Chunk<T, P>
where
    Self: Send,
{
    type Element = Sample<T, P>;

    fn planar(
        &self,
        frames: Range<usize>,
        planes: &mut [&mut [Self::Element]],
        offset: usize,
    ) -> Result<(), SignalError> {
        deinterleave_typed_into_at(self.view()?.range(frames)?, planes, offset)
    }

    fn remaining(mut self, consumed: u64) -> DecodeResult<Option<Self>> {
        if consumed >= u64::from(self.meta().frames) {
            return Ok(None);
        }
        if consumed > 0 {
            self.trim_start(FrameCount::new(usize::try_from(consumed)?))?;
        }
        Ok(Some(self))
    }

    fn stale(
        meta: AudioChunkInfo,
        source: &dyn AudioSource<Chunk = Self>,
    ) -> Result<bool, TrackFailureKind> {
        match source.discontinuity() {
            Some(epoch) if epoch.revision() != meta.source_revision => Ok(true),
            Some(epoch) if *epoch.spec() == meta.spec => Ok(false),
            _ => Err(TrackFailureKind::Decode {
                kind: DecodeErrorKind::InvalidData,
            }),
        }
    }

    delegate::delegate! {
        to self {
            #[expr(normalize_geometry(&mut $))]
            #[call(meta)]
            fn geometry(&mut self) -> DecodeResult<SourceSpan>;
            #[call(meta)]
            fn info(&self) -> AudioChunkInfo;
            #[expr(Ok($?))]
            #[call(samples)]
            fn interleaved(&self) -> DecodeResult<impl Deref<Target = [Self::Element]> + '_>;
        }
    }
}
