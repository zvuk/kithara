use kithara_bufpool::{HasPool, PoolRegion, PooledVec, VecKey};
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, AudioSpec, Chunk, FrameCount, Sample, SampleRepr};
use kithara_stream::ReaderControl;

use super::{ComposedDecoder, DecoderRuntime, state::PacketBuffer};
use crate::{
    Admission, DecodeError, DecodeResult, DecoderChunkOutcome, DecoderInput, DecoderSeekOutcome,
    PcmFormat, PrepareWait,
    symphonia::{FileOpen, SymphoniaDemuxer, TypedDecoder},
};

impl<T: SampleRepr> PacketBuffer for PooledVec<Sample<T>, 8>
where
    Sample<T>: Send,
{
    type Key = VecKey<Sample<T>, 8>;
    type Chunk = Chunk<T>;

    fn finish(self, mut meta: AudioChunkInfo, frames: u32, pts: Duration) -> DecodeResult<Chunk<T>> {
        let skip = frames - meta.frames;
        if skip > 0 {
            meta.timestamp = pts;
            meta.frame_offset -= u64::from(skip);
            meta.frames = frames;
        }
        meta.end_timestamp = meta
            .source_geometry()
            .and_then(|span| span.position_at(u64::from(frames)))
            .ok_or(DecodeError::InvalidData {
                detail: "invalid decoded PCM clock",
            })?;
        let mut chunk = Chunk::new(meta, self)?;
        if skip > 0 {
            chunk.trim_start(FrameCount::new(usize::try_from(skip)?))?;
        }
        Ok(chunk)
    }
}

/// A file-like input with one native decoder and a fixed output representation.
pub struct TypedStream<T: SampleRepr, S>
where
    Sample<T>: Send,
{
    inner: ComposedDecoder<SymphoniaDemuxer, TypedDecoder<T>, S, PooledVec<Sample<T>, 8>>,
}

impl<T: SampleRepr, S> TypedStream<T, S>
where
    Sample<T>: Send,
    S: HasPool<u8> + HasPool<VecKey<Sample<T>, 8>>,
{
    /// Probe the container and admit its native decoder before the first read.
    /// # Errors
    /// Returns a probe, codec or precision error.
    pub fn open(
        source: impl DecoderInput + 'static,
        pools: PoolRegion<S>,
        admission: Admission,
        variant: Option<usize>,
        revision: u64,
        control: ReaderControl,
    ) -> DecodeResult<Self> {
        let open = FileOpen {
            container: None,
            hint: None,
            byte_len_handle: None,
            byte_map: None,
            control,
        };
        let (demuxer, handle) = SymphoniaDemuxer::open_file(source, open, &pools)?;
        let codec = TypedDecoder::<T>::new(&demuxer.native_params, admission)?;
        let runtime = DecoderRuntime {
            pools,
            byte_len_handle: Some(handle),
            hooks: None,
        };
        let mut inner = ComposedDecoder::new(demuxer, codec, runtime);
        inner.source_revision = revision;
        inner.variant_index = variant;
        Ok(Self { inner })
    }

    #[must_use]
    pub const fn format(&self) -> PcmFormat {
        self.inner.codec.format
    }

    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.inner.spec
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.inner.source_revision
    }

    /// # Errors
    /// Returns the first input, decoder or PCM error.
    pub fn next_chunk(&mut self) -> DecodeResult<DecoderChunkOutcome<Chunk<T>>> {
        self.inner.prepare_next_chunk_with_wait(PrepareWait::Poll);
        self.inner.next_chunk_prepared()
    }

    /// # Errors
    /// Returns a demuxer seek or codec reset error.
    pub fn seek(&mut self, target: Duration) -> DecodeResult<DecoderSeekOutcome> {
        self.inner.source_revision = self.inner.source_revision.wrapping_add(1);
        self.inner.seek_selected(target, false, PrepareWait::Poll)
    }

    /// # Errors
    /// Returns a deferred seek failure.
    pub fn prepare_seek(&mut self) -> DecodeResult<Option<DecoderSeekOutcome>> {
        self.inner.prepare_seek_with_wait(PrepareWait::Poll)
    }
}
