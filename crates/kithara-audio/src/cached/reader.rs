use std::{
    marker::PhantomData,
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_audio_cache::{
    AudioCache, AudioCacheReader, CacheElement, CacheError, MaterializationKey, MaterializedAudio,
    ScanReuse, TrackScope,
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
    AudioControl, AudioEvent, AudioLaneEvent, AudioRead, AudioReadError, AudioReader, AudioSession,
    ChunkOutcome, DecoderChangeCause, DecoderEvent, FailureSource, PendingReason, ReadOutcome,
    SeekOutcome, SourceDiscontinuity, SourceRead, TrackFailureKind,
};

enum Decoder {
    Aligned,
    Detached,
    Reposition,
    Seeking(Duration),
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
    events: EventReceiver<AudioLaneEvent>,
    eof: Option<Duration>,
    failure: Option<FailureSource>,
    host_rate: Option<NonZeroU32>,
    observed: Option<SourceDiscontinuity>,
    awaiting_packet: bool,
    variant: Option<usize>,
    cursor: SourceSpan,
    seek_pending: bool,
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
        if matches!(self.decoder, Decoder::Detached | Decoder::Reposition) {
            if matches!(self.decoder, Decoder::Detached)
                && !self.seek_pending
                && self.inner.supports_chunks()
                && self.inner.spec() == self.spec()
                && self.inner.position() == self.position()
            {
                self.decoder = Decoder::Aligned;
                return Ok(());
            }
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
        if !matches!(
            self.decoder,
            Decoder::Aligned | Decoder::Detached | Decoder::Reposition
        ) {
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
        let mut samples = self.window.chunk_buffer(count).map_err(cache_error)?;
        let span = self
            .window
            .hit(&mut Output::Interleaved(&mut samples), cursor, count)?;
        let end = cursor
            .checked_add(count)
            .ok_or_else(|| cache_error(CacheError::Configuration))?;
        let next = self.cache_point(end)?;
        let info = self.replay_info(cursor, span)?.ok_or_else(seek_error)?;
        let chunk = C::from_cached(info, samples)?;
        self.commit_seek(info.timestamp, Some(&info));
        self.replay_position(next);
        Ok(ChunkOutcome::Chunk(Box::new(chunk)))
    }

    fn replay_info(
        &self,
        cursor: usize,
        span: SourceSpan,
    ) -> Result<Option<AudioChunkInfo>, AudioReadError> {
        let Some((packet, _)) = self.cache().packet_at(cursor) else {
            return Ok(None);
        };
        let end_timestamp = span
            .position_at(span.output_frames())
            .ok_or_else(seek_error)?;
        Ok(Some(AudioChunkInfo {
            frames: u32::try_from(span.output_frames()).map_err(DecodeError::from)?,
            timestamp: span.position_at(0).ok_or_else(seek_error)?,
            end_timestamp,
            source_span: Some(span),
            mapping_revision: span.mapping_revision(),
            render_revision: span.render_revision(),
            end_of_track: self.eof == Some(end_timestamp)
                || (packet.end_of_track && packet.end_timestamp == end_timestamp),
            source_byte_offset: None,
            source_bytes: 0,
            ..packet
        }))
    }

    fn at_end(&self) -> bool {
        !matches!(self.decoder, Decoder::Seeking(_) | Decoder::Resuming)
            && self.eof.is_some_and(|end| self.position() >= end)
    }

    fn commit_seek(&mut self, start: Duration, packet: Option<&AudioChunkInfo>) {
        if std::mem::take(&mut self.seek_pending) {
            for event in AudioEvent::seek_committed(start, packet) {
                self.event_bus().publish(event);
            }
        }
    }

    fn replay_position(&mut self, next: SourceSpan) {
        self.cursor = next;
        self.decoder = match self.decoder {
            Decoder::Seeking(_) | Decoder::Resuming | Decoder::Reposition => Decoder::Reposition,
            _ => Decoder::Detached,
        };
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
        self.seek_pending = false;
        self.inner.abort_seek();
        self.window.clear_pending();
    }

    fn finish(&mut self, position: Duration) -> Result<(), AudioReadError> {
        self.seek_pending = false;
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
        if !self.window.lookup(index)? {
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
        Ok((frames > 0).then(|| {
            self.cache()
                .packet_at(cursor)
                .map_or(frames, |(_, count)| frames.min(count))
        }))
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
        self.sync_generation(None)?;
        if self.failure.is_some() {
            return Err(CacheError::Cancelled);
        }
        self.window.pin(pages)
    }

    fn preroll(
        &mut self,
        span: Option<SourceSpan>,
        frames: usize,
    ) -> Result<usize, AudioReadError> {
        let target = match self.decoder {
            Decoder::Seeking(requested) if span.is_some() => {
                self.cache_point(frame(self.spec(), requested).map_err(cache_error)?)?
            }
            Decoder::Resuming => self.cursor,
            _ => return Ok(0),
        };
        let exact = matches!(self.decoder, Decoder::Resuming);
        let skip = (|| {
            let span = span?;
            let count = u64::try_from(frames).ok()?;
            if span.output_frames() != count {
                return None;
            }
            let target = target.elapsed_at(0, Duration::ZERO)?;
            let start = span.elapsed_at(0, Duration::ZERO)?;
            if start >= target {
                return (!exact || start == target).then_some(0);
            }
            if span.elapsed_at(count, Duration::ZERO)? <= target {
                return Some(frames);
            }
            let skip = span.output_nearest_since(0, Duration::ZERO, target)??;
            (!exact || span.elapsed_at(skip, Duration::ZERO)? == target)
                .then(|| usize::try_from(skip).ok())
                .flatten()
        })()
        .ok_or_else(seek_error);
        skip.inspect_err(|error| self.fail(error))
    }

    fn read_into(
        &mut self,
        mut output: Output<'_, '_, B::Element>,
    ) -> Result<SourceRead, AudioReadError> {
        self.sync()?;
        let channels = self.spec().channel_count().map_err(DecodeError::from)?;
        let scale = match &output {
            Output::Interleaved(_) => channels.get(),
            Output::Planar(_) => 1,
        };
        let want = output.capacity()? / scale;
        let position = self.position();
        if self.at_end() {
            return Ok((ReadOutcome::Eof { position }, None));
        }
        if want == 0 {
            return Ok((
                ReadOutcome::Pending {
                    position,
                    reason: PendingReason::Buffering,
                },
                None,
            ));
        }
        if let Some(cursor) = self.cache_cursor() {
            if let Some(available) = self.lookup(cursor)? {
                let frames = available.min(want);
                let count = NonZeroUsize::new(frames * scale)
                    .ok_or_else(|| cache_error(CacheError::Configuration))?;
                let span = self.window.hit(&mut output, cursor, frames)?;
                let packet = self.replay_info(cursor, span)?;
                let next = self.cache_point(cursor + frames)?;
                self.commit_seek(position, packet.as_ref());
                self.replay_position(next);
                return Ok((
                    ReadOutcome::Frames {
                        count,
                        position: self.position(),
                        source_span: Some(span),
                    },
                    packet.map(|info| (info, 0)),
                ));
            }
            if self.at_end() {
                return Ok((ReadOutcome::Eof { position }, None));
            }
        }
        self.align()?;
        let limit = want * scale;
        loop {
            let start = self.inner.position();
            let (result, packet) = output
                .decode::<C>(&mut self.inner, limit)
                .inspect_err(|e| self.fail(e))?;
            let changed = self
                .sync_generation(packet.map(|(info, _)| info.spec))
                .map_err(cache_error)?;
            match result {
                ReadOutcome::Frames {
                    count,
                    position,
                    source_span,
                } => {
                    if count.get() > limit {
                        return Err(cache_error(CacheError::Configuration));
                    }
                    let packet_matches = match packet {
                        Some((info, _)) => self
                            .reconcile_packet(info.source_revision, info.spec, info.variant_index)
                            .map_err(cache_error)?,
                        None => !changed,
                    };
                    let Some(geometry) = source_span else {
                        self.preroll(None, 0)?;
                        self.commit_seek(start, packet.as_ref().map(|(info, _)| info));
                        self.window.clear_pending();
                        self.decoded_position(position, None);
                        return Ok((result, packet));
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
                    if (!changed || packet_matches)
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
                        geometry
                    } else {
                        output.trim(skip * scale..count.get());
                        let offset = u64::try_from(skip).map_err(DecodeError::from)?;
                        geometry
                            .for_output_range(offset..geometry.output_frames())
                            .ok_or_else(seek_error)
                            .inspect_err(|error| self.fail(error))?
                    };
                    let written = n - skip;
                    let packet = packet.and_then(|(info, consumed)| {
                        Some((info, consumed.checked_add(u64::try_from(skip).ok()?)?))
                    });
                    let admit = packet_matches && self.failure.is_none();
                    let end = self.window.append(
                        output.samples(),
                        written,
                        Some(span),
                        position,
                        admit,
                        packet,
                    )?;
                    let count = NonZeroUsize::new(written * scale)
                        .ok_or_else(|| cache_error(CacheError::Configuration))?;
                    self.commit_seek(
                        span.position_at(0).ok_or_else(seek_error)?,
                        packet.as_ref().map(|(info, _)| info),
                    );
                    self.decoded_position(position, end);
                    return Ok((
                        ReadOutcome::Frames {
                            count,
                            position,
                            source_span: Some(span),
                        },
                        packet,
                    ));
                }
                ReadOutcome::Eof { position } => {
                    self.check_failure()?;
                    self.finish(position)?;
                }
                ReadOutcome::Pending { reason, .. } => {
                    self.check_failure()?;
                    return Ok((
                        ReadOutcome::Pending {
                            reason,
                            position: self.position(),
                        },
                        None,
                    ));
                }
            }
            return Ok((result, None));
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
        if self
            .eof
            .is_some_and(|eof| frame(self.spec(), eof).is_ok_and(|eof| end > eof))
        {
            return Ok(0);
        }
        self.window.reverse(end, output)
    }

    fn reconcile_packet(
        &mut self,
        revision: u64,
        spec: AudioSpec,
        packet_variant: Option<usize>,
    ) -> Result<bool, CacheError> {
        let current = self.inner.source_discontinuity();
        let session_variant = self.abr_variant();
        let variant = session_variant.or(packet_variant).or(self.variant);
        if current.is_some_and(|source| source.revision() != revision || *source.spec() != spec)
            || session_variant
                .zip(packet_variant)
                .is_some_and(|(current, packet)| current != packet)
        {
            self.window.clear_pending();
            return Ok(false);
        }
        let change = SourceDiscontinuity::new(revision, spec);
        if self.awaiting_packet
            && current == Some(change)
            && self.observed == current
            && spec == self.spec()
        {
            self.window
                .reset(self.key().revision(), change, variant, ScanReuse::Verified)?;
            self.variant = variant;
            self.awaiting_packet = false;
        } else if self.observed.map(|source| source.revision()) != Some(revision)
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
        if matches!(self.decoder, Decoder::Detached) {
            self.decoder = Decoder::Reposition;
        }
        if self.spec().sample_rate != spec.sample_rate
            && matches!(self.decoder, Decoder::Reposition | Decoder::Resuming)
        {
            let at = spec
                .frame_at(self.position())
                .map_err(|_| CacheError::Configuration)?;
            self.cursor =
                SourceSpan::new(at, at, spec.sample_rate, 1).ok_or(CacheError::Configuration)?;
        }
        let next = self
            .key()
            .revision()
            .checked_add(1)
            .ok_or(CacheError::Configuration)?;
        let revision = source.map_or(0, |source| source.revision());
        let change = SourceDiscontinuity::new(revision, spec);
        self.window
            .reset(next.max(revision), change, variant, ScanReuse::Isolate)?;
        self.awaiting_packet = false;
        self.eof = None;
        self.observed = source.map(|_| change);
        self.variant = variant;
        Ok(())
    }

    fn seek_to(&mut self, target: Duration, notify: bool) -> Result<SeekOutcome, AudioReadError> {
        self.sync()?;
        self.window.clear_pending();
        if let Ok(cursor) = frame(self.spec(), target)
            && self.eof.is_none_or(|end| target < end)
            && self.lookup(cursor)?.is_some()
        {
            let point = self.cache_point(cursor)?;
            self.inner.abort_seek();
            self.seek_pending = notify;
            self.replay_position(point);
            return Ok(SeekOutcome::Landed {
                target,
                landed_at: self.position(),
            });
        }
        self.decoder = Decoder::Seeking(target);
        self.seek_pending = notify;
        self.seek_decoder(target)
    }

    fn seek_decoder(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        let result = self.inner.resume(target).inspect_err(|e| self.fail(e))?;
        self.sync()?;
        if matches!(self.decoder, Decoder::Resuming) {
            let landing = match result {
                SeekOutcome::Landed { landed_at, .. } => Some(landed_at),
                SeekOutcome::PastEof { duration, .. } => Some(duration),
                SeekOutcome::Pending { .. } => None,
            };
            if let Some(landing) = landing
                && landing.saturating_sub(self.position()) > Duration::from_nanos(1)
                && !self.host_rate.is_some_and(|rate| {
                    let requested = self.spec().with_sample_rate(rate);
                    grid_frame(requested, landing)
                        .is_some_and(|n| frame(requested, target) == Ok(n))
                })
            {
                let error = seek_error();
                self.fail(&error);
                return Err(error);
            }
            return Ok(result);
        }
        match result {
            SeekOutcome::Landed { landed_at, .. } => {
                self.cursor = time_point(landed_at);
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

    fn sync(&mut self) -> Result<(), AudioReadError> {
        self.sync_generation(None).map_err(cache_error)?;
        self.check_failure()
    }

    fn sync_generation(&mut self, delivered: Option<AudioSpec>) -> Result<bool, CacheError> {
        if let Some(failure) = self.terminal_failure() {
            self.failure = Some(failure);
            self.seek_pending = false;
            self.inner.abort_seek();
            self.window.clear_pending();
            return Ok(true);
        }
        let session_variant = self.abr_variant();
        let current = self.inner.source_discontinuity();
        let mut variant = session_variant.or(self.variant);
        let reported_variant = |reported: Option<u32>| {
            reported
                .map(usize::try_from)
                .transpose()
                .map_err(|_| CacheError::Configuration)
        };
        let spec = delivered
            .unwrap_or_else(|| current.map_or_else(|| self.inner.spec(), |source| *source.spec()));
        let mut changed = spec != self.spec()
            || (!self.awaiting_packet && variant != self.variant)
            || current.is_some_and(|source| Some(source) != self.observed);
        loop {
            match self.events.try_recv() {
                Ok(env) => match env.event {
                    AudioLaneEvent::Decoder(DecoderEvent::DecoderChanged {
                        variant: reported,
                        cause,
                        ..
                    }) => {
                        variant = session_variant.or(reported_variant(reported)?).or(variant);
                        changed |= cause != DecoderChangeCause::Initial
                            || (!self.awaiting_packet && variant != self.variant);
                    }
                    AudioLaneEvent::Audio(AudioEvent::DecoderReady {
                        variant: reported, ..
                    }) => {
                        variant = session_variant.or(reported_variant(reported)?).or(variant);
                        changed = true;
                    }
                    AudioLaneEvent::Audio(AudioEvent::FormatChanged { .. }) => changed = true,
                    AudioLaneEvent::Audio(AudioEvent::TrackFailed { failure }) => {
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
            self.reset_generation(current.or(self.observed), spec, variant.or(self.variant))?;
        } else if self.failure.is_none() {
            if self.awaiting_packet
                && let (Some(source), Some(index)) = (current, variant)
            {
                self.reconcile_packet(source.revision(), spec, Some(index))?;
            }
            if delivered.is_none()
                && let Some(packet) = self.inner.current_packet()
            {
                self.reconcile_packet(packet.source_revision, packet.spec, packet.variant_index)?;
            }
        }
        if self.failure.is_some() {
            self.seek_pending = false;
            self.inner.abort_seek();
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
            self.sync_generation(match &result {
                ChunkOutcome::Chunk(chunk) => Some(chunk.info().spec),
                _ => None,
            })
            .map_err(cache_error)?;
            match result {
                ChunkOutcome::Chunk(chunk) => {
                    let meta = chunk.info();
                    let admit = self.failure.is_none()
                        && self
                            .reconcile_packet(meta.source_revision, meta.spec, meta.variant_index)
                            .map_err(cache_error)?;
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
                            Some((chunk.info(), 0)),
                        )?
                    };
                    if chunk.info().frames != 0 {
                        self.commit_seek(chunk.info().timestamp, Some(&chunk.info()));
                    }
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
            .map(|(read, _)| read)
    }

    fn read_planar<'a>(
        &mut self,
        output: &'a mut [&'a mut [B::Element]],
    ) -> Result<ReadOutcome, AudioReadError> {
        self.read_into(Output::Planar(output)).map(|(read, _)| read)
    }

    fn spec(&self) -> AudioSpec {
        self.key().spec()
    }

    fn read_with_source<'a>(
        &mut self,
        output: Output<'a, 'a, B::Element>,
    ) -> Result<SourceRead, AudioReadError> {
        self.read_into(output)
    }

    fn terminal_failure(&mut self) -> Option<FailureSource> {
        self.failure.or_else(|| self.inner.terminal_failure())
    }

    delegate::delegate! {
        to self.inner {
            fn cached_span(&self) -> Duration;
            fn current_packet(&self) -> Option<AudioChunkInfo>;
            fn supports_chunks(&self) -> bool;
        }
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
    fn abort_seek(&mut self) {
        self.seek_pending = false;
        self.inner.abort_seek();
    }

    fn preload(&mut self) -> Result<(), AudioReadError> {
        self.sync()?;
        self.inner.preload().inspect_err(|e| self.fail(e))?;
        self.sync()
    }

    fn resume(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        self.seek_to(target, false)
    }

    fn seek(&mut self, target: Duration) -> Result<SeekOutcome, AudioReadError> {
        self.seek_to(target, true)
    }

    fn set_host_sample_rate(&mut self, rate: NonZeroU32) {
        if self.failure.is_none() && self.host_rate != Some(rate) {
            self.inner.set_host_sample_rate(rate);
            self.host_rate = Some(rate);
            let current = self.inner.source_discontinuity();
            let spec = current.map_or_else(|| self.inner.spec(), |source| *source.spec());
            if let Err(error) = self.reset_generation(
                current.or(self.observed),
                spec,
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
        let revision = observed.map(|source| source.revision());
        let variant = reader.abr_handle().and_then(|h| h.current_variant_index());
        let chunks = reader.supports_chunks();
        let spec = observed.map_or_else(|| reader.spec(), |source| *source.spec());
        let cursor = time_point(reader.position());
        let events = reader.event_bus().subscribe::<AudioLaneEvent>();
        let window = Window::try_new(self, track_scope, spec, revision, variant, chunks)?;
        Ok(CachedAudioReader {
            chunk: PhantomData,
            cursor,
            events,
            observed,
            awaiting_packet: chunks && variant.is_none() && observed.is_some(),
            variant,
            window,
            decoder: Decoder::Aligned,
            seek_pending: false,
            eof: None,
            failure: None,
            host_rate: None,
            inner: reader,
        })
    }
}
