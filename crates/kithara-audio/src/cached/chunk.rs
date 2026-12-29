use kithara_bufpool::{PooledVec, SampleBuffer};
use kithara_signal::{
    AudioChunk, AudioChunkInfo, Chunk, PlaneStorage, Sample, SamplePolicy, SampleRepr,
};

use crate::{DecodeResult, ReadChunk};

/// Rebuild an owned chunk from interleaved PCM in the cache pool.
pub trait CachedChunk<B: PlaneStorage>: ReadChunk<Element = B::Element> {
    /// # Errors
    /// Returns an error for inconsistent PCM or metadata.
    fn from_cached(meta: AudioChunkInfo, samples: B) -> DecodeResult<Self>;
}

impl CachedChunk<SampleBuffer> for AudioChunk {
    fn from_cached(meta: AudioChunkInfo, samples: SampleBuffer) -> DecodeResult<Self> {
        Ok(Self::new(meta, samples))
    }
}

impl<T: SampleRepr, P: SamplePolicy<T>> CachedChunk<PooledVec<Sample<T, P>, 8>> for Chunk<T, P>
where
    Self: Send,
{
    fn from_cached(
        meta: AudioChunkInfo,
        samples: PooledVec<Sample<T, P>, 8>,
    ) -> DecodeResult<Self> {
        Ok(Self::new(meta, samples)?)
    }
}
