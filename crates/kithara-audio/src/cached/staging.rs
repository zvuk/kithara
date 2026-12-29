use std::{
    collections::VecDeque,
    io::Error as IoError,
    num::{NonZeroU32, NonZeroU128},
    ops::Range,
};

use kithara_audio_cache::{
    AudioCache, AudioCacheWriter, CacheElement, CacheError, CacheWritePolicy, MaterializationKey,
    MaterializedAudio, PageView, TrackScope, WriteStatus,
};
use kithara_decode::DecodeError;
use kithara_platform::time::Duration;
use kithara_signal::{AudioChunkInfo, AudioSpec, FrameCount, PlaneStorage};

pub(super) use crate::audio::ReadBuffer as Output;
use crate::{
    AudioRead, AudioReadError, ReadChunk, SourceRead, SourceSpan, audio::same_packet_timeline,
};

pub(super) fn cache_error(error: CacheError) -> AudioReadError {
    DecodeError::Io {
        source: IoError::other(error),
    }
    .into()
}

pub(super) fn frame(spec: AudioSpec, time: Duration) -> Result<usize, CacheError> {
    spec.frame_at(time)
        .ok()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or(CacheError::Configuration)
}

pub(super) fn seek_error() -> AudioReadError {
    DecodeError::SeekFailed {
        detail: "decoder skipped the cache boundary",
    }
    .into()
}

pub(super) fn time_point(position: Duration) -> SourceSpan {
    let nanos = NonZeroU128::new(Duration::from_secs(1).as_nanos())
        .expect("invariant: one second is nonzero");
    SourceSpan::try_from((position.as_nanos(), 0, nanos, NonZeroU32::MIN, 1))
        .expect("invariant: a duration is a representable source point")
}

pub(super) fn grid_frame(spec: AudioSpec, position: Duration) -> Option<usize> {
    let index = spec.frame_at(position).ok()?;
    (spec.duration_for(index).ok()?.abs_diff(position) <= Duration::from_nanos(1))
        .then(|| usize::try_from(index).ok())
        .flatten()
}

pub(super) fn project(span: SourceSpan, spec: AudioSpec) -> Option<SourceSpan> {
    span.scaled_from(
        (0, NonZeroU128::MIN),
        (0, NonZeroU128::MIN),
        (
            u128::from(spec.sample_rate.get()),
            NonZeroU128::from(span.sample_rate()),
        ),
    )
}

fn linear_range(
    spec: AudioSpec,
    span: Option<SourceSpan>,
    frames: usize,
    position: Duration,
) -> Option<Range<usize>> {
    let span = span?;
    let count = u64::try_from(frames).ok()?;
    if frames == 0 || !span.is_affine() || span.output_frames() != count {
        return None;
    }
    let projected = project(span, spec)?;
    let (end, denominator) = projected.source_ratio_at(count)?;
    let start = end.checked_sub(u128::from(count))?;
    if denominator != NonZeroU128::MIN || projected.source_ratio_at(0)? != (start, NonZeroU128::MIN)
    {
        return None;
    }
    let end = usize::try_from(end).ok()?;
    if grid_frame(spec, position)? != end {
        return None;
    }
    Some(usize::try_from(start).ok()?..end)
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

    fn copy_page(
        &mut self,
        page: PageView<'_, E>,
        offset: usize,
        frames: usize,
    ) -> Result<(), DecodeError> {
        let channels = page.spec().channel_count()?.get();
        match self {
            Self::Interleaved(data) => {
                for channel in 0..channels {
                    let src = &page.channel(channel)?[offset..offset + frames];
                    for (dst, sample) in data[channel..].iter_mut().step_by(channels).zip(src) {
                        *dst = *sample;
                    }
                }
            }
            Self::Planar(planes) => {
                for (i, dst) in planes.iter_mut().enumerate() {
                    let src = page.channel(if i < channels { i } else { 0 })?;
                    dst[..frames].copy_from_slice(&src[offset..offset + frames]);
                }
            }
        }
        Ok(())
    }

    pub(super) fn decode<C: ReadChunk<Element = E>>(
        &mut self,
        reader: &mut impl AudioRead<C>,
        count: usize,
    ) -> Result<SourceRead, AudioReadError> {
        match self {
            Self::Interleaved(data) => {
                reader.read_with_source(Output::Interleaved(&mut data[..count]))
            }
            Self::Planar(planes) => {
                let mut out: Vec<_> = planes.iter_mut().map(|p| &mut p[..count]).collect();
                reader.read_with_source(Output::Planar(&mut out))
            }
        }
    }

    pub(super) fn trim(&mut self, range: Range<usize>) {
        match self {
            Self::Interleaved(data) => data.copy_within(range, 0),
            Self::Planar(planes) => {
                for plane in planes.iter_mut() {
                    plane.copy_within(range.clone(), 0);
                }
            }
        }
    }
}

impl<E: Copy> Input<'_, E> {
    fn stage(&self, page: &mut [E], stride: usize, offset: usize, range: Range<usize>) {
        let planes = page.chunks_exact_mut(stride);
        let channels = planes.len();
        for (i, plane) in planes.enumerate() {
            let dst = &mut plane[offset..offset + range.len()];
            match self {
                Self::Planar(src) => dst.copy_from_slice(&src[i][range.clone()]),
                Self::Interleaved(src) => {
                    let start = range.start * channels + i;
                    for (d, s) in dst.iter_mut().zip(src[start..].iter().step_by(channels)) {
                        *d = *s;
                    }
                }
            }
        }
    }
}

// A packet can switch variants without a session event. Only replay pages
// verified on this reader's current track and lane timelines.
#[derive(Default)]
struct PacketRun {
    pages: Range<usize>,
    origins: VecDeque<(usize, AudioChunkInfo)>,
}

impl PacketRun {
    fn shifted(mut packet: AudioChunkInfo, skip: u64) -> Option<AudioChunkInfo> {
        packet.frame_offset = packet.frame_offset.checked_add(skip)?;
        packet.lane_frame = packet.lane_frame.checked_add(skip)?;
        Some(packet)
    }

    fn observe(&mut self, start: usize, packet: AudioChunkInfo, pf: usize, limit: usize) -> bool {
        if let Some((origin, basis)) = self.origins.back_mut()
            && let Some(delta) = start
                .checked_sub(*origin)
                .and_then(|n| u64::try_from(n).ok())
            && same_packet_timeline(basis, delta, &packet)
        {
            basis.end_timestamp = packet.end_timestamp;
            return false;
        }
        let previous = self.pages.clone();
        if start / pf < self.pages.end {
            self.pages.end = start / pf;
            self.pages.start = self.pages.start.min(self.pages.end);
        }
        while self.origins.back().is_some_and(|(at, _)| *at >= start) {
            self.origins.pop_back();
        }
        if self.origins.len() == limit {
            self.origins.pop_front();
        }
        self.origins.push_back((start, packet));
        if let Some((first, _)) = self.origins.front() {
            self.pages.start = self.pages.start.max(first.div_ceil(pf)).min(self.pages.end);
        }
        self.pages != previous
    }

    fn publish(&mut self, index: usize, end: usize, pf: usize) {
        if self
            .origins
            .front()
            .is_none_or(|(first, _)| *first > index * pf)
        {
            return;
        }
        if self.pages.end == index {
            self.pages.end = end;
        } else if self.pages.start == end {
            self.pages.start = index;
        } else if !self.pages.contains(&index) {
            self.pages = index..end;
        }
    }
}

pub(super) struct Window<S: Send + Sync + 'static, B: PlaneStorage> {
    pub(super) cache: AudioCache<S, B>,
    pub(super) writer: AudioCacheWriter,
    pub(super) key: MaterializationKey,
    pub(super) pinned: MaterializedAudio<B>,
    packets: Option<PacketRun>,
    span: Option<SourceSpan>,
    staging: Option<B>,
    scope: TrackScope,
    end: usize,
    slots: usize,
}

impl<S, B> Window<S, B>
where
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    pub(super) fn chunk_buffer(&mut self, frames: usize) -> Result<B, CacheError> {
        self.clear_pending();
        self.staging = None;
        self.cache.reserve_staging(0, self.scope.policy())?;
        self.cache
            .allocate_output(&self.key, FrameCount::new(frames), self.scope.policy())
    }

    pub(super) fn append(
        &mut self,
        input: Input<'_, B::Element>,
        frames: usize,
        span: Option<SourceSpan>,
        position: Duration,
        admit: bool,
        packet: Option<(AudioChunkInfo, u64)>,
    ) -> Result<Option<usize>, AudioReadError> {
        let Some(range) = linear_range(self.key.spec(), span, frames, position) else {
            if frames != 0 {
                self.clear_pending();
            }
            return Ok(None);
        };
        if !admit {
            self.clear_pending();
            return Ok(Some(range.end));
        }
        let start = range.start;
        let channels = usize::from(self.key.spec().channels());
        if matches!(&input, Input::Planar(planes) if planes.len() < channels) {
            self.clear_pending();
            return Ok(Some(range.end));
        }
        if self.staging.is_none() {
            match self.cache.allocate_staging(&self.key, self.scope.policy()) {
                Ok((page, slots)) => {
                    self.staging = Some(page);
                    self.slots = slots;
                }
                Err(CacheError::Budget) => return Ok(Some(range.end)),
                Err(e) => return Err(cache_error(e)),
            }
        }
        let pf = self.cache.page_frames();
        if let Some(run) = &mut self.packets {
            let Some(info) = packet.and_then(|(meta, skip)| PacketRun::shifted(meta, skip)) else {
                self.clear_pending();
                return Ok(Some(range.end));
            };
            let limit = (self.cache.ram_bytes() / size_of::<(usize, AudioChunkInfo)>()).max(1);
            if run.observe(start, info, pf, limit) {
                self.pinned = self.cache.pin(&self.key, 0..0).map_err(cache_error)?;
            }
        }
        let mut copied = 0;
        while copied < frames {
            let pos = start + copied;
            let offset = pos % pf;
            let end = copied + (pf - offset).min(frames - copied);
            if offset == 0 || pos == self.end {
                let sub = span.and_then(|s| {
                    s.for_output_range(u64::try_from(copied).ok()?..u64::try_from(end).ok()?)
                });
                let joined = if offset == 0 {
                    sub
                } else {
                    self.span.zip(sub).and_then(|(a, b)| a.followed_by(b))
                };
                if let Some(span) = joined {
                    self.span = Some(span);
                    if let Some(page) = &mut self.staging {
                        input.stage(page, pf, offset, copied..end);
                    }
                    self.end = start + end;
                    if self.end.is_multiple_of(pf) {
                        self.publish(pos / pf, pf)?;
                    }
                } else {
                    self.clear_pending();
                }
            }
            copied = end;
        }
        Ok(Some(range.end))
    }

    pub(super) fn clear_pending(&mut self) {
        self.end = 0;
        self.span = None;
    }

    pub(super) fn finish(&mut self, frame: usize) -> Result<(), AudioReadError> {
        let pf = self.cache.page_frames();
        if self.end == frame && !frame.is_multiple_of(pf) {
            self.publish(frame / pf, frame % pf)?;
        }
        Ok(())
    }

    pub(super) fn hit(
        &self,
        output: &mut Output<'_, '_, B::Element>,
        frame: usize,
        frames: usize,
    ) -> Result<SourceSpan, AudioReadError> {
        let pf = self.cache.page_frames();
        let (index, off) = (frame / pf, frame % pf);
        let page = self
            .page(index)
            .ok_or_else(|| cache_error(CacheError::Configuration))?;
        output.copy_page(page, off, frames)?;
        let range = u64::try_from(off)
            .ok()
            .zip(u64::try_from(off + frames).ok());
        page.source_span()
            .and_then(|span| {
                let (start, end) = range?;
                span.for_output_range(start..end)
            })
            .ok_or_else(|| cache_error(CacheError::Configuration))
    }

    fn identity(scope: TrackScope, source: u64, variant: Option<usize>) -> TrackScope {
        const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0100_0000_01b3;
        let variant = variant.map_or(u64::MAX, |v| u64::try_from(v).unwrap_or(u64::MAX));
        let hash = [scope.revision(), scope.params_hash(), source, variant]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .fold(OFFSET, |acc, byte| {
                (acc ^ u64::from(byte)).wrapping_mul(PRIME)
            });
        scope.with_params_hash(hash)
    }

    pub(super) fn into_cache(mut self) -> AudioCache<S, B> {
        self.staging = None;
        let _ = self.cache.reserve_staging(0, self.scope.policy());
        self.cache
    }

    fn page(&self, index: usize) -> Option<PageView<'_, B::Element>> {
        let page = self.pinned.view(index)?;
        let start = index.checked_mul(self.cache.page_frames())?;
        let end = start.checked_add(page.valid_frames())?;
        let position = self
            .key
            .spec()
            .duration_for(u64::try_from(end).ok()?)
            .ok()?;
        (linear_range(
            self.key.spec(),
            page.source_span(),
            page.valid_frames(),
            position,
        )? == (start..end))
            .then_some(page)
    }

    pub(super) fn lookup(&mut self, index: usize) -> Result<bool, AudioReadError> {
        if self
            .packets
            .as_ref()
            .is_some_and(|run| !run.pages.contains(&index))
        {
            return Ok(false);
        }
        if self.page(index).is_some() {
            return Ok(true);
        }
        let playback = self.scope.policy() == CacheWritePolicy::Playback;
        if !self.cache.contains_page(&self.key, index) {
            if !playback {
                return Ok(false);
            }
            match self
                .cache
                .prefetch_replacing(&self.key, [index], Some(&mut self.pinned))
            {
                Ok(0) | Err(CacheError::Budget | CacheError::DiskPage) => return Ok(false),
                Err(e) => return Err(cache_error(e)),
                Ok(_) => {}
            }
        }
        let end = index
            .checked_add(1)
            .ok_or_else(|| cache_error(CacheError::Configuration))?;
        let slots = if playback { self.slots.max(1) } else { 1 };
        self.pinned = self
            .pin(end.saturating_sub(slots)..end)
            .map_err(cache_error)?;
        Ok(self.page(index).is_some())
    }

    pub(super) fn packet_at(&self, cursor: usize) -> Option<AudioChunkInfo> {
        let origins = &self.packets.as_ref()?.origins;
        let next = origins.partition_point(|(at, _)| *at <= cursor);
        let (origin, info) = *origins.get(next.checked_sub(1)?)?;
        PacketRun::shifted(info, u64::try_from(cursor.checked_sub(origin)?).ok()?)
    }

    pub(super) fn packet_frames(&self, cursor: usize, available: usize) -> usize {
        let Some(run) = &self.packets else {
            return available;
        };
        let next = run.origins.partition_point(|(at, _)| *at <= cursor);
        run.origins
            .get(next)
            .map_or(available, |(at, _)| available.min(*at - cursor))
    }

    pub(super) fn pin(
        &mut self,
        mut pages: Range<usize>,
    ) -> Result<MaterializedAudio<B>, CacheError> {
        if let Some(run) = &self.packets {
            pages.start = pages.start.max(run.pages.start);
            pages.end = pages.end.min(run.pages.end);
            if pages.is_empty() {
                pages = 0..0;
            }
        }
        self.cache.pin(&self.key, pages)
    }

    fn publish(&mut self, index: usize, frames: usize) -> Result<(), AudioReadError> {
        let (Some(page), Some(span)) = (&self.staging, self.span) else {
            return Ok(());
        };
        let end = index
            .checked_add(1)
            .ok_or_else(|| cache_error(CacheError::Configuration))?;
        let start = end.saturating_sub(self.slots);
        let playback = self.scope.policy() == CacheWritePolicy::Playback;
        self.pinned = self.cache.pin(&self.key, 0..0).map_err(cache_error)?;
        let pf = self.cache.page_frames();
        let mut sample = |f: usize, ch: usize| Ok(page[ch * pf + f % pf]);
        match self
            .writer
            .write(&mut self.cache, index, frames, Some(span), &mut sample)
        {
            Ok(WriteStatus::Resident) => {
                if let Some(run) = &mut self.packets {
                    run.publish(index, end, pf);
                }
                if playback {
                    self.pinned = self.pin(start..end).map_err(cache_error)?;
                }
            }
            Ok(_) | Err(CacheError::Budget) => {}
            Err(e) => return Err(cache_error(e)),
        }
        Ok(())
    }

    pub(super) fn reset(
        &mut self,
        revision: u64,
        change: crate::SourceDiscontinuity,
        variant: Option<usize>,
    ) -> Result<(), CacheError> {
        let scope = Self::identity(self.scope, change.revision(), variant).with_revision(revision);
        let key = self.cache.key(scope, *change.spec())?;
        self.writer = self.cache.writer(&key, scope.policy())?;
        self.pinned = self.cache.pin(&key, 0..0)?;
        self.key = key;
        if let Some(run) = &mut self.packets {
            *run = PacketRun::default();
        }
        self.clear_pending();
        self.staging = None;
        self.slots = 0;
        self.cache.reserve_staging(0, scope.policy())
    }

    pub(super) fn reverse(
        &mut self,
        end: usize,
        output: &mut [&mut [B::Element]],
    ) -> Result<usize, AudioReadError> {
        let channels = self.key.spec().channel_count().map_err(DecodeError::from)?;
        let want = Output::Planar(output).capacity()?;
        let pf = self.cache.page_frames();
        let mut written = 0;
        while written < want.min(end) {
            let frame = end - 1 - written;
            let index = frame / pf;
            if !self.lookup(index)? {
                break;
            }
            let Some(view) = self.page(index) else {
                break;
            };
            let stop = frame % pf + 1;
            if stop > view.valid_frames() {
                break;
            }
            let count = stop.min(want - written);
            for (i, dst) in output.iter_mut().enumerate() {
                let src = view
                    .channel(if i < channels.get() { i } else { 0 })
                    .map_err(DecodeError::from)?;
                let plane = &mut dst[written..written + count];
                plane.copy_from_slice(&src[stop - count..stop]);
                plane.reverse();
            }
            written += count;
        }
        Ok(written)
    }

    pub(super) fn try_new(
        mut cache: AudioCache<S, B>,
        scope: TrackScope,
        spec: AudioSpec,
        source: u64,
        variant: Option<usize>,
        chunks: bool,
    ) -> Result<Self, CacheError> {
        let key = cache.key(Self::identity(scope, source, variant), spec)?;
        let writer = cache.writer(&key, scope.policy())?;
        let pinned = cache.pin(&key, 0..0)?;
        Ok(Self {
            cache,
            key,
            packets: chunks.then(PacketRun::default),
            pinned,
            scope,
            writer,
            end: 0,
            slots: 0,
            span: None,
            staging: None,
        })
    }
}
