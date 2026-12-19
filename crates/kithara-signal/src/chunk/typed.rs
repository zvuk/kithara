use std::ops::Range;

use kithara_bufpool::PooledVec;
use kithara_sample::{Sample, SamplePolicy, SampleRepr, SampleSlice, SampleSliceMut};

use crate::{AudioChunkInfo, AudioSpec, FrameCount, Interleaved, SignalError};

/// Owned interleaved PCM with a fixed representation, policy, and active range.
///
/// ```compile_fail
/// use kithara_signal::Chunk;
/// fn escape(chunk: &mut Chunk<f32>) {
///     let _ = chunk.samples_mut().unwrap().as_raw_mut();
/// }
/// ```
#[derive(Debug)]
pub struct Chunk<T: SampleRepr, P = <T as SampleRepr>::DefaultPolicy, const N: usize = 8> {
    meta: AudioChunkInfo,
    samples: PooledVec<Sample<T, P>, N>,
    active: Range<usize>,
}

impl<T: SampleRepr, P: SamplePolicy<T>, const N: usize> Chunk<T, P, N> {
    /// Take admitted pooled samples after checking shape and metadata.
    /// # Errors
    /// Returns an error for an invalid policy, shape, or source mapping.
    pub fn new(
        meta: AudioChunkInfo,
        samples: PooledVec<Sample<T, P>, N>,
    ) -> Result<Self, SignalError> {
        SampleSlice::try_from_samples(&samples).map_err(SignalError::Samples)?;
        let expected = meta
            .spec
            .sample_count(FrameCount::new(meta.frames as usize))?
            .get();
        if expected != samples.len() {
            return Err(SignalError::Shape {
                expected_samples: expected,
                actual_samples: samples.len(),
            });
        }
        if meta.timestamp > meta.end_timestamp
            || meta
                .frame_offset
                .checked_add(u64::from(meta.frames))
                .is_none()
            || meta
                .lane_frame
                .checked_add(u64::from(meta.frames))
                .is_none()
        {
            return Err(SignalError::ChunkMetadata);
        }
        if let Some(span) = meta.source_span {
            if span.output_frames() != u64::from(meta.frames)
                || span.position_at(0) != Some(meta.timestamp)
                || span.position_at(span.output_frames()) != Some(meta.end_timestamp)
            {
                return Err(SignalError::ChunkMetadata);
            }
        } else if meta
            .trimmed(meta.frames as usize, meta.frames as usize)
            .map(|tail| tail.timestamp)
            != Some(meta.end_timestamp)
        {
            return Err(SignalError::ChunkMetadata);
        }
        let active = 0..samples.len();
        Ok(Self {
            meta,
            samples,
            active,
        })
    }

    /// Get timeline and source metadata.
    #[must_use]
    pub const fn meta(&self) -> AudioChunkInfo {
        self.meta
    }

    /// Get the signal format and channel layout.
    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.meta.spec
    }

    /// Get the logical frame count.
    #[must_use]
    pub const fn frames(&self) -> FrameCount {
        FrameCount::new(self.meta.frames as usize)
    }

    /// Borrow active admitted samples without scanning elements.
    /// # Errors
    /// Returns an error for an invalid policy.
    pub fn samples(&self) -> Result<SampleSlice<'_, T, P>, SignalError> {
        SampleSlice::try_from_samples(&self.samples[self.active.clone()])
            .map_err(SignalError::Samples)
    }

    /// Mutably borrow active samples without raw mutable access.
    /// # Errors
    /// Returns an error for an invalid policy.
    pub fn samples_mut(&mut self) -> Result<SampleSliceMut<'_, T, P>, SignalError> {
        SampleSliceMut::try_from_samples_mut(&mut self.samples[self.active.clone()])
            .map_err(SignalError::Samples)
    }

    /// Borrow the active interleaved frame range.
    /// # Errors
    /// Returns an error for an invalid signal shape.
    pub fn view(&self) -> Result<Interleaved<'_, T, P>, SignalError> {
        Interleaved::new(self.samples()?, self.spec(), self.frames())
    }

    /// Drop leading frames and advance the existing source mapping once.
    /// # Errors
    /// Returns an error for an invalid range or overflowing timeline.
    pub fn trim_start(&mut self, frames: FrameCount) -> Result<(), SignalError> {
        let retained = self.frames().get();
        let meta = self
            .meta
            .trimmed(retained, frames.get())
            .ok_or(SignalError::FrameRange {
                start: 0,
                end: frames.get(),
                frames: retained,
            })?;
        let samples = self.meta.spec.sample_count(frames)?.get();
        self.active.start += samples;
        self.meta = meta;
        Ok(())
    }
}
