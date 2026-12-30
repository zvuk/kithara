use std::{collections::HashMap, hash::RandomState};

use kithara_bufpool::{PoolRegion, SampleBuffer};
use kithara_platform::{
    CancelToken,
    sync::{Arc, OnceLock, Retired, Weak},
};
use kithara_signal::{AudioSpec, FrameCount, PlaneStorage, SourceSpan};

use super::{AnyPage, DerivedId};
use crate::{
    AudioCacheConfig, AudioCacheWriter, CacheElement, CacheError, CacheWritePolicy,
    MaterializationKey, MaterializedAudio, PacketTimeline, PageKey, SpillStatus, TrackScope, disk,
};

pub(crate) fn page_bytes<B: PlaneStorage>(page: &B) -> usize {
    page.capacity() * size_of::<B::Element>()
}

type PageAllocator<S, B> = fn(&PoolRegion<S>, usize) -> Result<B, CacheError>;

pub(crate) struct Page<B: PlaneStorage> {
    pub(crate) samples: B,
    pub(crate) frames: usize,
    pub(crate) span: Option<SourceSpan>,
    pub(crate) packets: PacketTimeline,
}

impl<B: PlaneStorage> Page<B> {
    fn bytes(&self) -> usize {
        page_bytes(&self.samples) + self.packets.bytes()
    }
}

pub(crate) struct Entry<B: PlaneStorage> {
    pub(crate) page: Arc<Page<B>>,
    pub(crate) touched: u64,
}

/// Single off-RT owner of admission, LRU indexing, and producer revisions.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct AudioCache<S, B: PlaneStorage = SampleBuffer>
where
    S: Send + Sync + 'static,
{
    pub(crate) config: AudioCacheConfig<B::Element>,
    pub(crate) cancel: CancelToken,
    pub(crate) derived: HashMap<DerivedId, AnyPage>,
    pub(crate) pages: HashMap<(MaterializationKey, usize), Entry<B>>,
    pub(crate) writers: HashMap<u64, (MaterializationKey, Weak<CancelToken>)>,
    pub(crate) pools: PoolRegion<S>,
    pub(crate) clock: u64,
    retired: Retired<Page<B>>,
    #[field(get = "last_spill_status", copy)]
    pub(crate) last_spill: SpillStatus,
    retired_derived: Vec<AnyPage>,
    allocate: PageAllocator<S, B>,
    staging_bytes: usize,
    pub(crate) packets: Option<crate::timeline::PacketSession>,
    pub(crate) sessions: RandomState,
}

impl<S, B> AudioCache<S, B>
where
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    pub(crate) fn activate_disk(&mut self, k: &MaterializationKey) -> Option<Arc<dyn Send + Sync>> {
        self.config.codec.as_ref()?;
        self.config
            .disk
            .as_mut()?
            .activate(k)
            .inspect_err(|error| tracing::warn!(%error, "audio page disk lease unavailable"))
            .ok()
    }

    pub(crate) fn allocate_page(
        &mut self,
        k: &MaterializationKey,
        pol: CacheWritePolicy,
        metadata: usize,
    ) -> Result<B, CacheError> {
        self.collect();
        let bytes = self.page_payload_bytes(k.spec)?;
        self.make_room_with(bytes, metadata, pol)?;
        let page = self.allocate_samples(bytes / size_of::<B::Element>(), pol)?;
        self.make_room_with(page_bytes(&page), metadata, pol)?;
        Ok(page)
    }

    fn allocate_samples(&mut self, samples: usize, pol: CacheWritePolicy) -> Result<B, CacheError> {
        loop {
            match (self.allocate)(&self.pools, samples) {
                Err(CacheError::Budget) if pol == CacheWritePolicy::Playback => self.evict_one()?,
                result => return result,
            }
        }
    }

    /// Allocate caller-owned PCM from the registered pool for one page or less.
    ///
    /// # Errors
    /// Returns an error for invalid geometry or pool exhaustion.
    pub fn allocate_output(
        &mut self,
        key: &MaterializationKey,
        frames: FrameCount,
        policy: CacheWritePolicy,
    ) -> Result<B, CacheError> {
        self.validate_key(key)?;
        if frames.get() > self.page_frames() {
            return Err(CacheError::Configuration);
        }
        let samples = key
            .spec
            .sample_count(frames)
            .map_err(|_| CacheError::Configuration)?;
        self.collect();
        self.allocate_samples(samples.get(), policy)
    }

    /// Reserve a decoder page and return the pin count that leaves room for replacement.
    /// Release the reservation with `reserve_staging(0, policy)` after drop.
    ///
    /// # Errors
    /// Returns an error for an invalid key, a live reservation or insufficient RAM.
    pub fn allocate_staging(
        &mut self,
        key: &MaterializationKey,
        policy: CacheWritePolicy,
    ) -> Result<(B, usize), CacheError> {
        const STAGING_AND_PAGE: usize = 2;
        self.validate_key(key)?;
        if self.staging_bytes != 0 {
            return Err(CacheError::Configuration);
        }
        let bytes = self.page_payload_bytes(key.spec)?;
        if self.admission_limit(bytes, policy) / bytes < STAGING_AND_PAGE {
            return Err(CacheError::Budget);
        }
        let page = self.allocate_page(key, policy, 0)?;
        let capacity = page_bytes(&page);
        self.reserve_staging(capacity, policy)?;
        let room = self
            .admission_limit(capacity, policy)
            .saturating_sub(capacity);
        let slots = (room / capacity).saturating_sub(1).max(1);
        Ok((page, slots))
    }
}

impl<S, B> AudioCache<S, B>
where
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    /// Return displaced pages to the pool after all callback windows retire.
    pub fn collect(&mut self) {
        self.retired.collect();
        self.retired_derived.retain(|s| !s.is_unpinned());
        self.writers.retain(|_, (_, t)| t.strong_count() > 0);
    }

    /// Return whether `index` of `key` is resident in RAM.
    #[must_use]
    pub fn contains_page(&self, key: &MaterializationKey, index: usize) -> bool {
        self.pages.contains_key(&(key.clone(), index))
    }

    pub(crate) fn evict_one(&mut self) -> Result<(), CacheError> {
        let p = self
            .pages
            .iter()
            .filter(|(_, e)| Arc::strong_count(&e.page) == 1)
            .min_by_key(|(_, e)| e.touched)
            .map(|(k, e)| (e.touched, k.clone()));
        let d = self
            .derived
            .iter()
            .filter(|(_, s)| s.is_unpinned())
            .min_by_key(|(_, s)| s.touched)
            .map(|(k, s)| (s.touched, k.clone()));
        match (p, d) {
            (Some((pt, _)), Some((dt, dk))) if dt < pt => drop(self.derived.remove(&dk)),
            (None, Some((_, dk))) => drop(self.derived.remove(&dk)),
            (Some((_, pk)), _) => {
                let entry = self.pages.remove(&pk).ok_or(CacheError::Budget)?;
                self.spill(&pk.0, pk.1, &entry.page, None);
            }
            (None, None) => return Err(CacheError::Budget),
        }
        Ok(())
    }

    /// Remove unpinned pages and defer active disk deletion until window retirement.
    pub fn evict_source(&mut self, source_id: u64) {
        let _ = self.packets.take_if(|t| t.key.source_id == source_id);
        if let Some((_, w)) = self.writers.remove(&source_id)
            && let Some(t) = w.upgrade()
        {
            t.cancel();
        }
        self.pages.retain(|(k, _), e| {
            if k.source_id != source_id {
                return true;
            }
            if Arc::strong_count(&e.page) > 1 {
                self.retired.retire(Arc::clone(&e.page));
            }
            false
        });
        self.retire_conversions(|key, _| key.source_id == source_id);
        if let Some(d) = &mut self.config.disk {
            d.evict_source(source_id);
        }
    }

    pub(crate) fn insert(&mut self, k: &MaterializationKey, idx: usize, page: Page<B>) {
        self.clock = self.clock.saturating_add(1);
        self.retire_conversions(|key, index| key == k && index == idx);
        let old = self.pages.insert(
            (k.clone(), idx),
            Entry {
                page: Arc::new(page),
                touched: self.clock,
            },
        );
        if let Some(entry) = old
            && Arc::strong_count(&entry.page) > 1
        {
            self.retired.retire(entry.page);
        }
    }

    pub(crate) fn insert_derived(&mut self, id: DerivedId, slot: AnyPage) {
        if let Some(old) = self.derived.insert(id, slot)
            && !old.is_unpinned()
        {
            self.retired_derived.push(old);
        }
    }

    /// Mint a content key with the cache representation, layout and geometry.
    ///
    /// # Errors
    /// Returns an error for invalid channel geometry or scalar policy.
    pub fn key(
        &self,
        scope: TrackScope,
        spec: AudioSpec,
    ) -> Result<MaterializationKey, CacheError> {
        spec.sample_count(FrameCount::new(self.config.page_frames))
            .map_err(|_| CacheError::Configuration)?;
        B::silence().map_err(|_| CacheError::Sample)?;
        let spec_hash =
            disk::spec_hash::<B>(spec, self.config.page_frames, self.config.codec.as_ref());
        Ok(MaterializationKey {
            spec,
            spec_hash: spec_hash.into(),
            params_hash: scope.params_hash,
            revision: scope.revision,
            source_id: scope.source_id,
        })
    }

    fn admission_limit(&self, bytes: usize, pol: CacheWritePolicy) -> usize {
        const MIN_PAGES_WITH_SCAN: usize = 3;
        let limit = self.config.ram_bytes.min(self.pools.stats().max_bytes);
        let scan_room = self.config.disk.is_some()
            && self.config.codec.is_some()
            && pol == CacheWritePolicy::Playback
            && limit.saturating_sub(self.staging_bytes) / bytes.max(1) >= MIN_PAGES_WITH_SCAN;
        limit.saturating_sub(if scan_room { bytes } else { 0 })
    }

    pub(crate) fn make_room_with(
        &mut self,
        bytes: usize,
        extra: usize,
        pol: CacheWritePolicy,
    ) -> Result<(), CacheError> {
        let requested = bytes.checked_add(extra).ok_or(CacheError::Budget)?;
        let room = self
            .admission_limit(bytes, pol)
            .checked_sub(requested)
            .filter(|&n| n >= self.staging_bytes)
            .ok_or(CacheError::Budget)?;
        while self.resident_bytes() > room {
            if pol == CacheWritePolicy::BackgroundScan {
                return Err(CacheError::Budget);
            }
            self.evict_one()?;
        }
        Ok(())
    }

    pub(crate) fn page_payload_bytes(&self, spec: AudioSpec) -> Result<usize, CacheError> {
        spec.sample_count(FrameCount::new(self.config.page_frames))
            .map_err(|_| CacheError::Configuration)?
            .get()
            .checked_mul(size_of::<B::Element>())
            .ok_or(CacheError::Budget)
    }

    /// Borrow the pool region that backs resident pages.
    #[must_use]
    pub const fn pools(&self) -> &PoolRegion<S> {
        &self.pools
    }

    /// Reload ordered page indices off RT. Reverse prefetch passes a reversed iterator.
    ///
    /// # Errors
    /// Returns an error for invalid identity, corrupt pages, or RAM pressure.
    pub fn prefetch<I: IntoIterator<Item = usize>>(
        &mut self,
        key: &MaterializationKey,
        indices: I,
    ) -> Result<usize, CacheError> {
        self.prefetch_replacing(key, indices, None)
    }

    /// Release prior pins only after a successful reload of at least one page.
    /// # Errors
    /// Returns the same errors as [`Self::prefetch`].
    pub fn prefetch_replacing<I: IntoIterator<Item = usize>>(
        &mut self,
        key: &MaterializationKey,
        indices: I,
        prior: Option<&mut MaterializedAudio<B>>,
    ) -> Result<usize, CacheError> {
        self.validate_key(key)?;
        let (frames, mut loaded) = (self.config.page_frames, 0);
        for idx in indices {
            let session = self.packets.as_ref().filter(|s| &s.key == key);
            if let Some(e) = self.pages.get_mut(&(key.clone(), idx))
                && e.page.packets.visible(session)
            {
                self.clock = self.clock.saturating_add(1);
                e.touched = self.clock;
                continue;
            }
            if self.cancel.is_cancelled() {
                return Err(CacheError::Cancelled);
            }
            let (Some(disk), Some(codec)) = (&self.config.disk, &self.config.codec) else {
                break;
            };
            let Some((metadata, read)) = crate::timeline::PacketSession::owners(session)
                .find_map(|owner| {
                    disk.load_page(key, (idx, frames), codec, loaded == 0, owner)
                        .transpose()
                })
                .transpose()?
            else {
                continue;
            };
            let mut page = self.allocate_page(key, CacheWritePolicy::Playback, metadata)?;
            let (frames, span, packets) = read(&mut page)?;
            if packets.bytes() > metadata {
                self.make_room_with(
                    page_bytes(&page),
                    packets.bytes(),
                    CacheWritePolicy::Playback,
                )?;
            }
            self.insert(
                key,
                idx,
                Page {
                    packets,
                    frames,
                    span,
                    samples: page,
                },
            );
            loaded += 1;
        }
        if loaded > 0
            && let Some(window) = prior
        {
            window.table.clear();
        }
        Ok(loaded)
    }

    /// Reserve pooled decoder storage. Pass zero to release the reservation.
    ///
    /// # Errors
    /// Returns a budget error when pins or scan policy prevent admission.
    pub fn reserve_staging(
        &mut self,
        bytes: usize,
        policy: CacheWritePolicy,
    ) -> Result<(), CacheError> {
        if bytes > self.staging_bytes {
            self.collect();
            self.make_room_with(0, bytes - self.staging_bytes, policy)?;
        }
        self.staging_bytes = bytes;
        Ok(())
    }

    /// Resident, retiring and staged PCM and packet storage.
    #[must_use]
    pub fn resident_bytes(&self) -> usize {
        self.pages
            .values()
            .map(|e| e.page.bytes())
            .chain(self.derived.values().map(|s| s.bytes))
            .chain([self.staging_bytes])
            .chain(self.packets.iter().map(|s| s.pending.bytes()))
            .chain(self.retired.iter().map(Page::bytes))
            .chain(self.retired_derived.iter().map(|s| s.bytes))
            .sum()
    }

    fn retire_conversions(&mut self, matches: impl Fn(&MaterializationKey, usize) -> bool) {
        let removed = self
            .derived
            .extract_if(|(key, _, _, index), _| matches(key, *index));
        self.retired_derived
            .extend(removed.filter_map(|(_, page)| (!page.is_unpinned()).then_some(page)));
    }

    pub(crate) fn spill(
        &mut self,
        k: &MaterializationKey,
        idx: usize,
        p: &Page<B>,
        scan: Option<&crate::writer::DiskLease>,
    ) -> SpillStatus {
        self.last_spill = match (&mut self.config.disk, &self.config.codec) {
            (Some(d), Some(c)) => d.write_page(
                k,
                (idx, p.frames),
                p.span,
                (&p.samples, &p.packets),
                c,
                scan,
            ),
            _ => SpillStatus::Disabled,
        };
        self.last_spill
    }

    /// Bind an existing registered pool key. No second pool is created.
    ///
    /// # Errors
    /// Returns an error for an invalid budget or geometry.
    pub fn try_new<K: PageKey<S, Buffer = B>>(
        config: AudioCacheConfig<B::Element>,
        pools: PoolRegion<S>,
        cancel: &CancelToken,
    ) -> Result<Self, CacheError> {
        if config.page_frames == 0 || size_of::<B::Element>() == 0 || config.ram_bytes == 0 {
            return Err(CacheError::Configuration);
        }
        Ok(Self {
            config,
            pools,
            allocate: K::allocate_page,
            cancel: cancel.child(),
            clock: 0,
            derived: HashMap::new(),
            last_spill: SpillStatus::Disabled,
            pages: HashMap::new(),
            retired: Retired::default(),
            retired_derived: Vec::new(),
            staging_bytes: 0,
            packets: None,
            sessions: RandomState::new(),
            writers: HashMap::new(),
        })
    }

    /// Return the resident frame count without equilibrium padding.
    #[must_use]
    pub fn valid_frames(&self, key: &MaterializationKey, index: usize) -> Option<usize> {
        self.pages.get(&(key.clone(), index)).map(|e| e.page.frames)
    }

    pub(crate) fn validate_key(&self, k: &MaterializationKey) -> Result<(), CacheError> {
        let scope = TrackScope::new(k.source_id)
            .with_revision(k.revision)
            .with_params_hash(k.params_hash);
        (*k == self.key(scope, k.spec)?)
            .then_some(())
            .ok_or(CacheError::Configuration)
    }

    /// Start a revision and cancel superseded work for this source.
    ///
    /// # Errors
    /// Returns an error if the key belongs to a different cache geometry.
    pub fn writer(
        &mut self,
        key: &MaterializationKey,
        policy: CacheWritePolicy,
    ) -> Result<AudioCacheWriter, CacheError> {
        self.validate_key(key)?;
        self.writers.retain(|_, (_, t)| t.strong_count() > 0);
        let found = match self.writers.get(&key.source_id) {
            Some((old, w)) if old == key => w.upgrade(),
            Some((_, w)) => {
                if let Some(previous) = w.upgrade() {
                    previous.cancel();
                }
                None
            }
            None => None,
        };
        let cancel = found.unwrap_or_else(|| {
            let next = Arc::new(self.cancel.child());
            self.writers
                .insert(key.source_id, (key.clone(), Arc::downgrade(&next)));
            next
        });
        let lease = OnceLock::new();
        if policy == CacheWritePolicy::Playback {
            lease.get_or_init(|| self.activate_disk(key));
        }
        Ok(AudioCacheWriter {
            cancel,
            policy,
            key: key.clone(),
            lease,
        })
    }

    delegate::delegate! {
        to self.config {
            /// Return the configured page length in frames.
            #[must_use]
            #[field]
            pub const fn page_frames(&self) -> usize;
            /// Return the configured RAM budget in bytes.
            #[must_use]
            #[field]
            pub const fn ram_bytes(&self) -> usize;
        }
    }
}

impl<S: Send + Sync + 'static, B: PlaneStorage> Drop for AudioCache<S, B> {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
