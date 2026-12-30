use std::{
    io::Error as IoError,
    num::{NonZeroU32, NonZeroU128},
    ops::Range,
};

use kithara_audio_cache::{
    AudioCache, AudioCacheWriter, CacheElement, CacheError, CacheWritePolicy, MaterializationKey,
    MaterializedAudio, PacketTimeline, PageView, ScanReuse, TrackScope, WriteStatus,
};
use kithara_decode::DecodeError;
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, AudioSpec, FrameCount, PlaneStorage};

pub(super) use crate::audio::ReadBuffer as Output;
use crate::{AudioRead, AudioReadError, ReadChunk, SourceDiscontinuity, SourceRead, SourceSpan};

type ReadRes<T = ()> = Result<T, AudioReadError>;
type CacheRes<T = ()> = Result<T, CacheError>;
type SpanIdx = Range<usize>;
type OptRange = Option<SpanIdx>;
type OptIdx = Option<usize>;
type Pkt = (AudioChunkInfo, u64);
type OptPkt = Option<Pkt>;
type Meta = Option<AudioChunkInfo>;
type AppendArgs = (usize, Option<SourceSpan>, Duration, bool);
type SlicePos = (Option<SourceSpan>, usize);
type Gen = (u64, SourceDiscontinuity);
type Init = (Option<u64>, Option<usize>, bool);
type Out<'out, 'buf, B> = Output<'out, 'buf, <B as PlaneStorage>::Element>;
type In<'src, B> = Input<'src, <B as PlaneStorage>::Element>;

pub(super) fn cache_error(error: CacheError) -> AudioReadError {
    let source = IoError::other(error);
    DecodeError::Io { source }.into()
}

pub(super) fn cfg_err() -> AudioReadError {
    cache_error(CacheError::Configuration)
}

pub(super) fn frame(spec: AudioSpec, time: Duration) -> CacheRes<usize> {
    let idx = spec.frame_at(time).map_err(|_| CacheError::Configuration)?;
    usize::try_from(idx).map_err(|_| CacheError::Configuration)
}

pub(super) fn seek_error() -> AudioReadError {
    let detail = "decoder skipped the cache boundary";
    DecodeError::SeekFailed { detail }.into()
}

pub(super) fn time_point(pos: Duration) -> SourceSpan {
    let ns = NonZeroU128::new(Duration::from_secs(1).as_nanos()).expect("invariant: nonzero");
    SourceSpan::try_from((pos.as_nanos(), 0, ns, NonZeroU32::MIN, 1))
        .expect("invariant: duration is a representable source point")
}

pub(super) fn grid_frame(spec: AudioSpec, pos: Duration) -> Option<usize> {
    let idx = spec.frame_at(pos).ok()?;
    let near = spec.duration_for(idx).ok()?.abs_diff(pos) <= Duration::from_nanos(1);
    near.then(|| usize::try_from(idx).ok())?
}

pub(super) fn project(span: SourceSpan, spec: AudioSpec) -> Option<SourceSpan> {
    let (zero, sr) = ((0, NonZeroU128::MIN), u128::from(spec.sample_rate.get()));
    span.scaled_from(zero, zero, (sr, NonZeroU128::from(span.sample_rate())))
}

fn affine_bounds(span: SourceSpan, spec: AudioSpec, count: u64) -> Option<Range<usize>> {
    let proj = project(span, spec)?;
    let (end, den) = proj.source_ratio_at(count)?;
    let start = end.checked_sub(u128::from(count))?;
    let unit = NonZeroU128::MIN;
    if den != unit || proj.source_ratio_at(0)? != (start, unit) {
        return None;
    }
    Some(usize::try_from(start).ok()?..usize::try_from(end).ok()?)
}

fn linear_range(spec: AudioSpec, s: Option<SourceSpan>, n: usize, p: Duration) -> OptRange {
    let (span, count) = (s?, u64::try_from(n).ok()?);
    if n == 0 || !span.is_affine() || span.output_frames() != count {
        return None;
    }
    let bounds = affine_bounds(span, spec, count)?;
    (grid_frame(spec, p)? == bounds.end).then_some(bounds)
}

pub(super) enum Input<'samples, E> {
    Interleaved(&'samples [E]),
    Planar(&'samples [&'samples mut [E]]),
}

impl<E: Copy> Output<'_, '_, E> {
    pub(super) fn samples(&self) -> Input<'_, E> {
        match self {
            Self::Interleaved(data) => Input::Interleaved(data),
            Self::Planar(planes) => Input::Planar(planes),
        }
    }

    fn copy_page(&mut self, p: PageView<'_, E>, off: usize, n: usize) -> Result<(), DecodeError> {
        let chs = p.spec().channel_count()?.get();
        match self {
            Self::Interleaved(data) => {
                for ch in 0..chs {
                    let src = &p.channel(ch)?[off..off + n];
                    for (dst, s) in data[ch..].iter_mut().step_by(chs).zip(src) {
                        *dst = *s;
                    }
                }
            }
            Self::Planar(planes) => {
                for (i, dst) in planes.iter_mut().enumerate() {
                    let src = p.channel(if i < chs { i } else { 0 })?;
                    dst[..n].copy_from_slice(&src[off..off + n]);
                }
            }
        }
        Ok(())
    }

    pub(super) fn decode<C, R>(&mut self, r: &mut R, n: usize) -> ReadRes<SourceRead>
    where
        C: ReadChunk<Element = E>,
        R: AudioRead<C>,
    {
        const CH: usize = 8;
        match self {
            Self::Interleaved(data) => r.read_with_source(Output::Interleaved(&mut data[..n])),
            Self::Planar(pl) if pl.len() <= CH => {
                let (k, mut st) = (pl.len(), <[&mut [E]; CH]>::default());
                for (dst, src) in st.iter_mut().zip(pl.iter_mut()) {
                    *dst = &mut src[..n];
                }
                r.read_with_source(Output::Planar(&mut st[..k]))
            }
            Self::Planar(planes) => {
                let mut out: Vec<_> = planes.iter_mut().map(|p| &mut p[..n]).collect();
                r.read_with_source(Output::Planar(&mut out))
            }
        }
    }

    pub(super) fn trim(&mut self, range: Range<usize>) {
        match self {
            Self::Interleaved(data) => data.copy_within(range, 0),
            Self::Planar(planes) => {
                for p in planes.iter_mut() {
                    p.copy_within(range.clone(), 0);
                }
            }
        }
    }
}

impl<E: Copy> Input<'_, E> {
    fn stage(&self, page: &mut [E], stride: usize, off: usize, range: Range<usize>) {
        let planes = page.chunks_exact_mut(stride);
        let chs = planes.len();
        for (i, plane) in planes.enumerate() {
            let dst = &mut plane[off..off + range.len()];
            match self {
                Self::Planar(src) => dst.copy_from_slice(&src[i][range.clone()]),
                Self::Interleaved(src) => {
                    let tail = &src[range.start * chs + i..];
                    for (d, s) in dst.iter_mut().zip(tail.iter().step_by(chs)) {
                        *d = *s;
                    }
                }
            }
        }
    }
}

pub(super) struct Window<S: Send + Sync + 'static, B: PlaneStorage> {
    pub(super) cache: AudioCache<S, B>,
    pub(super) writer: AudioCacheWriter,
    pub(super) key: MaterializationKey,
    pub(super) pinned: MaterializedAudio<B>,
    chunks: bool,
    span: Option<SourceSpan>,
    staging: Option<B>,
    scope: TrackScope,
    end: usize,
    slots: usize,
}

impl<S: Send + Sync + 'static, B: PlaneStorage + Send + Sync + 'static> Window<S, B>
where
    B::Element: CacheElement,
{
    fn admit<T, F: FnMut(&mut Self) -> CacheRes<T>>(&mut self, mut reserve: F) -> CacheRes<T> {
        match reserve(self) {
            Err(CacheError::Budget) if self.scope.policy() == CacheWritePolicy::Playback => {
                self.pinned = self.pin(0..0)?;
                reserve(self)
            }
            res => res,
        }
    }

    pub(super) fn chunk_buffer(&mut self, frames: usize) -> CacheRes<B> {
        self.clear_pending();
        self.staging = None;
        let (pol, count) = (self.scope.policy(), FrameCount::new(frames));
        self.cache.reserve_staging(0, pol)?;
        self.cache.allocate_output(&self.key, count, pol)
    }

    fn ensure_staging(&mut self) -> ReadRes<bool> {
        if self.staging.is_some() {
            return Ok(true);
        }
        match self.admit(|w| w.cache.allocate_staging(&w.key, w.scope.policy())) {
            Ok((page, slots)) => {
                (self.staging, self.slots) = (Some(page), slots);
                Ok(true)
            }
            Err(CacheError::Budget) => Ok(false),
            Err(e) => Err(cache_error(e)),
        }
    }

    fn append_slice(
        &mut self,
        inp: &In<'_, B>,
        sp: SlicePos,
        sl: SpanIdx,
        p: Meta,
    ) -> ReadRes<bool> {
        let (pf, pos) = (self.cache.page_frames(), sp.1 + sl.start);
        let off = pos % pf;
        if off != 0 && pos != self.end {
            return Ok(true);
        }
        let sub = sp.0.and_then(|s| {
            s.for_output_range(u64::try_from(sl.start).ok()?..u64::try_from(sl.end).ok()?)
        });
        let joined =
            [self.span.zip(sub).and_then(|(a, b)| a.followed_by(b)), sub][usize::from(off == 0)];
        let Some(span) = joined else {
            self.clear_pending();
            return Ok(true);
        };
        if off == 0 {
            self.cache.clear_packets();
        }
        if self.chunks
            && let Some(pkt) = p
            && !self.stage_packet(off, pkt, sl.start)?
        {
            self.clear_pending();
            return Ok(false);
        }
        self.span = Some(span);
        if let Some(page) = &mut self.staging {
            inp.stage(page, pf, off, sl.clone());
        }
        self.end = sp.1 + sl.end;
        if self.end.is_multiple_of(pf) {
            self.publish(pos / pf, pf)?;
        }
        Ok(true)
    }

    pub(super) fn append(&mut self, i: &In<'_, B>, a: AppendArgs, p: OptPkt) -> ReadRes<OptIdx> {
        let (frames, span, pos, admit) = a;
        let Some(range) = linear_range(self.key.spec(), span, frames, pos) else {
            if frames != 0 {
                self.clear_pending();
            }
            return Ok(None);
        };
        let ch = usize::from(self.key.spec().channels());
        let pkt = p.and_then(|(meta, skip)| PacketTimeline::shifted(meta, skip));
        let short = matches!(i, Input::Planar(pl) if pl.len() < ch);
        if !admit || short || (self.chunks && pkt.is_none()) {
            self.clear_pending();
            return Ok(Some(range.end));
        }
        if !self.ensure_staging()? {
            return Ok(Some(range.end));
        }
        let (pf, mut copied) = (self.cache.page_frames(), 0);
        while copied < frames {
            let end = copied + (pf - (range.start + copied) % pf).min(frames - copied);
            if !self.append_slice(i, (span, range.start), copied..end, pkt)? {
                return Ok(Some(range.end));
            }
            copied = end;
        }
        Ok(Some(range.end))
    }

    pub(super) fn clear_pending(&mut self) {
        (self.end, self.span) = (0, None);
        self.cache.clear_packets();
    }

    pub(super) fn finish(&mut self, frame: usize) -> ReadRes {
        let pf = self.cache.page_frames();
        if self.end == frame && !frame.is_multiple_of(pf) {
            self.publish(frame / pf, frame % pf)?;
        }
        Ok(())
    }

    pub(super) fn hit(&self, out: &mut Out<'_, '_, B>, f: usize, n: usize) -> ReadRes<SourceSpan> {
        let pf = self.cache.page_frames();
        let (idx, off) = (f / pf, f % pf);
        let page = self.page(idx).ok_or_else(cfg_err)?;
        out.copy_page(page, off, n)?;
        let (a, b) = (u64::try_from(off).ok(), u64::try_from(off + n).ok());
        page.source_span()
            .and_then(|s| s.for_output_range(a?..b?))
            .ok_or_else(cfg_err)
    }

    fn identity(scope: TrackScope, source: u64, variant: Option<usize>) -> TrackScope {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0100_0000_01b3;
        let variant = variant.map_or(u64::MAX, |v| u64::try_from(v).unwrap_or(u64::MAX));
        let hash = [scope.revision(), scope.params_hash(), source, variant]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .fold(OFFSET, |acc, b| (acc ^ u64::from(b)).wrapping_mul(PRIME));
        scope.with_params_hash(hash)
    }

    pub(super) fn into_cache(mut self) -> AudioCache<S, B> {
        self.cache.finish_packets();
        self.staging = None;
        let _ = self.cache.reserve_staging(0, self.scope.policy());
        self.cache
    }

    fn page(&self, idx: usize) -> Option<PageView<'_, B::Element>> {
        let page = self.pinned.view(idx)?;
        let start = idx.checked_mul(self.cache.page_frames())?;
        let end = start.checked_add(page.valid_frames())?;
        let spec = self.key.spec();
        let pos = spec.duration_for(u64::try_from(end).ok()?).ok()?;
        (linear_range(spec, page.source_span(), page.valid_frames(), pos)? == (start..end))
            .then_some(page)
    }

    pub(super) fn lookup(&mut self, idx: usize) -> ReadRes<bool> {
        if self.page(idx).is_some() {
            return Ok(true);
        }
        let play = self.scope.policy() == CacheWritePolicy::Playback;
        if play && let Err(e) = self.admit(|w| w.cache.prefetch(&w.key, [idx])) {
            return match e {
                CacheError::Budget | CacheError::DiskPage => Ok(false),
                other => Err(cache_error(other)),
            };
        }
        if !self.cache.contains_page(&self.key, idx) {
            return Ok(false);
        }
        let end = idx.checked_add(1).ok_or_else(cfg_err)?;
        let slots = [1, self.slots.max(1)][usize::from(play)];
        let range = end.saturating_sub(slots)..end;
        let pinned = self.pin(range).map_err(cache_error)?;
        if pinned.view(idx).is_none() {
            return Ok(false);
        }
        self.pinned = pinned;
        Ok(self.page(idx).is_some())
    }

    pub(super) fn pin(&mut self, pages: Range<usize>) -> CacheRes<MaterializedAudio<B>> {
        self.cache.pin(&self.key, pages)
    }

    fn stage_packet(&mut self, off: usize, pkt: AudioChunkInfo, n: usize) -> ReadRes<bool> {
        let skip = u64::try_from(n).ok();
        let Some(info) = skip.and_then(|k| PacketTimeline::shifted(pkt, k)) else {
            return Ok(false);
        };
        match self.admit(|w| w.cache.stage_packet(&w.writer, off, info)) {
            Ok(()) => Ok(true),
            Err(CacheError::Budget) => Ok(false),
            Err(e) => Err(cache_error(e)),
        }
    }

    fn publish(&mut self, idx: usize, frames: usize) -> ReadRes {
        let (Some(page), Some(span)) = (&self.staging, self.span) else {
            return Ok(());
        };
        let end = idx.checked_add(1).ok_or_else(cfg_err)?;
        let start = end.saturating_sub(self.slots);
        let play = self.scope.policy() == CacheWritePolicy::Playback;
        self.pinned = self.cache.pin(&self.key, 0..0).map_err(cache_error)?;
        let (pf, w, c) = (self.cache.page_frames(), &self.writer, &mut self.cache);
        let mut s = |f: usize, ch: usize| Ok(page[ch * pf + f % pf]);
        let res = if self.chunks {
            w.write_packets(c, idx, span, &mut s)
        } else {
            w.write(c, idx, frames, Some(span), &mut s)
        };
        match res {
            Ok(WriteStatus::Resident) if play => {
                self.pinned = self.pin(start..end).map_err(cache_error)?;
            }
            Err(CacheError::Budget | CacheError::DiskPage) => {
                self.clear_pending();
                if play && start < idx {
                    self.pinned = self.pin(start..idx).map_err(cache_error)?;
                }
            }
            Ok(_) => {}
            Err(e) => return Err(cache_error(e)),
        }
        Ok(())
    }

    pub(super) fn reset(&mut self, g: Gen, var: Option<usize>, reuse: ScanReuse) -> CacheRes {
        let scope = Self::identity(self.scope, g.1.revision(), var).with_revision(g.0);
        let key = self.cache.key(scope, *g.1.spec())?;
        let w = self.cache.writer(&key, scope.policy())?;
        let p = self.cache.pin(&key, 0..0)?;
        (self.writer, self.pinned, self.key) = (w, p, key);
        if self.chunks {
            self.cache.begin_packets(&self.writer, reuse)?;
        }
        self.clear_pending();
        (self.staging, self.slots) = (None, 0);
        self.cache.reserve_staging(0, scope.policy())
    }

    pub(super) fn reverse(&mut self, end: usize, out: &mut [&mut [B::Element]]) -> ReadRes<usize> {
        let ch = self.key.spec().channel_count().map_err(DecodeError::from)?;
        let want = Output::Planar(out).capacity()?;
        let (pf, mut written) = (self.cache.page_frames(), 0);
        while written < want.min(end) {
            let f = end - 1 - written;
            let (idx, stop) = (f / pf, f % pf + 1);
            let Some(view) = self.lookup(idx)?.then(|| self.page(idx)).flatten() else {
                break;
            };
            if stop > view.valid_frames() {
                break;
            }
            let n = stop.min(want - written);
            for (i, dst) in out.iter_mut().enumerate() {
                let c_idx = [0, i][usize::from(i < ch.get())];
                let src = view.channel(c_idx).map_err(DecodeError::from)?;
                let plane = &mut dst[written..written + n];
                plane.copy_from_slice(&src[stop - n..stop]);
                plane.reverse();
            }
            written += n;
        }
        Ok(written)
    }

    pub(super) fn try_new(
        mut c: AudioCache<S, B>,
        sc: TrackScope,
        sp: AudioSpec,
        a: Init,
    ) -> CacheRes<Self> {
        let key = c.key(Self::identity(sc, a.0.unwrap_or(0), a.1), sp)?;
        let writer = c.writer(&key, sc.policy())?;
        let pinned = c.pin(&key, 0..0)?;
        if a.2 {
            let v = usize::from(a.0.zip(a.1).is_some());
            c.begin_packets(&writer, [ScanReuse::Isolate, ScanReuse::Verified][v])?;
        }
        Ok(Self {
            key,
            pinned,
            writer,
            cache: c,
            scope: sc,
            chunks: a.2,
            end: 0,
            slots: 0,
            span: None,
            staging: None,
        })
    }
}
