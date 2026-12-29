use std::num::NonZeroU32;

use kithara_decode::TrackMetadata;
use kithara_events::EventBus;
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, AudioSpec};

use super::{
    super::{ReadChunk, chunk_position},
    Audio,
    read::source_end,
};
use crate::{
    AudioControl, AudioRead, AudioReadError, AudioSession, AudioSource, ChunkOutcome,
    FailureSource, Fetch, ReadBuffer, ReadOutcome, SeekOutcome, SourceDiscontinuity, SourceEnd,
    SourceRead, TrackFailureKind, TrackStep, map_decode_error_kind,
};

impl<S, C: ReadChunk> AudioRead<C> for Audio<S, C> {
    fn current_packet(&self) -> Option<AudioChunkInfo> {
        self.current_chunk.as_ref().map(ReadChunk::info)
    }

    fn cached_span(&self) -> Duration {
        self.playhead.cached()
    }

    fn decoded_frontier(&self) -> Duration {
        self.current_chunk
            .as_ref()
            .filter(|chunk| {
                !self.is_cancelled()
                    && self.failure.is_none()
                    && matches!(C::stale(chunk.info(), self.source.as_ref()), Ok(false))
            })
            .map_or_else(|| self.position(), |chunk| chunk.info().end_timestamp)
    }

    fn read_with_source<'a>(
        &mut self,
        output: ReadBuffer<'a, 'a, C::Element>,
    ) -> Result<SourceRead, AudioReadError> {
        self.read_into(output, true)
    }

    fn terminal_failure(&mut self) -> Option<FailureSource> {
        self.discard_stale();
        self.failure
            .map(|failure| FailureSource::Producer { failure })
    }

    fn supports_chunks(&self) -> bool {
        true
    }

    #[cfg(feature = "symphonia")]
    fn pcm_format(&self) -> Option<kithara_decode::PcmFormat> {
        self.native.map(|(_, format)| format)
    }

    delegate::delegate! {
        to self {
            fn spec(&self) -> AudioSpec;
            fn next_chunk(&mut self) -> Result<ChunkOutcome<C>, AudioReadError>;
            fn position(&self) -> Duration;
            fn read(&mut self, output: &mut [C::Element]) -> Result<ReadOutcome, AudioReadError>;
            fn read_planar<'a>(
                &mut self,
                output: &'a mut [&'a mut [C::Element]],
            ) -> Result<ReadOutcome, AudioReadError>;
        }
    }
}

impl<S, C: ReadChunk> AudioSession for Audio<S, C> {
    fn source_discontinuity(&self) -> Option<SourceDiscontinuity> {
        self.source.discontinuity()
    }

    fn event_bus(&self) -> &EventBus {
        self.emit.bus()
    }

    delegate::delegate! {
        to self {
            fn abr_handle(&self) -> Option<kithara_abr::AbrHandle>;
            fn media_origin(&self) -> Option<Duration>;
            fn visible_origin(&self) -> Option<Duration>;
            fn duration(&self) -> Option<Duration>;
            fn is_preloaded(&self) -> bool;
            fn metadata(&self) -> &TrackMetadata;
        }
    }
}

impl<S, C: ReadChunk> AudioControl for Audio<S, C> {
    fn abort_seek(&mut self) {
        self.seek_pending = false;
        self.release_seek_lock();
        self.source.abort_seek();
    }

    fn resume(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError> {
        let result = self.seek_controlled(position, false);
        self.seek_pending = false;
        result
    }

    fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError> {
        self.seek_controlled(position, false)
    }

    delegate::delegate! {
        to self {
            fn preload(&mut self) -> Result<(), AudioReadError>;
            fn set_host_sample_rate(&mut self, rate: NonZeroU32);
        }
    }
}

impl<S: 'static, C: ReadChunk> AudioSource for Audio<S, C> {
    type Chunk = C;

    fn abort_seek(&mut self) {
        AudioControl::abort_seek(self);
    }

    fn cancel_source(&mut self) {
        self.cancel.cancel();
        self.discard_stale();
    }

    fn commit_source_end(&mut self, end: SourceEnd, meta: AudioChunkInfo) {
        self.discard_stale();
        if self.failure.is_some() || !matches!(C::stale(meta, self.source.as_ref()), Ok(false)) {
            return;
        }
        self.source.commit_source_end(end, meta);
        if meta.frames == 0 {
            return;
        }
        self.playhead.advance(&chunk_position(&meta));
        self.commit_read(meta);
        self.publish_progress();
    }

    fn finish_deferred(&mut self) {
        self.source.finish_deferred();
        self.emit.flush();
    }

    fn finish_segment(&mut self) {
        self.source.finish_segment();
        self.publish_final_progress();
    }

    fn is_cancelled(&self) -> bool {
        Self::is_cancelled(self)
    }

    fn seek(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError> {
        AudioControl::seek(self, position)
    }

    fn seek_for_render(&mut self, position: Duration) -> Result<SeekOutcome, AudioReadError> {
        self.seek_controlled(position, true)
    }

    fn step_track(&mut self) -> TrackStep<C> {
        self.discard_stale();
        if let Some(failure) = self.failure {
            return TrackStep::Failed(failure);
        }
        if let Some(chunk) = self.current_chunk.take() {
            let applied = chunk
                .remaining(self.cursor.consumed_frames())
                .and_then(|chunk| {
                    chunk
                        .map(|chunk| {
                            let meta = chunk.info();
                            source_end(&meta, u64::from(meta.frames)).map(|end| (chunk, end))
                        })
                        .transpose()
                });
            match applied {
                Ok(Some((chunk, end))) => {
                    self.cursor.begin_chunk(&chunk);
                    return TrackStep::Produced(Fetch::rendered(chunk, end));
                }
                Ok(None) => {}
                Err(error) => {
                    let failure = TrackFailureKind::Decode {
                        kind: map_decode_error_kind(&error),
                    };
                    self.failure = Some(failure);
                    self.release_seek_lock();
                    return TrackStep::Failed(failure);
                }
            }
        }
        let step = self.source.step_track();
        let step = self.admit(step);
        match step {
            TrackStep::Produced(Fetch::NaturalEof) | TrackStep::Eof => {
                self.release_seek_lock();
                self.publish_final_progress();
            }
            TrackStep::Produced(Fetch::Failure { failure }) | TrackStep::Failed(failure) => {
                self.failure = Some(failure);
                self.release_seek_lock();
            }
            TrackStep::Produced(Fetch::Data { ref data, .. }) => self.cursor.begin_chunk(data),
            TrackStep::Blocked(_) | TrackStep::StateChanged => {}
        }
        step
    }

    delegate::delegate! {
        to self {
            fn set_host_sample_rate(&mut self, rate: NonZeroU32);
            fn media_origin(&self) -> Option<Duration>;
            fn media_end(&self) -> Option<Duration>;
            fn visible_origin(&self) -> Option<Duration>;
        }
        to self.source {
            fn native_pcm_basis(&self) -> Option<AudioChunkInfo>;
            fn host_sample_rate(&self) -> Option<NonZeroU32>;
            fn discontinuity(&self) -> Option<SourceDiscontinuity>;
            fn prepare_deferred(&mut self) -> Option<AudioSpec>;
            fn warm_up(&mut self);
        }
    }
}
