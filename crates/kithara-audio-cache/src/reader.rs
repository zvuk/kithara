use std::{
    any::{Any, TypeId},
    ops::Range,
};

use kithara_bufpool::{PoolKey, SampleBuffer};
use kithara_platform::sync::Arc;
use kithara_signal::{AudioSpec, FrameCount, PlaneStorage, SignalError, SourceSpan};

use crate::{
    AudioCache, AudioProducer, CacheElement, CacheError, CacheWritePolicy, ConversionPolicy,
    ConversionProvenance, MaterializationKey, PacketTimeline, PageKey, SamplePrepare,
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

/// One exclusively owned page an off-RT owner rewrites in place. Its
/// allocation stays charged to the caller's region for the owner's lifetime,
/// so a refill never allocates and never replaces the page.
#[non_exhaustive]
pub struct ReservedAudio {
    audio: MaterializedAudio,
    ready: bool,
}

impl ReservedAudio {
    /// Rewrite the reserved page frame by frame. A failed refill leaves the
    /// page unreadable and keeps every allocated byte.
    ///
    /// # Errors
    ///
    /// Returns an error for a foreign channel count, a frame count outside
    /// the reserved stride, an invalid sample, or storage another owner holds.
    pub fn refill<P: AudioProducer<f32>>(
        &mut self,
        spec: AudioSpec,
        frames: usize,
        producer: &mut P,
    ) -> Result<(), CacheError> {
        self.ready = false;
        let channels = usize::from(spec.channels());
        let stride = self.audio.page_frames;
        if channels != usize::from(self.audio.spec.channels()) || frames == 0 || frames > stride {
            return Err(CacheError::Configuration);
        }
        let Some(Some(page)) = self.audio.table.first_mut() else {
            return Err(CacheError::Configuration);
        };
        let Some(page) = Arc::get_mut(page) else {
            return Err(CacheError::Configuration);
        };
        for frame in 0..frames {
            for channel in 0..channels {
                let value = producer.sample(frame, channel)?;
                if !value.is_valid() {
                    return Err(CacheError::Sample);
                }
                page.samples[channel * stride + frame] = value;
            }
        }
        for channel in 0..channels {
            for frame in frames..stride {
                page.samples[channel * stride + frame] = 0.0;
            }
        }
        page.frames = frames;
        page.span = None;
        self.audio.spec = spec;
        self.ready = true;
        Ok(())
    }

    /// Withhold the page until its next complete refill.
    pub fn clear(&mut self) {
        self.ready = false;
    }

    /// Borrow the pinned page once it holds a complete refill.
    #[must_use]
    pub const fn audio(&self) -> Option<&MaterializedAudio> {
        if self.ready { Some(&self.audio) } else { None }
    }
}

impl<S> AudioCache<S, SampleBuffer>
where
    S: Send + Sync + 'static,
{
    /// Reserve one exclusively owned page of the key's geometry.
    ///
    /// # Errors
    ///
    /// Returns an error for a foreign key or when the region cannot hold one
    /// page.
    pub fn reserve_page(&mut self, key: &MaterializationKey) -> Result<ReservedAudio, CacheError> {
        self.validate_key(key)?;
        let page = self.allocate_page(key, CacheWritePolicy::Playback, 0)?;
        Ok(ReservedAudio {
            audio: MaterializedAudio {
                provenance: ConversionProvenance::default(),
                table: vec![Some(Arc::new(Page {
                    samples: page,
                    frames: 0,
                    span: None,
                    packets: PacketTimeline::default(),
                }))],
                spec: key.spec,
                _lease: None,
                first_page: 0,
                page_frames: self.config.page_frames,
            },
            ready: false,
        })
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
                if !entry.page.packets.visible(timeline) {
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
        type StagedPage<Buf> = (usize, Option<u64>, SharedPage<Buf>);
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
        let mut staged: Vec<StagedPage<DstK::Buffer>> = Vec::new();
        let mut table: Vec<Option<SharedPage<DstK::Buffer>>> = Vec::with_capacity(pages.len());
        let mut staged_bytes = 0;
        for idx in pages {
            let session = self.packets.as_ref().filter(|t| &t.key == key);
            if let Some(slot) = self
                .derived
                .get_mut(&(key.clone(), dst_id, provenance.law, idx))
                && crate::timeline::PacketSession::owners(session).any(|o| o == slot.owner)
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
            let owner = source
                .table
                .get(idx - first_page)
                .and_then(Option::as_ref)
                .and_then(|p| p.packets.owner());
            let (arc, actual) =
                self.convert_page::<DstK>(src_page, policy, dst_bytes, staged_bytes)?;
            staged_bytes += actual;
            staged.push((idx, owner, Arc::clone(&arc)));
            table.push(Some(arc));
        }
        for (idx, owner, arc) in staged {
            self.clock = self.clock.saturating_add(1);
            let slot = AnyPage::new(arc, owner, self.clock);
            self.insert_derived((key.clone(), dst_id, provenance.law, idx), slot);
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

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_bufpool::{OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot};
    use kithara_platform::CancelScope;
    use kithara_signal::{AudioSpec, ChannelLayout};
    use kithara_test_utils::kithara;

    use super::ReservedAudio;
    use crate::{AudioCache, AudioCacheConfig, CacheError, TrackScope};

    const FRAMES: usize = 8;
    const BUDGET: usize = 4_096;

    #[derive(Pool)]
    struct Pools {
        bytes: PoolSlot<u8>,
        graph: PoolSlot<f32>,
    }

    fn pools() -> PoolRegion<Pools> {
        let config = PoolConfig::builder().max_buffers(8).build();
        Pools::builder(OverallBudget(BUDGET))
            .bytes(config)
            .graph(config)
            .build()
            .expect("pools")
    }

    fn spec(channels: u16) -> AudioSpec {
        AudioSpec::new(
            ChannelLayout::unspecified(channels),
            NonZeroU32::new(48_000).expect("rate"),
        )
    }

    fn reserve(channels: u16) -> (AudioCache<Pools>, ReservedAudio) {
        let scope = CancelScope::new(None);
        let mut cache = AudioCache::try_new::<f32>(
            AudioCacheConfig::new(BUDGET, FRAMES),
            pools(),
            &scope.token(),
        )
        .expect("cache");
        let key = cache.key(TrackScope::new(1), spec(channels)).expect("key");
        let page = cache.reserve_page(&key).expect("reserved page");
        (cache, page)
    }

    fn constant(value: f32) -> impl FnMut(usize, usize) -> Result<f32, CacheError> {
        move |_, _| Ok(value)
    }

    #[kithara::test]
    fn a_reserved_page_stays_unreadable_until_a_complete_refill() {
        let (_cache, mut page) = reserve(2);
        assert!(page.audio().is_none(), "a fresh reserve reads nothing");
        page.refill(spec(2), FRAMES, &mut constant(0.5))
            .expect("refill");
        assert!(page.audio().is_some(), "a complete refill reads");
    }

    #[kithara::test]
    fn a_failed_partial_production_leaves_the_page_unreadable() {
        let (_cache, mut page) = reserve(2);
        page.refill(spec(2), FRAMES, &mut constant(0.75))
            .expect("first refill");
        let mut produced = 0;
        let mut refuse = |_: usize, _: usize| {
            produced += 1;
            if produced > 2 {
                Err(CacheError::Sample)
            } else {
                Ok(0.5)
            }
        };
        assert_eq!(
            page.refill(spec(2), FRAMES, &mut refuse),
            Err(CacheError::Sample)
        );
        assert!(page.audio().is_none(), "a failed refill reads nothing");
    }

    #[kithara::test]
    fn a_refill_rejects_a_nonfinite_sample() {
        let (_cache, mut page) = reserve(2);
        page.refill(spec(2), FRAMES, &mut constant(0.75))
            .expect("first refill");
        assert_eq!(
            page.refill(spec(2), FRAMES, &mut constant(f32::NAN)),
            Err(CacheError::Sample)
        );
        assert!(page.audio().is_none(), "a refused sample reads nothing");
    }

    #[kithara::test]
    fn a_refill_rejects_invalid_dimensions() {
        let (_cache, mut page) = reserve(2);
        page.refill(spec(2), FRAMES, &mut constant(0.75))
            .expect("first refill");
        assert_eq!(
            page.refill(spec(3), FRAMES, &mut constant(0.5)),
            Err(CacheError::Configuration)
        );
        assert_eq!(
            page.refill(spec(2), FRAMES + 1, &mut constant(0.5)),
            Err(CacheError::Configuration)
        );
        assert_eq!(
            page.refill(spec(2), 0, &mut constant(0.5)),
            Err(CacheError::Configuration)
        );
        assert!(page.audio().is_none(), "an invalid dimension reads nothing");
    }

    #[kithara::test]
    fn a_shorter_refill_pads_the_unused_stride() {
        let (_cache, mut page) = reserve(2);
        page.refill(spec(2), FRAMES, &mut constant(0.75))
            .expect("first refill");
        page.refill(spec(2), FRAMES - 2, &mut constant(0.5))
            .expect("refill");
        let audio = page.audio().expect("readable");
        let view = audio.view(0).expect("page");
        assert_eq!(view.valid_frames(), FRAMES - 2);
        for channel in 0..2 {
            let plane = view.channel(channel).expect("channel");
            assert_eq!(plane.len(), FRAMES);
            assert!(plane[..FRAMES - 2].iter().all(|sample| *sample == 0.5));
            assert!(plane[FRAMES - 2..].iter().all(|sample| *sample == 0.0));
        }
    }

    #[kithara::test]
    fn a_cleared_page_reads_nothing_until_its_next_refill() {
        let (_cache, mut page) = reserve(2);
        page.refill(spec(2), FRAMES, &mut constant(0.5))
            .expect("refill");
        page.clear();
        assert!(page.audio().is_none(), "a cleared page reads nothing");
        page.refill(spec(2), FRAMES, &mut constant(0.25))
            .expect("refill");
        let audio = page.audio().expect("readable");
        let view = audio.view(0).expect("page");
        assert_eq!(view.channel(0).expect("channel")[0], 0.25);
    }

    #[kithara::test]
    fn a_refill_after_a_failure_recovers() {
        let (_cache, mut page) = reserve(2);
        assert!(
            page.refill(spec(2), FRAMES, &mut constant(f32::NAN))
                .is_err()
        );
        page.refill(spec(2), FRAMES, &mut constant(0.5))
            .expect("refill");
        assert!(page.audio().is_some(), "a later refill reads");
    }

    #[kithara::test]
    fn a_refill_leaves_the_region_charge_unchanged() {
        let (cache, mut page) = reserve(2);
        page.refill(spec(2), FRAMES, &mut constant(0.5))
            .expect("first refill");
        let before = cache.pools().stats().allocated_bytes;
        page.refill(spec(2), FRAMES, &mut constant(0.25))
            .expect("second refill");
        assert_eq!(cache.pools().stats().allocated_bytes, before);
    }
}
