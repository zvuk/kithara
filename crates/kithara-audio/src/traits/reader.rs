use std::num::NonZeroU32;

use kithara_decode::TrackMetadata;
use kithara_events::EventBus;
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec};

use super::{
    AudioReadError, ChunkOutcome, FailureSource, ReadOutcome, SeekOutcome, SourceDiscontinuity,
};
use crate::{ReadBuffer, ReadChunk};

mod kithara {
    pub(crate) use kithara_test_macros::mock;
}

/// Buffer read with its first packet and the number of skipped packet frames.
pub type SourceRead = (ReadOutcome, Option<(AudioChunkInfo, u64)>);

pub trait AudioRead<C: ReadChunk = AudioChunk> {
    /// Return a packet that identifies the current source and variant.
    /// Return `None` until the reader can confirm the packet identity.
    fn current_packet(&self) -> Option<AudioChunkInfo> {
        None
    }

    /// Cached span: the timestamp up to which the source's bytes are on disk
    /// and need no further network. Unrelated to [`Self::position`] - bytes
    /// land ahead of the decoder. Readers with no download side report `0`.
    fn cached_span(&self) -> Duration {
        Duration::from_secs(0)
    }

    /// Decoded-ahead frontier: the timestamp up to which audio has been
    /// decoded and is ready to play. Always `>=` [`Self::position`].
    /// Authoritative source for the buffered/playable window; non-adaptive
    /// or chunk-less readers can report `0`.
    fn decoded_frontier(&self) -> Duration {
        Duration::from_secs(0)
    }

    /// Read a decoded chunk with metadata, yielding the unread tail of a partial [`AudioRead::read`].
    /// Returns a chunk or natural EOF; the default reports immediate EOF without chunk-level support.
    ///
    /// # Errors
    /// Returns terminal source failures with the same semantics as [`Self::read`].
    fn next_chunk(&mut self) -> Result<ChunkOutcome<C>, AudioReadError> {
        Ok(ChunkOutcome::Eof {
            position: self.position(),
        })
    }

    /// Precision and origin of the admitted software decoder.
    #[cfg(feature = "symphonia")]
    fn pcm_format(&self) -> Option<kithara_decode::PcmFormat> {
        None
    }

    fn position(&self) -> Duration;

    /// Read interleaved samples, driving the source on its owning thread and copying available PCM.
    /// [`ReadOutcome`] distinguishes data from natural EOF; count is samples, or count/channels frames.
    ///
    /// # Errors
    /// Terminal source I/O, decoder or backend failures persist on subsequent reads.
    fn read(&mut self, buf: &mut [C::Element]) -> Result<ReadOutcome, AudioReadError>;

    /// Read deinterleaved (planar) audio samples.
    ///
    /// Drives the source on its owning thread. Each slice in `output` corresponds to one
    /// channel. The returned [`ReadOutcome`] has the same semantics as
    /// [`Self::read`]; `count` is frames-per-channel.
    ///
    /// # Errors
    ///
    /// Same as [`Self::read`] - terminal source failures are surfaced
    /// as `Err(AudioReadError)`.
    fn read_planar<'a>(
        &mut self,
        output: &'a mut [&'a mut [C::Element]],
    ) -> Result<ReadOutcome, AudioReadError>;

    /// Read one continuous track and lane interval. Chunk readers must report
    /// the first packet to enable chunk replay from buffered PCM.
    ///
    /// # Errors
    /// Returns the same failures as [`Self::read`] and [`Self::read_planar`].
    fn read_with_source<'a>(
        &mut self,
        output: ReadBuffer<'a, 'a, C::Element>,
    ) -> Result<SourceRead, AudioReadError> {
        let read = match output {
            ReadBuffer::Interleaved(samples) => self.read(samples)?,
            ReadBuffer::Planar(planes) => self.read_planar(planes)?,
        };
        Ok((read, None))
    }

    fn spec(&self) -> AudioSpec;

    /// Settle cancellation and release pending reads before a cache lookup.
    fn terminal_failure(&mut self) -> Option<FailureSource> {
        None
    }

    /// Chunk producers must return true to enable cached chunk reads.
    /// Relays must forward the inner capability.
    fn supports_chunks(&self) -> bool {
        false
    }
}

#[cfg(any(test, feature = "mock"))]
#[kithara::mock(api = AudioReadMock, mirror = AudioRead)]
pub trait FloatRead {
    fn position(&self) -> Duration;
    fn read(&mut self, buf: &mut [f32]) -> Result<ReadOutcome, AudioReadError>;

    fn read_planar<'a>(
        &mut self,
        output: &'a mut [&'a mut [f32]],
    ) -> Result<ReadOutcome, AudioReadError>;

    fn spec(&self) -> AudioSpec;
}

#[kithara::mock(api = AudioSessionMock)]
pub trait AudioSession {
    /// Runtime ABR handle for the underlying stream.
    ///
    /// Adaptive readers (HLS) return `Some(handle)` so the queue/FFI can
    /// drive `set_mode` / `set_max_bandwidth_bps` mid-playback. Default
    /// `None` for non-adaptive readers (file, test fixtures).
    fn abr_handle(&self) -> Option<kithara_abr::AbrHandle> {
        None
    }

    fn duration(&self) -> Option<Duration>;

    fn event_bus(&self) -> &EventBus;

    /// Whether initial preparation was requested for this reader.
    fn is_preloaded(&self) -> bool {
        false
    }

    /// Raw decoded-source coordinate of content zero: track-media zero past the codec's leading frames, so every variant of one stream shares it.
    fn media_origin(&self) -> Option<Duration> {
        None
    }

    fn metadata(&self) -> &TrackMetadata;

    /// Current source generation, including same-format discontinuities.
    fn source_discontinuity(&self) -> Option<SourceDiscontinuity> {
        None
    }

    /// Original raw coordinate of the first visible PCM frame.
    fn visible_origin(&self) -> Option<Duration> {
        None
    }
}

#[kithara::mock(api = AudioControlMock)]
pub trait AudioControl {
    /// Release a seek that the consumer rejected before the first output.
    fn abort_seek(&mut self) {}

    /// Prepare initial input on the chain's owning thread.
    /// Pending input and natural EOF do not constitute setup failures.
    ///
    /// # Errors
    /// Returns a source or decoder failure.
    fn preload(&mut self) -> Result<(), AudioReadError> {
        Ok(())
    }

    /// Realign the decoder after cached playback without a second seek completion.
    /// Readers that publish seek events must suppress completion for this operation.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::seek`].
    fn resume(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError> {
        self.seek(position)
    }

    /// Seek to the given position.
    ///
    /// [`SeekOutcome::Landed`] carries the actual landing; [`SeekOutcome::PastEof`]
    /// means the target exceeds the duration. [`SeekOutcome::Pending`] retains
    /// the operation for the next owning-thread preparation pass.
    ///
    /// # Errors
    ///
    /// Returns a source, format-boundary rebuild, or decoder-search failure.
    fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError>;

    /// Set the target sample rate of the audio host.
    ///
    /// Used for dynamic updates when the host sample rate changes at runtime.
    fn set_host_sample_rate(&mut self, _sample_rate: NonZeroU32) {}
}

/// Primary interface for reading and controlling decoded audio.
///
/// **Terminal-state contract.** Three failure-mode-agnostic outcomes
/// are distinguishable by the caller:
///
/// - `Ok(ReadOutcome::Frames { .. })` - reader is alive and produced frames.
/// - `Ok(ReadOutcome::Eof { .. })` - natural end of stream.
/// - `Err(AudioReadError)` - decoder or channel failure.
pub trait AudioReader<C: ReadChunk = AudioChunk>:
    AudioRead<C> + AudioSession + AudioControl + Send
{
}

impl<T, C: ReadChunk> AudioReader<C> for T where T: AudioRead<C> + AudioSession + AudioControl + Send
{}
