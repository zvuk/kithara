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
use kithara_decode::DecodeError;
use kithara_events::{EventReceiver, TryRecvError};
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, PlaneStorage, SourceSpan};

use super::{
    CachedChunk,
    staging::{
        Input, Output, Window, cache_error, cfg_err, frame, grid_frame, project, seek_error,
        time_point,
    },
};
use crate::{
    AudioEvent, AudioLaneEvent, AudioRead, AudioReadError, AudioReader, AudioSession, ChunkOutcome,
    DecoderChangeCause, DecoderEvent, FailureSource, PendingReason, ReadOutcome, SeekOutcome,
    SourceDiscontinuity, SourceRead, TrackFailureKind,
};

enum Decoder {
    Aligned,
    Detached,
    Reposition,
    Seeking(Duration),
    Resuming,
    Bypass,
}

type Buf<'out, 'buf, B> = Output<'out, 'buf, <B as PlaneStorage>::Element>;
type ReadRes<T = SourceRead> = Result<T, AudioReadError>;
type ReadOpt = ReadRes<Option<SourceRead>>;
type CacheRes<T = ()> = Result<T, CacheError>;
type Pkt = (AudioChunkInfo, u64);
type OptPkt = Option<Pkt>;
type OptSpan = Option<SourceSpan>;
type FrameArgs = (NonZeroUsize, Duration, OptSpan, Duration);
type FinishArgs = (usize, usize, Duration, SourceSpan);
type Trim = (usize, usize, usize);
type SyncCur = (Option<SourceDiscontinuity>, Option<usize>, AudioSpec);
type EvOut<'out> = (&'out mut Option<usize>, &'out mut bool);
type Disc = Option<SourceDiscontinuity>;
type Planes<'out, 'buf, B> = &'out mut [&'buf mut [<B as PlaneStorage>::Element]];

fn frames_out(count: NonZeroUsize, position: Duration, source_span: OptSpan) -> ReadOutcome {
    ReadOutcome::Frames {
        count,
        position,
        source_span,
    }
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
    pub(super) failure: Option<FailureSource>,
    pub(super) host_rate: Option<NonZeroU32>,
    pub(super) observed: Option<SourceDiscontinuity>,
    awaiting_packet: bool,
    pub(super) variant: Option<usize>,
    pub(super) cursor: SourceSpan,
    pub(super) seek_pending: bool,
}

impl<R: AudioReader<C>, S: Send + Sync + 'static, B, C: CachedChunk<B>>
    CachedAudioReader<R, S, B, C>
where
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    pub(super) fn abr_variant(&self) -> Option<usize> {
        self.inner.abr_handle()?.current_variant_index()
    }

    pub(super) fn align(&mut self) -> ReadRes<()> {
        if matches!(self.decoder, Decoder::Detached | Decoder::Reposition) {
            let same = (self.inner.spec(), self.inner.position()) == (self.spec(), self.position());
            if matches!(self.decoder, Decoder::Detached)
                && !self.seek_pending
                && self.inner.supports_chunks()
                && same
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
    pub fn apply_discontinuity(&mut self, change: SourceDiscontinuity) -> CacheRes {
        let var = self.abr_variant().or(self.variant);
        self.reset_generation(Some(change), *change.spec(), var)
    }

    pub(super) fn cache_cursor(&self) -> Option<usize> {
        if matches!(
            self.decoder,
            Decoder::Seeking(_) | Decoder::Resuming | Decoder::Bypass
        ) {
            return None;
        }
        let (idx, den) = project(self.cursor, self.spec())?.source_ratio_at(0)?;
        (den.get() == 1).then(|| usize::try_from(idx).ok())?
    }

    fn cache_point(&self, index: usize) -> ReadRes<SourceSpan> {
        let idx = u64::try_from(index).map_err(|_| cfg_err())?;
        SourceSpan::new(idx, idx, self.spec().sample_rate, 1).ok_or_else(cfg_err)
    }

    pub(super) fn cached_chunk(&mut self, cursor: usize, count: usize) -> ReadRes<ChunkOutcome<C>> {
        let mut samples = self.window.chunk_buffer(count).map_err(cache_error)?;
        let mut buf = Output::Interleaved(&mut samples);
        let span = self.window.hit(&mut buf, cursor, count)?;
        let next = self.cache_point(cursor.checked_add(count).ok_or_else(cfg_err)?)?;
        let info = self.replay_info(cursor, span)?.ok_or_else(seek_error)?;
        let chunk = C::from_cached(info, samples)?;
        self.commit_seek(info.timestamp, Some(&info));
        self.replay_position(next);
        Ok(ChunkOutcome::Chunk(Box::new(chunk)))
    }

    fn replay_info(&self, cursor: usize, span: SourceSpan) -> ReadRes<Option<AudioChunkInfo>> {
        let Some((packet, _)) = self.cache().packet_at(cursor) else {
            return Ok(None);
        };
        let n = span.output_frames();
        let end_ts = span.position_at(n).ok_or_else(seek_error)?;
        let eot =
            self.eof == Some(end_ts) || (packet.end_of_track && packet.end_timestamp == end_ts);
        Ok(Some(AudioChunkInfo {
            frames: u32::try_from(n).map_err(DecodeError::from)?,
            timestamp: span.position_at(0).ok_or_else(seek_error)?,
            end_timestamp: end_ts,
            source_span: Some(span),
            mapping_revision: span.mapping_revision(),
            render_revision: span.render_revision(),
            end_of_track: eot,
            source_byte_offset: None,
            source_bytes: 0,
            ..packet
        }))
    }

    pub(super) fn at_end(&self) -> bool {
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
        let rep = matches!(
            self.decoder,
            Decoder::Seeking(_) | Decoder::Resuming | Decoder::Reposition
        );
        self.decoder = if rep {
            Decoder::Reposition
        } else {
            Decoder::Detached
        };
    }

    fn decoded_position(&mut self, pos: Duration, end: Option<usize>) {
        (self.cursor, self.decoder) = (time_point(pos), Decoder::Bypass);
        if let Some(end) = end
            && let Ok(pt) = self.cache_point(end)
            && pt.position_at(0) == Some(pos)
        {
            (self.cursor, self.decoder) = (pt, Decoder::Aligned);
        }
    }

    fn clear_seek(&mut self) {
        self.seek_pending = false;
        self.inner.abort_seek();
        self.window.clear_pending();
    }

    pub(super) fn fail(&mut self, error: &AudioReadError) {
        let src = match error {
            AudioReadError::Stream { source, .. } => *source,
            AudioReadError::Decode(e) => {
                let failure = TrackFailureKind::Decode {
                    kind: crate::map_decode_error_kind(e),
                };
                FailureSource::Producer { failure }
            }
        };
        self.failure.get_or_insert(src);
        self.clear_seek();
    }

    fn finish(&mut self, pos: Duration) -> ReadRes<()> {
        self.seek_pending = false;
        let end = grid_frame(self.spec(), pos);
        self.decoded_position(pos, end);
        self.eof = Some(pos);
        let Some(end) = end else {
            self.window.clear_pending();
            return Ok(());
        };
        self.window.finish(end)
    }

    pub(super) fn lookup(&mut self, cursor: usize) -> ReadRes<Option<usize>> {
        let pf = self.cache().page_frames();
        let idx = cursor / pf;
        if !self.window.lookup(idx)? {
            return Ok(None);
        }
        let valid = self
            .open_rt_reader()
            .page(idx)
            .map_err(|_| cfg_err())?
            .valid_frames();
        if valid < pf {
            let end = u64::try_from(idx * pf + valid).map_err(|_| cfg_err())?;
            self.eof = Some(self.spec().duration_for(end).map_err(DecodeError::from)?);
        }
        let avail = valid.saturating_sub(cursor % pf);
        let cap = self
            .eof
            .map(|e| frame(self.spec(), e))
            .transpose()
            .map_err(cache_error)?;
        let frames = cap.map_or(avail, |e| avail.min(e.saturating_sub(cursor)));
        let pkt = self.cache().packet_at(cursor);
        Ok((frames > 0).then(|| pkt.map_or(frames, |(_, c)| frames.min(c))))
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
    pub fn pin_window(&mut self, pages: Range<usize>) -> CacheRes<MaterializedAudio<B>> {
        self.sync_generation(None)?;
        if self.failure.is_some() {
            return Err(CacheError::Cancelled);
        }
        self.window.pin(pages)
    }

    fn preroll(&mut self, span: Option<SourceSpan>, frames: usize) -> ReadRes<usize> {
        let target = match self.decoder {
            Decoder::Seeking(req) if span.is_some() => {
                self.cache_point(frame(self.spec(), req).map_err(cache_error)?)?
            }
            Decoder::Resuming => self.cursor,
            _ => return Ok(0),
        };
        let exact = matches!(self.decoder, Decoder::Resuming);
        let skip = (|| {
            let (span, count) = (span?, u64::try_from(frames).ok()?);
            if span.output_frames() != count {
                return None;
            }
            let t0 = target.elapsed_at(0, Duration::ZERO)?;
            let s0 = span.elapsed_at(0, Duration::ZERO)?;
            if s0 >= t0 {
                return (!exact || s0 == t0).then_some(0);
            }
            if span.elapsed_at(count, Duration::ZERO)? <= t0 {
                return Some(frames);
            }
            let n = span.output_nearest_since(0, Duration::ZERO, t0)??;
            (!exact || span.elapsed_at(n, Duration::ZERO)? == t0)
                .then(|| usize::try_from(n).ok())?
        })()
        .ok_or_else(seek_error);
        skip.inspect_err(|e| self.fail(e))
    }

    fn read_cached(&mut self, out: &mut Buf<'_, '_, B>, ws: (usize, usize)) -> ReadOpt {
        let Some(cursor) = self.cache_cursor() else {
            return Ok(None);
        };
        let pos = self.position();
        if let Some(avail) = self.lookup(cursor)? {
            let frames = avail.min(ws.0);
            let count = NonZeroUsize::new(frames * ws.1).ok_or_else(cfg_err)?;
            let span = self.window.hit(out, cursor, frames)?;
            let pkt = self.replay_info(cursor, span)?;
            let next = self.cache_point(cursor + frames)?;
            self.commit_seek(pos, pkt.as_ref());
            self.replay_position(next);
            let res = frames_out(count, self.position(), Some(span));
            return Ok(Some((res, pkt.map(|info| (info, 0)))));
        }
        let eof = ReadOutcome::Eof { position: pos };
        Ok(self.at_end().then_some((eof, None)))
    }

    fn frame_scale(&self, out: &Buf<'_, '_, B>, cn: (usize, usize), chk: bool) -> ReadRes<usize> {
        let scale = match out {
            Output::Interleaved(_) if cn.1 > 0 && cn.0.is_multiple_of(cn.1) => cn.0 / cn.1,
            Output::Planar(_) if cn.0 == cn.1 => 1,
            _ => return Err(cfg_err()),
        };
        let chs = usize::from(self.spec().channels());
        let bad = chk && matches!(out, Output::Interleaved(_)) && scale != chs;
        (!bad).then_some(scale).ok_or_else(cfg_err)
    }

    fn trim_span(&mut self, o: &mut Buf<'_, '_, B>, g: SourceSpan, s: Trim) -> ReadRes<SourceSpan> {
        if s.0 == 0 {
            return Ok(g);
        }
        o.trim(s.0 * s.1..s.2);
        let off = u64::try_from(s.0).map_err(DecodeError::from)?;
        let sub = g.for_output_range(off..g.output_frames());
        sub.ok_or_else(seek_error).inspect_err(|e| self.fail(e))
    }

    fn finish_frames(&mut self, o: &Buf<'_, '_, B>, f: FinishArgs, p: OptPkt, ok: bool) -> ReadRes {
        let (written, scale, position, span) = f;
        let args = (written, Some(span), position, ok);
        let end = self.window.append(&o.samples(), args, p)?;
        let count = NonZeroUsize::new(written * scale).ok_or_else(cfg_err)?;
        let s0 = span.position_at(0).ok_or_else(seek_error)?;
        self.commit_seek(s0, p.as_ref().map(|(m, _)| m));
        self.decoded_position(position, end);
        Ok((frames_out(count, position, Some(span)), p))
    }

    fn deliver_frames(
        &mut self,
        o: &mut Buf<'_, '_, B>,
        a: FrameArgs,
        p: OptPkt,
        c: bool,
    ) -> ReadOpt {
        let (count, pos, source_span, start) = a;
        let ok = match p {
            Some((m, _)) => self
                .reconcile_packet(m.source_revision, m.spec, m.variant_index)
                .map_err(cache_error)?,
            None => !c,
        };
        let Some(geom) = source_span else {
            self.preroll(None, 0)?;
            self.commit_seek(start, p.as_ref().map(|(info, _)| info));
            self.window.clear_pending();
            self.decoded_position(pos, None);
            return Ok(Some((frames_out(count, pos, None), p)));
        };
        let n = usize::try_from(geom.output_frames()).map_err(|_| cfg_err())?;
        let scale = self.frame_scale(o, (count.get(), n), !c || ok)?;
        let skip = self.preroll(source_span, n)?;
        if skip >= n {
            self.check_failure()?;
            return Ok(None);
        }
        let span = self.trim_span(o, geom, (skip, scale, count.get()))?;
        let pkt = p.and_then(|(m, k)| Some((m, k.checked_add(u64::try_from(skip).ok()?)?)));
        let admit = ok && self.failure.is_none();
        self.finish_frames(o, (n - skip, scale, pos, span), pkt, admit)
            .map(Some)
    }

    delegate::delegate! {
        to self.window {
            #[must_use]
            #[field(&cache)]
            pub const fn cache(&self) -> &AudioCache<S, B>;
            #[must_use]
            #[field(&key)]
            pub const fn key(&self) -> &MaterializationKey;
        }
    }
}

impl<R: AudioReader<C>, S: Send + Sync + 'static, B, C: CachedChunk<B>>
    CachedAudioReader<R, S, B, C>
where
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    fn decode_loop(&mut self, out: &mut Buf<'_, '_, B>, limit: usize) -> ReadRes {
        loop {
            let start = self.inner.position();
            let (res, pkt) = out
                .decode::<C, _>(&mut self.inner, limit)
                .inspect_err(|e| self.fail(e))?;
            let chg = self
                .sync_generation(pkt.map(|(m, _)| m.spec))
                .map_err(cache_error)?;
            match res {
                ReadOutcome::Frames {
                    count,
                    position,
                    source_span,
                } => {
                    if count.get() > limit {
                        return Err(cfg_err());
                    }
                    let args = (count, position, source_span, start);
                    if let Some(done) = self.deliver_frames(out, args, pkt, chg)? {
                        return Ok(done);
                    }
                }
                ReadOutcome::Eof { position } => {
                    self.check_failure()?;
                    self.finish(position)?;
                    return Ok((res, None));
                }
                ReadOutcome::Pending { reason, .. } => {
                    self.check_failure()?;
                    let position = self.position();
                    return Ok((ReadOutcome::Pending { position, reason }, None));
                }
            }
        }
    }

    pub(super) fn read_into(&mut self, mut out: Buf<'_, '_, B>) -> ReadRes {
        self.sync()?;
        let ch = self.spec().channel_count().map_err(DecodeError::from)?;
        let scale = [1, ch.get()][usize::from(matches!(&out, Output::Interleaved(_)))];
        let (want, position) = (out.capacity()? / scale, self.position());
        if self.at_end() {
            return Ok((ReadOutcome::Eof { position }, None));
        }
        if want == 0 {
            let reason = PendingReason::Buffering;
            return Ok((ReadOutcome::Pending { position, reason }, None));
        }
        if let Some(hit) = self.read_cached(&mut out, (want, scale))? {
            return Ok(hit);
        }
        self.align()?;
        self.decode_loop(&mut out, want * scale)
    }

    /// Return the available reverse prefix before the first cache miss.
    ///
    /// # Errors
    /// Returns an error for an invalid page or generation.
    pub fn read_reverse_planar(&mut self, end: usize, out: Planes<'_, '_, B>) -> ReadRes<usize> {
        self.sync()?;
        if self
            .eof
            .is_some_and(|e| frame(self.spec(), e).is_ok_and(|e| end > e))
        {
            return Ok(0);
        }
        self.window.reverse(end, out)
    }

    fn reconcile_packet(&mut self, rev: u64, spec: AudioSpec, pv: Option<usize>) -> CacheRes<bool> {
        let (cur, sv) = (self.inner.source_discontinuity(), self.abr_variant());
        let var = sv.or(pv).or(self.variant);
        let bad = cur.is_some_and(|s| s.revision() != rev || *s.spec() != spec);
        if bad || sv.zip(pv).is_some_and(|(a, b)| a != b) {
            self.window.clear_pending();
            return Ok(false);
        }
        let chg = SourceDiscontinuity::new(rev, spec);
        if self.awaiting_packet && cur == Some(chg) && self.observed == cur && spec == self.spec() {
            let rev_id = self.key().revision();
            self.window.reset((rev_id, chg), var, ScanReuse::Verified)?;
            (self.variant, self.awaiting_packet) = (var, false);
        } else if self.observed.map(|s| s.revision()) != Some(rev)
            || spec != self.spec()
            || var != self.variant
        {
            self.reset_generation(Some(cur.unwrap_or(chg)), spec, var)?;
        } else if cur.is_none() {
            self.observed = Some(chg);
        }
        Ok(true)
    }

    pub(super) fn reset_generation(
        &mut self,
        s: Disc,
        spec: AudioSpec,
        v: Option<usize>,
    ) -> CacheRes {
        let cfg = CacheError::Configuration;
        if matches!(self.decoder, Decoder::Detached) {
            self.decoder = Decoder::Reposition;
        }
        if self.spec().sample_rate != spec.sample_rate
            && matches!(self.decoder, Decoder::Reposition | Decoder::Resuming)
        {
            let at = spec.frame_at(self.position()).map_err(|_| cfg)?;
            self.cursor = SourceSpan::new(at, at, spec.sample_rate, 1).ok_or(cfg)?;
        }
        let next = self.key().revision().checked_add(1).ok_or(cfg)?;
        let rev = s.map_or(0, |d| d.revision());
        let chg = SourceDiscontinuity::new(rev, spec);
        self.window
            .reset((next.max(rev), chg), v, ScanReuse::Isolate)?;
        (self.awaiting_packet, self.eof) = (false, None);
        (self.observed, self.variant) = (s.map(|_| chg), v);
        Ok(())
    }

    pub(super) fn seek_to(&mut self, target: Duration, notify: bool) -> ReadRes<SeekOutcome> {
        self.sync()?;
        self.window.clear_pending();
        if let Ok(cursor) = frame(self.spec(), target)
            && self.eof.is_none_or(|end| target < end)
            && self.lookup(cursor)?.is_some()
        {
            let pt = self.cache_point(cursor)?;
            self.inner.abort_seek();
            self.seek_pending = notify;
            self.replay_position(pt);
            let landed_at = self.position();
            return Ok(SeekOutcome::Landed { target, landed_at });
        }
        (self.decoder, self.seek_pending) = (Decoder::Seeking(target), notify);
        self.seek_decoder(target)
    }

    fn seek_decoder(&mut self, target: Duration) -> ReadRes<SeekOutcome> {
        let res = self.inner.resume(target).inspect_err(|e| self.fail(e))?;
        self.sync()?;
        if matches!(self.decoder, Decoder::Resuming) {
            let land = match res {
                SeekOutcome::Landed { landed_at, .. } => Some(landed_at),
                SeekOutcome::PastEof { duration, .. } => Some(duration),
                SeekOutcome::Pending { .. } => None,
            };
            if let Some(land) = land
                && land.saturating_sub(self.position()) > Duration::from_nanos(1)
                && !self.host_rate.is_some_and(|rate| {
                    let req = self.spec().with_sample_rate(rate);
                    grid_frame(req, land).is_some_and(|n| frame(req, target) == Ok(n))
                })
            {
                let err = seek_error();
                self.fail(&err);
                return Err(err);
            }
            return Ok(res);
        }
        match res {
            SeekOutcome::Landed { landed_at, .. } => self.cursor = time_point(landed_at),
            SeekOutcome::PastEof { duration, .. } => self.finish(duration)?,
            SeekOutcome::Pending { .. } => {}
        }
        Ok(res)
    }

    fn check_failure(&self) -> ReadRes<()> {
        let Some(source) = self.failure else {
            return Ok(());
        };
        Err(AudioReadError::Stream {
            source,
            what: "read decoded source",
        })
    }

    pub(super) fn sync(&mut self) -> ReadRes<()> {
        self.sync_generation(None).map_err(cache_error)?;
        self.check_failure()
    }

    fn drain_events(&mut self, sv: Option<usize>, (var, chg): EvOut<'_>) -> CacheRes {
        let rep_var = |r: Option<u32>| {
            r.map(usize::try_from)
                .transpose()
                .map_err(|_| CacheError::Configuration)
        };
        loop {
            match self.events.try_recv() {
                Ok(env) => match env.event {
                    AudioLaneEvent::Decoder(DecoderEvent::DecoderChanged {
                        variant,
                        cause,
                        ..
                    }) => {
                        let rv = rep_var(variant)?;
                        *var = sv.or(rv).or(*var);
                        *chg |= cause != DecoderChangeCause::Initial
                            || (!self.awaiting_packet && *var != self.variant);
                    }
                    AudioLaneEvent::Audio(AudioEvent::DecoderReady { variant, .. }) => {
                        let rv = rep_var(variant)?;
                        (*var, *chg) = (sv.or(rv).or(*var), true);
                    }
                    AudioLaneEvent::Audio(AudioEvent::FormatChanged { .. }) => *chg = true,
                    AudioLaneEvent::Audio(AudioEvent::TrackFailed { failure }) => {
                        self.failure
                            .get_or_insert(FailureSource::Producer { failure });
                    }
                    _ => {}
                },
                Err(TryRecvError::Lagged(_)) => *chg = true,
                Err(_) => return Ok(()),
            }
        }
    }

    fn reconcile_current(&mut self, cur: SyncCur, deliv: Option<AudioSpec>) -> CacheRes {
        if self.awaiting_packet
            && let (Some(src), Some(idx)) = (cur.0, cur.1)
        {
            self.reconcile_packet(src.revision(), cur.2, Some(idx))?;
        }
        if deliv.is_none()
            && let Some(pkt) = self.inner.current_packet()
        {
            self.reconcile_packet(pkt.source_revision, pkt.spec, pkt.variant_index)?;
        }
        Ok(())
    }

    fn sync_generation(&mut self, delivered: Option<AudioSpec>) -> CacheRes<bool> {
        if let Some(failure) = self.terminal_failure() {
            self.failure = Some(failure);
            self.clear_seek();
            return Ok(true);
        }
        let (sv, cur) = (self.abr_variant(), self.inner.source_discontinuity());
        let mut var = sv.or(self.variant);
        let spec =
            delivered.unwrap_or_else(|| cur.map_or_else(|| self.inner.spec(), |s| *s.spec()));
        let mut chg = spec != self.spec()
            || (!self.awaiting_packet && var != self.variant)
            || cur.is_some_and(|s| Some(s) != self.observed);
        self.drain_events(sv, (&mut var, &mut chg))?;
        if chg {
            self.reset_generation(cur.or(self.observed), spec, var.or(self.variant))?;
        } else if self.failure.is_none() {
            self.reconcile_current((cur, var, spec), delivered)?;
        }
        if self.failure.is_some() {
            self.clear_seek();
            return Ok(true);
        }
        Ok(chg)
    }

    pub(super) fn pull_cached_chunk(&mut self) -> ReadRes<ChunkOutcome<C>> {
        loop {
            let res = self.inner.next_chunk().inspect_err(|e| self.fail(e))?;
            let deliv = if let ChunkOutcome::Chunk(c) = &res {
                Some(c.info().spec)
            } else {
                None
            };
            self.sync_generation(deliv).map_err(cache_error)?;
            match res {
                ChunkOutcome::Chunk(c) => {
                    if let Some(done) = self.deliver_chunk(c)? {
                        return Ok(done);
                    }
                }
                ChunkOutcome::Eof { position } => {
                    self.check_failure()?;
                    self.finish(position)?;
                    return Ok(ChunkOutcome::Eof { position });
                }
                ChunkOutcome::Pending { reason, .. } => {
                    self.check_failure()?;
                    let position = self.position();
                    return Ok(ChunkOutcome::Pending { position, reason });
                }
            }
        }
    }

    fn deliver_chunk(&mut self, chunk: Box<C>) -> ReadRes<Option<ChunkOutcome<C>>> {
        let m = chunk.info();
        let ok = self
            .reconcile_packet(m.source_revision, m.spec, m.variant_index)
            .map_err(cache_error)?;
        let admit = self.failure.is_none() && ok;
        let frames = usize::try_from(m.frames).map_err(DecodeError::from)?;
        let skip = self.preroll(m.source_geometry(), frames)?;
        let chunk = if skip == 0 {
            chunk
        } else {
            let rem = (*chunk).remaining(u64::try_from(skip).map_err(DecodeError::from)?);
            let Some(tail) = rem
                .map_err(AudioReadError::from)
                .inspect_err(|e| self.fail(e))?
            else {
                self.check_failure()?;
                return Ok(None);
            };
            Box::new(tail)
        };
        let info = chunk.info();
        let args = (
            frames - skip,
            info.source_geometry(),
            m.end_timestamp,
            admit,
        );
        let end = {
            let s = chunk.interleaved()?;
            self.window
                .append(&Input::Interleaved(&s), args, Some((info, 0)))?
        };
        if info.frames != 0 {
            self.commit_seek(info.timestamp, Some(&info));
        }
        self.decoded_position(m.end_timestamp, end);
        Ok(Some(ChunkOutcome::Chunk(chunk)))
    }

    pub(super) fn wrap(cache: AudioCache<S, B>, reader: R, scope: TrackScope) -> CacheRes<Self> {
        let observed = reader.source_discontinuity();
        let variant = reader.abr_handle().and_then(|h| h.current_variant_index());
        let chunks = reader.supports_chunks();
        let spec = observed.map_or_else(|| reader.spec(), |s| *s.spec());
        let cursor = time_point(reader.position());
        let events = reader.event_bus().subscribe::<AudioLaneEvent>();
        let init = (observed.map(|s| s.revision()), variant, chunks);
        let window = Window::try_new(cache, scope, spec, init)?;
        Ok(Self {
            cursor,
            events,
            observed,
            variant,
            window,
            chunk: PhantomData,
            awaiting_packet: chunks && variant.is_none() && observed.is_some(),
            decoder: Decoder::Aligned,
            seek_pending: false,
            eof: None,
            failure: None,
            host_rate: None,
            inner: reader,
        })
    }
}
