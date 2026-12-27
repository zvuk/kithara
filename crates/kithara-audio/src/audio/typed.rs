use std::ops::{Deref, Range};

use kithara_dsp::{deinterleave_channels_into_at, deinterleave_typed_into_at};
use kithara_signal::{
    AudioChunk, AudioChunkInfo, Chunk, FrameCount, InterleavedView, Sample, SamplePolicy,
    SampleRepr, SignalError, SourceSpan,
};

use super::normalize_geometry;
use crate::{AudioSource, DecodeResult};

/// Bind the reader element and the chunk that owns its frame interval.
pub trait ReadChunk: Sized + Send + 'static {
    type Element: Copy;

    fn info(&self) -> AudioChunkInfo;

    /// # Errors
    /// Rejects a format change within the current source revision.
    fn stale(&self, _source: &dyn AudioSource<Chunk = Self>) -> DecodeResult<bool> {
        Ok(false)
    }

    /// # Errors
    /// Returns an error for an invalid source timeline.
    fn geometry(&mut self) -> DecodeResult<SourceSpan>;

    /// # Errors
    /// Returns an error if the source mapping cannot represent the tail.
    fn remaining(self, consumed: u64) -> DecodeResult<Option<Self>>;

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
}

impl ReadChunk for AudioChunk {
    type Element = f32;

    fn info(&self) -> AudioChunkInfo {
        self.meta
    }

    fn geometry(&mut self) -> DecodeResult<SourceSpan> {
        normalize_geometry(&mut self.meta)
    }

    fn remaining(self, mut consumed: u64) -> DecodeResult<Option<Self>> {
        crate::pipeline::seek::skip::apply_frames(self, &mut consumed)
    }

    fn interleaved(&self) -> DecodeResult<impl Deref<Target = [f32]> + '_> {
        Ok(&self.samples[..])
    }

    fn planar(
        &self,
        frames: Range<usize>,
        planes: &mut [&mut [f32]],
        offset: usize,
    ) -> Result<(), SignalError> {
        let view = InterleavedView::new(
            &self.samples,
            self.spec(),
            FrameCount::new(self.frames()),
        )?;
        deinterleave_channels_into_at(view.range(frames)?, planes, offset)
    }
}

impl<T: SampleRepr, P: SamplePolicy<T>> ReadChunk for Chunk<T, P>
where
    Chunk<T, P>: Send,
{
    type Element = Sample<T, P>;

    fn info(&self) -> AudioChunkInfo {
        self.meta()
    }

    fn stale(&self, source: &dyn AudioSource<Chunk = Self>) -> DecodeResult<bool> {
        let Some(epoch) = source.discontinuity() else {
            return Ok(false);
        };
        if epoch.revision() != self.meta().source_revision {
            return Ok(true);
        }
        if epoch.spec() != self.spec() {
            return Err(crate::DecodeError::InvalidData {
                detail: "PCM format differs from the admitted source revision",
            });
        }
        Ok(false)
    }

    fn geometry(&mut self) -> DecodeResult<SourceSpan> {
        normalize_geometry(&mut self.meta())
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

    fn interleaved(&self) -> DecodeResult<impl Deref<Target = [Self::Element]> + '_> {
        Ok(self.samples()?)
    }

    fn planar(
        &self,
        frames: Range<usize>,
        planes: &mut [&mut [Self::Element]],
        offset: usize,
    ) -> Result<(), SignalError> {
        deinterleave_typed_into_at(self.view()?.range(frames)?, planes, offset)
    }
}

#[cfg(test)]
mod tests;
