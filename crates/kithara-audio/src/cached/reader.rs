use std::{
    marker::PhantomData,
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_audio_cache::{
    AudioCache, AudioCacheReader, CacheElement, CacheError, MaterializationKey, MaterializedAudio,
    TrackScope,
};
use kithara_bufpool::SampleBuffer;
use kithara_decode::{DecodeError, TrackMetadata};
use kithara_events::{EventBus, EventReceiver, TryRecvError};
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, PlaneStorage, SourceSpan};

use super::{
    CachedChunk,
    staging::{
        Input, Output, Window, cache_error, frame, grid_frame, project, seek_error, time_point,
    },
};
use crate::{
    AudioControl, AudioEvent, AudioRead, AudioReadError, AudioReader, AudioSession, ChunkOutcome,
    FailureSource, PendingReason, ReadOutcome, SeekOutcome, SourceDiscontinuity, TrackFailureKind,
};

enum Decoder {
    Aligned,
    Detached,
    Seeking,
    Resuming,
    Bypass,
}

/// Decode on the owning thread and share immutable PCM windows with callbacks.
#[non_exhaustive]
pub struct CachedAudioReader<
    R,
    S: Send + Sync + 'static,
    B: PlaneStorage = SampleBuffer,
    C = AudioChunk,
> {
    chunk: PhantomData<fn() -> C>,
    pub(super) inner: R,
    pub(super) window: Window<S, B>,
    decoder: Decoder,
    events: EventReceiver<AudioEvent>,
    eof: Option<Duration>,
    failure: Option<FailureSource>,
    host_rate: Option<NonZeroU32>,
    identified: bool,
    observed: Option<SourceDiscontinuity>,
    variant: Option<usize>,
    cursor: SourceSpan,
}

impl<R, S, B, C> CachedAudioReader<R, S, B, C>
where
    R: AudioReader<C>,
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
    C: CachedChunk<B>,
{
    fn abr_variant(&self) -> Option<usize> {
        self.inner
            .abr_handle()
            .and_then(|h| h.current_variant_index())
    }

    fn align(&mut self) -> Result<(), AudioReadError> {
        if matches!(self.decoder, Decoder::Detached) {
            self.decoder = Decoder::Resuming;
            self.seek_decoder(self.position())?;
        }
        Ok(())
    }

    /// Apply a source revision before the next read.
    ///
    /// # Errors
    /// Returns an error if the new key or timeline is invalid.
    pub fn apply_discontinuity(&mut self, change: SourceDiscontinuity) -> Result<(), CacheError> {
        self.reset_generation(
            Some(change),
            *change.spec(),
            self.abr_variant().or(self.variant),
        )
    }

    #[must_use]
    pub const fn cache(&self) -> &AudioCache<S, B> {
        &self.window.cache
    }

    fn cache_cursor(&self) -> Option<usize> {
        if !matches!(self.decoder, Decoder::Aligned | Decoder::Detached) {
            return None;
        }
        let (index, denominator) = project(self.cursor, self.spec())?.source_ratio_at(0)?;
        (denominator.get() == 1)
            .then(|| usize::try_from(index).ok())
            .flatten()
    }

    fn cache_point(&self, index: usize) -> Result<SourceSpan, AudioReadError> {
        let index = u64::try_from(index).map_err(|_| cache_error(CacheError::Configuration))?;
        SourceSpan::new(index, index, self.spec().sample_rate, 1)
            .ok_or_else(|| cache_error(CacheError::Configuration))
    }

    fn cached_chunk(
        &mut self,
        cursor: usize,
        count: usize,
    ) -> Result<ChunkOutcome<C>, AudioReadError> {
        let frames = u32::try_from(count).map_err(DecodeError::from)?;
        let mut samples = self.window.chunk_buffer(count).map_err(cache_error)?;
        let span = self
            .window
            .hit(&mut Output::Interleaved(&mut samples), cursor, count)?;
        let end = cursor
            .checked_add(count)
            .ok_or_else(|| cache_error(CacheError::Configuration))?;
        let next = self.cache_point(end)?;
        let offset = u64::try_from(cursor).map_err(DecodeError::from)?;
        let end_timestamp = span.position_at(u64::from(frames)).ok_or_else(seek_error)?;
        let info = AudioChunkInfo {
            spec: self.spec(),
            frames,
            timestamp: span.position_at(0).ok_or_else(seek_error)?,
            end_timestamp,
            frame_offset: offset,
            lane_frame: offset,
            source_span: Some(span),
            mapping_revision: span.mapping_revision(),
            render_revision: span.render_revision(),
            variant_index: self.variant,
            source_revision: self.observed.map_or(0, |source| source.revision()),
            media_origin: self.media_origin(),
            visible_origin: self.visible_origin(),
            end_of_track: self.eof == Some(end_timestamp),
            ..AudioChunkInfo::default()
        };
        let chunk = C::from_cached(info, samples)?;
        self.cursor = next;
        self.decoder = Decoder::Detached;
        Ok(ChunkOutcome::Chunk(Box::new(chunk)))
    }

    fn at_end(&self) -> bool {
        !matches!(self.decoder, Decoder::Seeking | Decoder::Resuming)
            && self.eof.is_some_and(|end| self.position() >= end)
    }

    fn decoded_position(&mut self, position: Duration, end: Option<usize>) {
        self.cursor = time_point(position);
        self.decoder = Decoder::Bypass;
        if let Some(end) = end {
            let point = self.cache_point(end);
            if let Ok(point) = point
                && point.position_at(0) == Some(position)
            {
                self.cursor = point;
                self.decoder = Decoder::Aligned;
            }
        }
    }

    fn fail(&mut self, error: &AudioReadError) {
        let source = match error {
            AudioReadError::Stream { source, .. } => *source,
            AudioReadError::Decode(error) => FailureSource::Producer {
                failure: TrackFailureKind::Decode {
                    kind: crate::map_decode_error_kind(error),
                },
            },
        };
        self.failure.get_or_insert(source);
        self.window.clear_pending();
    }

    fn finish(&mut self, position: Duration) -> Result<(), AudioReadError> {
        let end = grid_frame(self.spec(), position);
        self.decoded_position(position, end);
        self.eof = Some(position);
        if let Some(end) = end {
            self.window.finish(end)
        } else {
            self.window.clear_pending();
            Ok(())
        }
    }

    #[must_use]
    pub const fn key(&self) -> &MaterializationKey {
        &self.window.key
    }

    fn lookup(&mut self, cursor: usize) -> Result<Option<usize>, AudioReadError> {
        let pf = self.cache().page_frames();
        let index = cursor / pf;
        if !self.identified || !self.window.lookup(index)? {
            return Ok(None);
        }
        let valid = self
            .open_rt_reader()
            .page(index)
            .map_err(|_| cache_error(CacheError::Configuration))?
            .valid_frames();
        if valid < pf {
            let end = u64::try_from(index * pf + valid)
                .map_err(|_| cache_error(CacheError::Configuration))?;
            self.eof = Some(self.spec().duration_for(end).map_err(DecodeError::from)?);
        }
        let available = valid.saturating_sub(cursor % pf);
        let frames = match self.eof {
            Some(end) => available.min(
                frame(self.spec(), end)
                    .map_err(cache_error)?
                    .saturating_sub(cursor),
            ),
            None => available,
        };
        Ok((frames > 0).then_some(frames))
    }

    /// Borrow the most recent pinned window without allocating.
    #[must_use]
    pub fn open_rt_reader(&self) -> AudioCacheReader<'_, B> {
        self.window.pinned.reader()
    }

    /// Pin pages for an independent consumer.
    ///
    /// # Errors
    /// Returns an error for an invalid window or generation.
    pub fn pin_window(&mut self, pages: Range<usize>) -> Result<MaterializedAudio<B>, CacheError> {
        self.sync_generation()?;
        if self.failure.is_some() {
            return Err(CacheError::Cancelled);
        }
        let pages = if self.identified { pages } else { 0..0 };
        self.window.cache.pin(&self.window.key, pages)
    }
}

impl<R, S, B, C> CachedAudioReader<R, S, B, C>
where
    R: AudioReader<C>,
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
    C: CachedChunk<B>,
{
    fn preroll(
        &mut self,
        span: Option<SourceSpan>,
        frames: usize,
    ) -> Result<usize, AudioReadError> {
        if !matches!(self.decoder, Decoder::Resuming) {
            return Ok(0);
        }
        let target = self.cursor;
        let skip = (|| {
            let span = span?;
            let count = u64::try_from(frames).ok()?;
            if span.output_frames() != count {
                return None;
            }
            let target = target.elapsed_at(0, Duration::ZERO)?;
            let start = span.elapsed_at(0, Duration::ZERO)?;
            if start == target {
                return Some(0);
            }
            if start > target {
                return None;
            }
            if span.elapsed_at(count, Duration::ZERO)? <= target {
                return Some(frames);
            }
            let skip = span.output_nearest_since(0, Duration::ZERO, target)??;
            (span.elapsed_at(skip, Duration::ZERO)? == target)
                .then(|| usize::try_from(skip).ok())
                .flatten()
        })()
        .ok_or_else(seek_error);
        skip.inspect_err(|error| self.fail(error))
    }

    fn read_into(
        &mut self,
        mut output: Output<'_, '_, B::Element>,
    ) -> Result<ReadOutcome, AudioReadError> {
        self.sync()?;
        let channels = self.spec().channel_count().map_err(DecodeError::from)?;
        let scale = match &output {
            Output::Interleaved(_) => channels.get(),
            Output::Planar(_) => 1,
        };
        let want = output.capacity()? / scale;
        let position = self.position();
        if self.at_end() {
            return Ok(ReadOutcome::Eof { position });
        }
        if want == 0 {
            return Ok(ReadOutcome::Pending {
                position,
                reason: PendingReason::Buffering,
            });
        }
        if let Some(cursor) = self.cache_cursor() {
            if let Some(available) = self.lookup(cursor)? {
                let frames = available.min(want);
                let count = NonZeroUsize::new(frames * scale)
                    .ok_or_else(|| cache_error(CacheError::Configuration))?;
                let span = self.window.hit(&mut output, cursor, frames)?;
                self.cursor = self.cache_point(cursor + frames)?;
                self.decoder = Decoder::Detached;
                return Ok(ReadOutcome::Frames {
                    count,
                    position: self.position(),
                    source_span: Some(span),
                });
            }
            if self.at_end() {
                return Ok(ReadOutcome::Eof { position });
            }
        }
        self.align()?;
        let limit = want * scale;
        loop {
            let result = output
                .decode::<C>(&mut self.inner, limit)
                .inspect_err(|e| self.fail(e))?;
            let changed = self.sync_generation().map_err(cache_error)?;
            match result {
                ReadOutcome::Frames {
                    count,
                    position,
                    source_span,
                } => {
                    if count.get() > limit {
                        return Err(cache_error(CacheError::Configuration));
                    }
                    let packet_matches = match self.inner.decoded_source() {
                        Some((revision, variant)) => self
                            .reconcile_packet(revision, self.inner.spec(), variant)
                            .map_err(cache_error)?,
                        None => true,
                    };
                    self.identified |= packet_matches;
                    let Some(geometry) = source_span else {
                        self.preroll(None, 0)?;
                        self.window.clear_pending();
                        self.decoded_position(position, None);
                        return Ok(ReadOutcome::Frames {
                            count,
                            position,
                            source_span,
                        });
                    };
                    let n = usize::try_from(geometry.output_frames())
                        .map_err(|_| cache_error(CacheError::Configuration))?;
                    let scale = match &output {
                        Output::Interleaved(_) if n > 0 && count.get().is_multiple_of(n) => {
                            count.get() / n
                        }
                        Output::Planar(_) if count.get() == n => 1,
                        _ => return Err(cache_error(CacheError::Configuration)),
                    };
                    if !changed
                        && matches!(output, Output::Interleaved(_))
                        && scale != usize::from(self.spec().channels())
                    {
                        return Err(cache_error(CacheError::Configuration));
                    }
                    let skip = self.preroll(source_span, n)?;
                    if skip >= n {
                        self.check_failure()?;
                        continue;
                    }
                    let span = if skip == 0 {
                        source_span
                    } else {
                        output.trim(skip * scale..count.get());
                        Some(
                            source_span
                                .and_then(|span| {
                                    span.for_output_range(
                                        u64::try_from(skip).ok()?..u64::try_from(n).ok()?,
                                    )
                                })
                                .ok_or_else(seek_error)
                                .inspect_err(|error| self.fail(error))?,
                        )
                    };
                    let written = n - skip;
                    let admit = packet_matches && !changed && self.failure.is_none();
                    let end =
                        self.window
                            .append(output.samples(), written, span, position, admit)?;
                    self.decoded_position(position, end);
                    let count = NonZeroUsize::new(written * scale)
                        .ok_or_else(|| cache_error(CacheError::Configuration))?;
                    return Ok(ReadOutcome::Frames {
                        count,
                        position,
                        source_span: span,
                    });
                }
                ReadOutcome::Eof { position } => {
                    self.check_failure()?;
                    self.finish(position)?;
                }
                ReadOutcome::Pending { reason, .. } => {
                    self.check_failure()?;
                    return Ok(ReadOutcome::Pending {
                        reason,
                        position: self.position(),
                    });
                }
            }
            return Ok(result);
        }
    }

    /// Return the available reverse prefix before the first cache miss.
    ///
    /// # Errors
    /// Returns an error for an invalid page or generation.
    pub fn read_reverse_planar(
        &mut self,
        end: usize,
        output: &mut [&mut [B::Element]],
    ) -> Result<usize, AudioReadError> {
        self.sync()?;
        if !self.identified
            || self
                .eof
                .is_some_and(|eof| frame(self.spec(), eof).is_ok_and(|eof| end > eof))
        {
            return Ok(0);
        }
        self.window.reverse(end, output)
    }
}

impl<R, S, B, C> CachedAudioReader<R, S, B, C>
where
    R: AudioReader<C>,
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
    C: CachedChunk<B>,
{
    fn reconcile_packet(
        &mut self,
        revision: u64,
        spec: AudioSpec,
        packet_variant: Option<usize>,
    ) -> Result<bool, CacheError> {
        let current = self.inner.source_discontinuity();
        let session_variant = self.abr_variant();
        let variant = session_variant.or(packet_variant).or(self.variant);
        if current.is_some_and(|source| source.revision() != revision)
            || (current.is_some() && spec != self.spec())
            || session_variant
                .zip(packet_variant)
                .is_some_and(|(current, packet)| current != packet)
        {
            self.window.clear_pending();
            return Ok(false);
        }
        let change = SourceDiscontinuity::new(revision, spec);
        if self.observed.map(|source| source.revision()) != Some(revision)
            || spec != self.spec()
            || variant != self.variant
        {
            self.reset_generation(Some(current.unwrap_or(change)), spec, variant)?;
        } else if current.is_none() {
            self.observed = Some(change);
        }
        Ok(true)
    }

    fn reset_generation(
        &mut self,
        source: Option<SourceDiscontinuity>,
        spec: AudioSpec,
        variant: Option<usize>,
    ) -> Result<(), CacheError> {
        if self.spec().sample_rate != spec.sample_rate
            && matches!(self.decoder, Decoder::Detached | Decoder::Resuming)
        {
            let at = spec
                .frame_at(self.position())
                .map_err(|_| CacheError::Configuration)?;
            self.cursor =
                SourceSpan::new(at, at, spec.sample_rate, 1).ok_or(CacheError::Configuration)?;
            self.decoder = Decoder::Detached;
        }
        let next = self
            .key()
            .revision()
            .checked_add(1)
            .ok_or(CacheError::Configuration)?;
        let revision = source.map_or(0, |source| source.revision());

        self.window.reset(
            next.max(revision),
            SourceDiscontinuity::new(revision, spec),
            variant,
        )?;
        self.eof = None;
        self.observed = source;
        self.variant = variant;
        Ok(())
    }

    fn seek_decoder(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        let result = self.inner.seek(target).inspect_err(|e| self.fail(e))?;
        self.sync()?;
        if matches!(self.decoder, Decoder::Resuming) {
            let landing = match result {
                SeekOutcome::Landed { landed_at, .. } => Some(landed_at),
                SeekOutcome::PastEof { duration, .. } => Some(duration),
                SeekOutcome::Pending { .. } => None,
            };
            if landing.is_some_and(|landing| {
                landing.saturating_sub(self.position()) > Duration::from_nanos(1)
            }) {
                let error = seek_error();
                self.fail(&error);
                return Err(error);
            }
            return Ok(result);
        }
        match result {
            SeekOutcome::Landed { landed_at, .. } => {
                self.decoded_position(landed_at, grid_frame(self.spec(), landed_at))
            }
            SeekOutcome::PastEof { duration, .. } => self.finish(duration)?,
            SeekOutcome::Pending { .. } => {}
        }
        Ok(result)
    }

    fn check_failure(&self) -> Result<(), AudioReadError> {
        if let Some(source) = self.failure {
            return Err(AudioReadError::Stream {
                source,
                what: "read decoded source",
            });
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<bool, AudioReadError> {
        let changed = self.sync_generation().map_err(cache_error)?;
        self.check_failure()?;
        Ok(changed)
    }

    fn sync_generation(&mut self) -> Result<bool, CacheError> {
        if let Some(failure) = self.terminal_failure() {
            self.failure = Some(failure);
            self.window.clear_pending();
            return Ok(true);
        }
        let session_variant = self.abr_variant();
        let mut variant = session_variant.or(self.variant);
        let current = self.inner.source_discontinuity();
        let mut changed = self.inner.spec() != self.spec()
            || variant.is_some_and(|variant| Some(variant) != self.variant)
            || current.is_some_and(|source| Some(source) != self.observed);
        loop {
            match self.events.try_recv() {
                Ok(env) => match env.event {
                    AudioEvent::DecoderReady {
                        variant: reported, ..
                    } => {
                        let reported = reported
                            .map(usize::try_from)
                            .transpose()
                            .map_err(|_| CacheError::Configuration)?;
                        variant = session_variant.or(reported).or(variant);
                        changed = true;
                    }
                    AudioEvent::FormatChanged { .. } => changed = true,
                    AudioEvent::TrackFailed { failure } => {
                        self.failure
                            .get_or_insert(FailureSource::Producer { failure });
                    }
                    _ => {}
                },
                Err(TryRecvError::Lagged(_)) => changed = true,
                Err(_) => break,
            }
        }
        if changed {
            self.reset_generation(
                current.or(self.observed),
                self.inner.spec(),
                variant.or(self.variant),
            )?;
        }
        if self.failure.is_some() {
            self.window.clear_pending();
            return Ok(true);
        }
        Ok(changed)
    }
}

impl<R, S, B, C> AudioSession for CachedAudioReader<R, S, B, C>
where
    R: AudioReader<C>,
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
    C: CachedChunk<B>,
{
    fn source_discontinuity(&self) -> Option<SourceDiscontinuity> {
        self.inner.source_discontinuity().or(self.observed)
    }

    delegate::delegate! {
        to self.inner {
            fn abr_handle(&self) -> Option<kithara_abr::AbrHandle>;
            fn duration(&self) -> Option<Duration>;
            fn event_bus(&self) -> &EventBus;
            fn is_preloaded(&self) -> bool;
            fn media_origin(&self) -> Option<Duration>;
            fn metadata(&self) -> &TrackMetadata;
            fn visible_origin(&self) -> Option<Duration>;
        }
    }
}

impl<R, S, B, C> AudioRead<C> for CachedAudioReader<R, S, B, C>
where
    R: AudioReader<C>,
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
    C: CachedChunk<B>,
{
    fn cached_span(&self) -> Duration {
        self.inner.cached_span()
    }

    fn decoded_frontier(&self) -> Duration {
        self.position().max(self.inner.decoded_frontier())
    }

    #[cfg(feature = "symphonia")]
    fn pcm_format(&self) -> Option<kithara_decode::PcmFormat> {
        self.inner.pcm_format()
    }

    fn next_chunk(&mut self) -> Result<ChunkOutcome<C>, AudioReadError> {
        self.sync()?;
        if !self.inner.supports_chunks() || self.at_end() {
            return Ok(ChunkOutcome::Eof {
                position: self.position(),
            });
        }
        if let Some(cursor) = self.cache_cursor() {
            if let Some(frames) = self.lookup(cursor)? {
                return self.cached_chunk(cursor, frames);
            }
            if self.at_end() {
                return Ok(ChunkOutcome::Eof {
                    position: self.position(),
                });
            }
        }
        self.align()?;
        loop {
            let result = self.inner.next_chunk().inspect_err(|e| self.fail(e))?;
            self.sync_generation().map_err(cache_error)?;
            match result {
                ChunkOutcome::Chunk(chunk) => {
                    let meta = chunk.info();
                    let admit = self.failure.is_none()
                        && self
                            .reconcile_packet(meta.source_revision, meta.spec, meta.variant_index)
                            .map_err(cache_error)?;
                    self.identified |= admit;
                    let frames = usize::try_from(meta.frames).map_err(DecodeError::from)?;
                    let skip = self.preroll(meta.source_geometry(), frames)?;
                    let chunk = if skip == 0 {
                        chunk
                    } else {
                        let skipped = u64::try_from(skip).map_err(DecodeError::from)?;
                        let Some(tail) = (*chunk)
                            .remaining(skipped)
                            .map_err(AudioReadError::from)
                            .inspect_err(|error| self.fail(error))?
                        else {
                            self.check_failure()?;
                            continue;
                        };
                        Box::new(tail)
                    };
                    let end = {
                        let samples = chunk.interleaved()?;
                        self.window.append(
                            Input::Interleaved(&samples),
                            frames - skip,
                            chunk.info().source_geometry(),
                            meta.end_timestamp,
                            admit,
                        )?
                    };
                    self.decoded_position(meta.end_timestamp, end);
                    return Ok(ChunkOutcome::Chunk(chunk));
                }
                ChunkOutcome::Eof { position } => {
                    self.check_failure()?;
                    self.finish(position)?;
                    return Ok(ChunkOutcome::Eof { position });
                }
                ChunkOutcome::Pending { reason, .. } => {
                    self.check_failure()?;
                    return Ok(ChunkOutcome::Pending {
                        reason,
                        position: self.position(),
                    });
                }
            }
        }
    }

    fn position(&self) -> Duration {
        self.cursor
            .position_at(0)
            .expect("invariant: validated cursor has a representable position")
    }

    fn read(&mut self, buf: &mut [B::Element]) -> Result<ReadOutcome, AudioReadError> {
        self.read_into(Output::Interleaved(buf))
    }

    fn read_planar<'a>(
        &mut self,
        output: &'a mut [&'a mut [B::Element]],
    ) -> Result<ReadOutcome, AudioReadError> {
        self.read_into(Output::Planar(output))
    }

    fn spec(&self) -> AudioSpec {
        self.key().spec()
    }

    fn decoded_source(&self) -> Option<(u64, Option<usize>)> {
        self.observed
            .map(|source| (source.revision(), self.variant))
    }

    fn terminal_failure(&mut self) -> Option<FailureSource> {
        self.failure.or_else(|| self.inner.terminal_failure())
    }

    fn supports_chunks(&self) -> bool {
        self.inner.supports_chunks()
    }
}

impl<R, S, B, C> AudioControl for CachedAudioReader<R, S, B, C>
where
    R: AudioReader<C>,
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
    C: CachedChunk<B>,
{
    fn preload(&mut self) -> Result<(), AudioReadError> {
        self.sync()?;
        self.inner.preload().inspect_err(|e| self.fail(e))?;
        self.sync()?;
        Ok(())
    }

    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        self.sync()?;
        if let Some(cursor) = grid_frame(self.spec(), target)
            && !matches!(self.decoder, Decoder::Seeking)
            && self.eof.is_none_or(|end| target < end)
            && self.lookup(cursor)?.is_some()
        {
            self.cursor = self.cache_point(cursor)?;
            self.decoder = Decoder::Detached;
            return Ok(SeekOutcome::Landed {
                target,
                landed_at: self.position(),
            });
        }
        self.decoder = Decoder::Seeking;
        self.seek_decoder(target)
    }

    fn set_host_sample_rate(&mut self, rate: NonZeroU32) {
        if self.failure.is_none() && self.host_rate != Some(rate) {
            self.inner.set_host_sample_rate(rate);
            self.host_rate = Some(rate);
            let source = self.inner.source_discontinuity().or(self.observed);
            if let Err(error) = self.reset_generation(
                source,
                self.inner.spec(),
                self.abr_variant().or(self.variant),
            ) {
                self.fail(&cache_error(error));
            }
        }
    }
}

impl<R, S, B, C> From<CachedAudioReader<R, S, B, C>> for (R, AudioCache<S, B>)
where
    R: AudioReader<C>,
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
    C: CachedChunk<B>,
{
    fn from(reader: CachedAudioReader<R, S, B, C>) -> Self {
        (reader.inner, reader.window.into_cache())
    }
}

/// Attach decoded-audio write-through on the reader's owning thread.
pub trait AudioCacheExt<S: Send + Sync + 'static, B: PlaneStorage = SampleBuffer> {
    /// # Errors
    /// Returns an error for an invalid scope, format, or position.
    fn wrap_reader<C: CachedChunk<B>, R: AudioReader<C>>(
        self,
        reader: R,
        track_scope: TrackScope,
    ) -> Result<CachedAudioReader<R, S, B, C>, CacheError>;
}

impl<S, B> AudioCacheExt<S, B> for AudioCache<S, B>
where
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    fn wrap_reader<C: CachedChunk<B>, R: AudioReader<C>>(
        self,
        reader: R,
        track_scope: TrackScope,
    ) -> Result<CachedAudioReader<R, S, B, C>, CacheError> {
        let observed = reader.source_discontinuity();
        let revision = observed.map_or(0, |source| source.revision());
        let variant = reader.abr_handle().and_then(|h| h.current_variant_index());
        let identified = !reader.supports_chunks() || variant.is_some();
        let cursor = time_point(reader.position());
        let events = reader.event_bus().subscribe::<AudioEvent>();
        let window = Window::try_new(self, track_scope, reader.spec(), revision, variant)?;
        Ok(CachedAudioReader {
            chunk: PhantomData,
            cursor,
            events,
            observed,
            variant,
            window,
            decoder: Decoder::Aligned,
            eof: None,
            failure: None,
            host_rate: None,
            identified,
            inner: reader,
        })
    }
}
