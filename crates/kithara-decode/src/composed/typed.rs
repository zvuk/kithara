use kithara_bufpool::{HasPool, PoolRegion, PooledVec, VecKey};
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, AudioSpec, Chunk, FrameCount, Sample, SampleRepr};
use kithara_stream::{PendingReason, ReaderControl};

use super::{
    ComposedDecoder, DecoderRuntime, Prefill,
    state::{PacketBuffer, SeekTrim},
    trim::frames_to_trim,
};
use crate::{
    Admission, DecodeError, DecodeResult, DecoderChunkOutcome as Output, DecoderConfig,
    DecoderDuration, DecoderInput, DecoderSeekOutcome as Seek, GaplessOutput, GaplessProfile,
    PcmFormat, PcmOrigin, PrepareWait,
    codec::FrameCodec,
    demuxer::Demuxer,
    factory::software::open_file_demuxer,
    gapless::trimmer::buffer::{BufferedChunks, Tail},
    probe::{ProbeHint, probe_source_hint, resolve_codec_container},
    symphonia::{SymphoniaDemuxer, TypedDecoder},
    traits::BoxedSource,
};

type Samples<T> = PooledVec<Sample<T>, 8>;

pub(crate) struct Packet<T: SampleRepr> {
    meta: AudioChunkInfo,
    samples: Samples<T>,
    skip: u32,
}

impl<T: SampleRepr> Tail for Packet<T> {
    fn count(&self) -> u64 {
        u64::from(self.meta.frames)
    }

    fn trim_end(&mut self, frames: u64) -> DecodeResult<()> {
        self.meta.frames -= u32::try_from(frames)?;
        Ok(())
    }
}

impl<T: SampleRepr> PacketBuffer for Samples<T>
where
    Sample<T>: Send,
{
    type Chunk = Packet<T>;
    type Key = VecKey<Sample<T>, 8>;

    fn finish(
        self,
        mut meta: AudioChunkInfo,
        frames: u32,
        pts: Duration,
    ) -> DecodeResult<Packet<T>> {
        let skip = frames - meta.frames;
        if skip > 0 {
            meta.timestamp = pts;
            meta.frame_offset -= u64::from(skip);
        }
        Ok(Packet {
            meta,
            samples: self,
            skip,
        })
    }
}

/// Native file decoder with one admitted output representation.
pub struct TypedStream<T: SampleRepr, S>
where
    Sample<T>: Send,
{
    tail: BufferedChunks<Packet<T>>,
    inner: ComposedDecoder<SymphoniaDemuxer, TypedDecoder<T>, S, Samples<T>>,
    ready: GaplessOutput<Packet<T>>,
    control: ReaderControl,
}

impl<T: SampleRepr, S> TypedStream<T, S>
where
    Sample<T>: Send,
    S: HasPool<u8> + HasPool<VecKey<Sample<T>, 8>>,
{
    /// Read one prepared packet in the source clock.
    /// # Errors
    /// Returns the first input, decoder or PCM error.
    pub fn next_chunk(
        &mut self,
        visible: Option<Duration>,
        end: Option<Duration>,
    ) -> DecodeResult<Output<Chunk<T>>> {
        self.check_active()?;
        if self.ready.is_empty() {
            let trailing = self
                .profile()
                .gapless()
                .map_or(0, |info| info.trailing_frames);
            match self.inner.next_chunk_prepared()? {
                Output::Chunk(packet) => {
                    self.tail.push(*packet);
                    self.ready = self.tail.release(trailing);
                }
                Output::Eof => {
                    self.tail.trim(trailing)?;
                    self.ready = self.tail.release(0);
                    if self.ready.is_empty() {
                        return Ok(Output::Eof);
                    }
                }
                Output::Pending(PendingReason::SessionRetired) => {
                    return Err(DecodeError::Interrupted);
                }
                Output::Pending(reason) => return Ok(Output::Pending(reason)),
                Output::Advanced => return Ok(Output::Advanced),
            }
        }
        self.check_active()?;
        if self.ready.is_empty() {
            return Ok(Output::Advanced);
        }
        let Packet {
            mut meta,
            mut samples,
            skip,
        } = self.ready.remove(0);
        meta.frames += skip;
        meta.visible_origin = visible;
        meta.media_end = end;
        let head = frames_to_trim(
            meta.timestamp,
            visible.unwrap_or_default(),
            meta.spec.sample_rate.get(),
        );
        let skip = head.max(u64::from(skip));
        if skip >= u64::from(meta.frames) {
            return Ok(Output::Advanced);
        }
        meta.end_timestamp = meta
            .source_geometry()
            .and_then(|span| span.position_at(u64::from(meta.frames)))
            .ok_or(DecodeError::InvalidData {
                detail: "invalid decoded PCM clock",
            })?;
        let keep = meta
            .spec
            .sample_count(FrameCount::new(usize::try_from(meta.frames)?))?
            .get();
        if samples.len() > keep {
            let mut retained = self.inner.pools.get::<VecKey<Sample<T>, 8>>();
            retained.try_extend(samples[..keep].iter().copied())?;
            samples = retained;
        }
        let mut chunk = Chunk::new(meta, samples)?;
        chunk.trim_start(FrameCount::new(usize::try_from(skip)?))?;
        Ok(Output::Chunk(Box::new(chunk)))
    }

    /// # Errors
    /// Returns a probe, codec or precision error.
    pub fn open<I: DecoderInput + 'static>(
        source: I,
        pools: PoolRegion<S>,
        admission: Admission,
        variant: Option<usize>,
        revision: u64,
        control: ReaderControl,
    ) -> DecodeResult<Self> {
        let mut source: BoxedSource = Box::new(source);
        let hint = probe_source_hint(&mut source, &ProbeHint::default(), &pools)?;
        let (codec, container) = resolve_codec_container(&hint)?;
        let config = DecoderConfig::<kithara_resampler::NoResamplerBackend, S>::builder()
            .pools(pools)
            .reader_control(control.clone())
            .build();
        let (demuxer, hold) = open_file_demuxer(source, codec, container, &config)?;
        let decoder = TypedDecoder::<T>::new(
            &demuxer.native_params,
            admission,
            demuxer.track_info().gapless,
        )?;
        let runtime = DecoderRuntime {
            pools: config.pools,
            byte_len_handle: None,
            hooks: None,
        };
        let mut inner = ComposedDecoder::new(demuxer, decoder, runtime);
        inner.source_revision = revision;
        inner.variant_index = variant;
        hold.commit();
        Ok(Self {
            tail: BufferedChunks::default(),
            inner,
            ready: GaplessOutput::new(),
            control,
        })
    }

    fn check_active(&mut self) -> DecodeResult<()> {
        if self.control.is_cancelled() {
            self.tail.clear();
            self.ready.clear();
            self.inner.prefill = Prefill::Complete;
            self.inner.output = None;
            return Err(DecodeError::Interrupted);
        }
        Ok(())
    }

    /// Poll input before each read. Use the updated profile for the visible interval.
    pub fn prepare(&mut self) {
        if self.ready.is_empty() {
            self.inner.prepare_next_chunk_with_wait(PrepareWait::Poll);
        }
    }

    #[must_use]
    pub fn profile(&self) -> GaplessProfile {
        GaplessProfile::new(self.inner.spec, self.inner.codec.track_info().gapless, None)
    }

    #[must_use]
    pub fn raw_origin(&self) -> Duration {
        self.inner
            .initial_pcm_origin()
            .map_or(Duration::ZERO, PcmOrigin::position)
    }

    /// Poll the same target or replace it with a new seek.
    /// # Errors
    /// Returns an input, seek or codec reset error.
    pub fn seek(&mut self, target: Duration, end: Option<Duration>) -> DecodeResult<Seek> {
        if let Prefill::Seeking(reason) = self.inner.prefill
            && matches!(self.inner.pending_seek_target, Some(SeekTrim::Nearest(t)) if t == target)
        {
            return Ok(self
                .inner
                .prepare_seek_with_wait(PrepareWait::Poll)?
                .unwrap_or(Seek::Pending(reason)));
        }
        self.tail.clear();
        self.ready.clear();
        let outcome = if let Some(duration) = end.filter(|end| target >= *end) {
            self.inner.past_eof = true;
            self.inner.prefill = Prefill::Needed;
            Seek::PastEof { duration }
        } else {
            self.inner.seek_selected(target, false, PrepareWait::Poll)?
        };
        self.inner.source_revision = self.inner.source_revision.wrapping_add(1);
        Ok(outcome)
    }

    delegate::delegate! {
        to self.inner {
            #[must_use]
            #[expr(self.inner.codec.format)]
            pub const fn format(&self) -> PcmFormat;
            #[must_use]
            #[expr(self.inner.spec)]
            pub const fn spec(&self) -> AudioSpec;
            #[must_use]
            #[expr(self.inner.source_revision)]
            pub const fn revision(&self) -> u64;
            #[must_use]
            pub fn duration(&self) -> Option<DecoderDuration>;
            #[must_use]
            #[call(source_media_origin)]
            pub fn media_origin(&self) -> Option<Duration>;
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "typed_tests.rs"]
mod tests;
