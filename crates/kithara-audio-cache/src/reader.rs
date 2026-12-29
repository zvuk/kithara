use std::{
    any::{Any, TypeId},
    ops::Range,
};

use kithara_bufpool::{PoolKey, SampleBuffer};
use kithara_platform::sync::Arc;
use kithara_signal::{AudioSpec, FrameCount, PlaneStorage, SignalError, SourceSpan};

use crate::{
    AudioCache, CacheElement, CacheError, CacheWritePolicy, ConversionPolicy, ConversionProvenance,
    MaterializationKey, PageKey, SamplePrepare,
    cache::{AnyPage, Page, page_bytes},
};

type SharedPage<B> = Arc<Page<B>>;

/// Borrowed channel-major PCM from a fixed-size cache page.
#[derive(Clone, Copy, Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct PageView<'page, E = f32> {
    samples: &'page [E],
    #[field(get, copy)]
    spec: AudioSpec,
    frames: usize,
    #[field(get, copy)]
    valid_frames: usize,
    #[field(get, copy)]
    source_span: Option<SourceSpan>,
}

impl<'page, E> PageView<'page, E> {
    /// # Errors
    /// Returns an error if the requested channel is absent.
    pub fn channel(&self, channel: usize) -> Result<&'page [E], SignalError> {
        self.samples
            .chunks_exact(self.frames)
            .nth(channel)
            .ok_or_else(|| SignalError::ChannelRange {
                channel,
                channels: usize::from(self.spec.channels()),
            })
    }
}

/// Off-RT owner of a pinned window. Drop it only after its callback borrows end.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct MaterializedAudio<B: PlaneStorage = SampleBuffer> {
    #[field(get, copy)]
    pub(crate) provenance: ConversionProvenance,
    pub(crate) table: Vec<Option<SharedPage<B>>>,
    spec: AudioSpec,
    _lease: Option<Arc<dyn Send + Sync>>,
    first_page: usize,
    page_frames: usize,
}

impl<B: PlaneStorage> MaterializedAudio<B> {
    /// Borrow the pinned generation. This reader owns no allocations or destructors.
    #[must_use]
    pub const fn reader(&self) -> AudioCacheReader<'_, B> {
        AudioCacheReader { audio: self }
    }

    /// Borrow one complete resident page without copying PCM.
    #[must_use]
    pub fn view(&self, index: usize) -> Option<PageView<'_, B::Element>> {
        let slot = self.table.get(index.checked_sub(self.first_page)?)?;
        let page = slot.as_deref()?;
        Some(PageView {
            samples: &page.samples,
            valid_frames: page.frames,
            source_span: page.span,
            spec: self.spec,
            frames: self.page_frames,
        })
    }
}

/// Missing page coordinate for an off-RT prefetch request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PageMiss {
    pub page_index: usize,
}

/// Completed prefix and the first missing page, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReadOutcome {
    pub miss: Option<PageMiss>,
    pub frames: usize,
}

/// Borrowed RT epoch. Its last instruction cannot release a page or disk lease.
#[non_exhaustive]
pub struct AudioCacheReader<'audio, B: PlaneStorage = SampleBuffer> {
    audio: &'audio MaterializedAudio<B>,
}

impl<'audio, B: PlaneStorage> AudioCacheReader<'audio, B> {
    /// O(1) resident lookup. A miss does no I/O and does not change the page table.
    /// # Errors
    /// Returns the requested page coordinate when the page is absent.
    pub fn page(&self, index: usize) -> Result<PageView<'audio, B::Element>, PageMiss> {
        self.audio.view(index).ok_or(PageMiss { page_index: index })
    }

    /// Copy a channel across page boundaries. Return the prefix before a miss.
    ///
    /// # Errors
    /// Returns an error for an invalid channel or frame range.
    pub fn read_rt(
        &self,
        channel: usize,
        start: usize,
        output: &mut [B::Element],
    ) -> Result<ReadOutcome, CacheError> {
        if channel >= usize::from(self.audio.spec.channels())
            || start.checked_add(output.len()).is_none()
        {
            return Err(CacheError::Configuration);
        }
        let (mut frames, pf) = (0, self.audio.page_frames);
        while frames < output.len() {
            let f = start + frames;
            let (idx, off) = (f / pf, f % pf);
            let Ok(page) = self.page(idx) else {
                let miss = Some(PageMiss { page_index: idx });
                return Ok(ReadOutcome { miss, frames });
            };
            let ch = page
                .channel(channel)
                .map_err(|_| CacheError::Configuration)?;
            let avail = ch.len().checked_sub(off).filter(|n| *n > 0);
            let n = avail
                .ok_or(CacheError::Configuration)?
                .min(output.len() - frames);
            output[frames..frames + n].copy_from_slice(&ch[off..off + n]);
            frames += n;
        }
        Ok(ReadOutcome { frames, miss: None })
    }
}

impl<S, B> AudioCache<S, B>
where
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    fn check_window(
        &self,
        p: &Range<usize>,
        esz: usize,
        spec: AudioSpec,
    ) -> Result<usize, CacheError> {
        if p.start > p.end {
            return Err(CacheError::Configuration);
        }
        let sc = spec.sample_count(FrameCount::new(self.config.page_frames));
        let samples = sc.map_err(|_| CacheError::Configuration)?.get();
        let bytes = samples
            .checked_mul(esz)
            .filter(|n| *n > 0)
            .ok_or(CacheError::Configuration)?;
        let cap = self.pools.stats().max_bytes.min(self.config.ram_bytes);
        if p.len() > (cap / bytes).saturating_add(1) {
            return Err(CacheError::Budget);
        }
        p.end
            .checked_mul(self.config.page_frames)
            .ok_or(CacheError::Configuration)?;
        Ok(bytes)
    }

    /// Keep a trailing playback window with room for one more page of the latest size.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::pin`].
    pub fn pin_recent(
        &mut self,
        key: &MaterializationKey,
        mut pages: Range<usize>,
    ) -> Result<MaterializedAudio<B>, CacheError> {
        self.check_window(&pages, size_of::<B::Element>(), key.spec)?;
        if let Some(index) = pages.clone().next_back()
            && let Some(last) = self.pages.get(&(key.clone(), index))
        {
            let capacity = page_bytes(&last.page.samples);
            let limit = self.admission_limit(capacity, CacheWritePolicy::Playback);
            let pinned: usize = self
                .pages
                .values()
                .filter(|e| Arc::strong_count(&e.page) > 1)
                .map(|e| e.page.bytes())
                .sum();
            let mut room = limit
                .saturating_sub(self.staging_bytes)
                .saturating_sub(pinned)
                .saturating_sub(last.page.bytes());
            for idx in pages.clone().rev() {
                let Some(entry) = self.pages.get(&(key.clone(), idx)) else {
                    continue;
                };
                if Arc::strong_count(&entry.page) > 1 {
                    continue;
                }
                let Some(rest) = room.checked_sub(entry.page.bytes()) else {
                    pages.start = (idx + 1).min(index);
                    break;
                };
                room = rest;
            }
        }
        self.pin(key, pages)
    }

    /// Pin an immutable page window off RT. Overlapping windows share allocations.
    ///
    /// # Errors
    /// Returns an error for a foreign key, invalid window, or budget overflow.
    pub fn pin(
        &mut self,
        key: &MaterializationKey,
        pages: Range<usize>,
    ) -> Result<MaterializedAudio<B>, CacheError> {
        self.validate_key(key)?;
        self.check_window(&pages, size_of::<B::Element>(), key.spec)?;
        let first_page = pages.start;
        let timeline = self.packets.as_ref().filter(|t| &t.key == key);
        let table = pages
            .map(|idx| {
                let entry = self.pages.get_mut(&(key.clone(), idx))?;
                if timeline.is_some_and(|t| !t.accepts(&entry.page.packets)) {
                    return None;
                }
                self.clock = self.clock.saturating_add(1);
                entry.touched = self.clock;
                Some(Arc::clone(&entry.page))
            })
            .collect();
        let _lease = self.activate_disk(key);
        Ok(MaterializedAudio {
            _lease,
            first_page,
            table,
            page_frames: self.config.page_frames,
            provenance: ConversionProvenance::default(),
            spec: key.spec,
        })
    }

    fn convert_page<DstK>(
        &mut self,
        source: PageView<'_, B::Element>,
        policy: ConversionPolicy,
        dst_bytes: usize,
        staged_bytes: usize,
    ) -> Result<(SharedPage<DstK::Buffer>, usize), CacheError>
    where
        DstK: PageKey<S>,
        DstK::Buffer: PlaneStorage + Send + Sync + 'static,
        <DstK::Buffer as PlaneStorage>::Element: SamplePrepare<B::Element>,
    {
        if self.cancel.is_cancelled() {
            return Err(CacheError::Cancelled);
        }
        self.collect();
        self.make_room_with(dst_bytes, staged_bytes, CacheWritePolicy::Playback)?;
        let mut dst_page = loop {
            match DstK::allocate_page(&self.pools, source.samples.len()) {
                Err(CacheError::Budget) => self.evict_one()?,
                result => break result?,
            }
        };
        let actual = page_bytes(&dst_page);
        self.make_room_with(actual, staged_bytes, CacheWritePolicy::Playback)?;
        for (&s, out) in source.samples.iter().zip(dst_page.iter_mut()) {
            *out = <<DstK::Buffer as PlaneStorage>::Element as SamplePrepare<B::Element>>::convert_sample(s, policy)?;
        }
        let arc = Arc::new(Page {
            samples: dst_page,
            packets: crate::PacketTimeline::default(),
            frames: source.valid_frames,
            span: source.source_span,
        });
        Ok((arc, actual))
    }

    /// Prepare and pin `pages` in representation `DstK` under `policy` off RT.
    ///
    /// # Errors
    /// Returns an error for unauthorized conversion, invalid windows, or RAM pressure.
    pub fn prepare<DstK>(
        &mut self,
        key: &MaterializationKey,
        pages: Range<usize>,
        policy: ConversionPolicy,
    ) -> Result<MaterializedAudio<DstK::Buffer>, CacheError>
    where
        DstK: PageKey<S>,
        DstK::Buffer: PlaneStorage + Send + Sync + 'static,
        <DstK::Buffer as PlaneStorage>::Element: SamplePrepare<B::Element>,
    {
        type Elem<K> = <<K as PoolKey>::Buffer as PlaneStorage>::Element;
        self.validate_key(key)?;
        let esz = size_of::<Elem<DstK>>();
        let dst_bytes = self.check_window(&pages, esz, key.spec)?;
        let first_page = pages.start;
        if let Some(native) = (self as &mut dyn Any).downcast_mut::<AudioCache<S, DstK::Buffer>>() {
            return native.pin(key, pages);
        }
        let provenance = <Elem<DstK> as SamplePrepare<B::Element>>::authorize(policy)?;
        let dst_id = TypeId::of::<DstK::Buffer>();
        let source = self.pin(key, pages.clone())?;
        let mut staged: Vec<(usize, SharedPage<DstK::Buffer>)> = Vec::new();
        let mut table: Vec<Option<SharedPage<DstK::Buffer>>> = Vec::with_capacity(pages.len());
        let mut staged_bytes = 0;
        for idx in pages {
            if let Some(slot) = self
                .derived
                .get_mut(&(key.clone(), dst_id, provenance.law, idx))
            {
                self.clock = self.clock.saturating_add(1);
                slot.touched = self.clock;
                table.push(slot.clone_arc::<DstK::Buffer>());
                continue;
            }
            let Some(src_page) = source.view(idx) else {
                table.push(None);
                continue;
            };
            let (arc, actual) =
                self.convert_page::<DstK>(src_page, policy, dst_bytes, staged_bytes)?;
            staged_bytes += actual;
            staged.push((idx, Arc::clone(&arc)));
            table.push(Some(arc));
        }
        for (idx, arc) in staged {
            self.clock = self.clock.saturating_add(1);
            let slot = AnyPage::new(arc, self.clock);
            self.derived
                .insert((key.clone(), dst_id, provenance.law, idx), slot);
        }
        Ok(MaterializedAudio {
            first_page,
            provenance,
            table,
            _lease: source._lease,
            page_frames: self.config.page_frames,
            spec: key.spec,
        })
    }
}
