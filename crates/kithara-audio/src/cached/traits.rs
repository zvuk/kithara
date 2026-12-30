use std::num::NonZeroU32;

use kithara_audio_cache::{AudioCache, CacheElement, CacheError, TrackScope};
use kithara_bufpool::SampleBuffer;
use kithara_decode::TrackMetadata;
use kithara_events::EventBus;
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, AudioSpec, PlaneStorage};

use super::{
    CachedAudioReader, CachedChunk,
    staging::{Output, cache_error},
};
use crate::{
    AudioControl, AudioRead, AudioReadError, AudioReader, AudioSession, ChunkOutcome,
    FailureSource, ReadOutcome, SeekOutcome, SourceDiscontinuity, SourceRead,
};

type Buf<'buf, E> = Output<'buf, 'buf, E>;
type ReadRes<T = ReadOutcome> = Result<T, AudioReadError>;
type Wrap<R, S, B, C> = Result<CachedAudioReader<R, S, B, C>, CacheError>;

impl<R: AudioReader<C>, S: Send + Sync + 'static, B, C: CachedChunk<B>> AudioSession
    for CachedAudioReader<R, S, B, C>
where
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    delegate::delegate! {
        to self.inner {
            fn abr_handle(&self) -> Option<kithara_abr::AbrHandle>;
            fn duration(&self) -> Option<Duration>;
            fn event_bus(&self) -> &EventBus;
            fn is_preloaded(&self) -> bool;
            fn media_origin(&self) -> Option<Duration>;
            fn metadata(&self) -> &TrackMetadata;
            #[expr($.or(self.observed))]
            fn source_discontinuity(&self) -> Option<SourceDiscontinuity>;
            fn visible_origin(&self) -> Option<Duration>;
        }
    }
}

impl<R: AudioReader<C>, S: Send + Sync + 'static, B, C: CachedChunk<B>> AudioRead<C>
    for CachedAudioReader<R, S, B, C>
where
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    fn decoded_frontier(&self) -> Duration {
        self.position().max(self.inner.decoded_frontier())
    }

    fn next_chunk(&mut self) -> ReadRes<ChunkOutcome<C>> {
        self.sync()?;
        let position = self.position();
        if !self.inner.supports_chunks() || self.at_end() {
            return Ok(ChunkOutcome::Eof { position });
        }
        if let Some(cursor) = self.cache_cursor() {
            if let Some(frames) = self.lookup(cursor)? {
                return self.cached_chunk(cursor, frames);
            }
            if self.at_end() {
                return Ok(ChunkOutcome::Eof { position });
            }
        }
        self.align()?;
        self.pull_cached_chunk()
    }

    fn position(&self) -> Duration {
        self.cursor
            .position_at(0)
            .expect("invariant: validated cursor has a representable position")
    }

    fn read(&mut self, buf: &mut [B::Element]) -> ReadRes {
        self.read_into(Output::Interleaved(buf)).map(|(r, _)| r)
    }

    fn read_planar<'a>(&mut self, out: &'a mut [&'a mut [B::Element]]) -> ReadRes {
        self.read_into(Output::Planar(out)).map(|(r, _)| r)
    }

    fn terminal_failure(&mut self) -> Option<FailureSource> {
        self.failure.or_else(|| self.inner.terminal_failure())
    }

    delegate::delegate! {
        to self.inner {
            fn cached_span(&self) -> Duration;
            fn current_packet(&self) -> Option<AudioChunkInfo>;
            #[cfg(feature = "symphonia")]
            fn pcm_format(&self) -> Option<kithara_decode::PcmFormat>;
            fn supports_chunks(&self) -> bool;
        }
        to self {
            #[expr($.spec())]
            #[call(key)]
            fn spec(&self) -> AudioSpec;
            #[call(read_into)]
            fn read_with_source<'a>(&mut self, out: Buf<'a, B::Element>) -> ReadRes<SourceRead>;
        }
    }
}

impl<R: AudioReader<C>, S: Send + Sync + 'static, B, C: CachedChunk<B>> AudioControl
    for CachedAudioReader<R, S, B, C>
where
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    fn abort_seek(&mut self) {
        self.seek_pending = false;
        self.inner.abort_seek();
    }

    fn preload(&mut self) -> ReadRes<()> {
        self.sync()?;
        self.inner.preload().inspect_err(|e| self.fail(e))?;
        self.sync()
    }

    fn resume(&mut self, target: Duration) -> ReadRes<SeekOutcome> {
        self.seek_to(target, false)
    }

    fn seek(&mut self, target: Duration) -> ReadRes<SeekOutcome> {
        self.seek_to(target, true)
    }

    fn set_host_sample_rate(&mut self, rate: NonZeroU32) {
        if self.failure.is_none() && self.host_rate != Some(rate) {
            self.inner.set_host_sample_rate(rate);
            self.host_rate = Some(rate);
            let cur = self.inner.source_discontinuity();
            let spec = cur.map_or_else(|| self.inner.spec(), |s| *s.spec());
            let var = self.abr_variant().or(self.variant);
            if let Err(e) = self.reset_generation(cur.or(self.observed), spec, var) {
                self.fail(&cache_error(e));
            }
        }
    }
}

impl<R: AudioReader<C>, S: Send + Sync + 'static, B, C: CachedChunk<B>>
    From<CachedAudioReader<R, S, B, C>> for (R, AudioCache<S, B>)
where
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    fn from(r: CachedAudioReader<R, S, B, C>) -> Self {
        (r.inner, r.window.into_cache())
    }
}

/// Attach decoded-audio write-through on the reader's owning thread.
pub trait AudioCacheExt<S: Send + Sync + 'static, B: PlaneStorage = SampleBuffer> {
    /// # Errors
    /// Returns an error for an invalid scope, format, or position.
    fn wrap_reader<C, R>(self, reader: R, track_scope: TrackScope) -> Wrap<R, S, B, C>
    where
        C: CachedChunk<B>,
        R: AudioReader<C>;
}

impl<S: Send + Sync + 'static, B: PlaneStorage + Send + Sync + 'static> AudioCacheExt<S, B>
    for AudioCache<S, B>
where
    B::Element: CacheElement,
{
    fn wrap_reader<C, R>(self, reader: R, track_scope: TrackScope) -> Wrap<R, S, B, C>
    where
        C: CachedChunk<B>,
        R: AudioReader<C>,
    {
        CachedAudioReader::wrap(self, reader, track_scope)
    }
}
