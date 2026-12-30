use kithara_platform::{
    CancelToken,
    sync::{Arc, OnceLock},
};
use kithara_signal::{PlaneStorage, SourceSpan};

use crate::{
    AudioCache, AudioProducer, CacheElement, CacheError, CacheWritePolicy, MaterializationKey,
    MaterializedAudio, PacketTimeline, SpillStatus, cache::Page,
};

pub(crate) type DiskLease = OnceLock<Option<Arc<dyn Send + Sync>>>;

/// Off-RT write capability for one immutable source revision.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct AudioCacheWriter {
    #[field(get = "cancel_token", deref = "CancelToken")]
    pub(crate) cancel: Arc<CancelToken>,
    pub(crate) policy: CacheWritePolicy,
    pub(crate) key: MaterializationKey,
    pub(crate) lease: DiskLease,
}

/// Result of one page admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteStatus {
    Resident,
    Disk(SpillStatus),
    Skipped,
}

impl AudioCacheWriter {
    pub(crate) fn check_owner<S: Send + Sync + 'static, B: PlaneStorage>(
        &self,
        cache: &AudioCache<S, B>,
    ) -> Result<(), CacheError> {
        if self.cancel.is_cancelled() {
            return Err(CacheError::Cancelled);
        }
        let current = cache
            .writers
            .get(&self.key.source_id)
            .and_then(|(_, w)| w.upgrade());
        if current.is_none_or(|token| !Arc::ptr_eq(&token, &self.cancel)) {
            return Err(CacheError::Configuration);
        }
        Ok(())
    }

    fn check_write<S: Send + Sync + 'static, B: PlaneStorage>(
        &self,
        cache: &AudioCache<S, B>,
        index: usize,
        frames: usize,
        span: Option<SourceSpan>,
    ) -> Result<(), CacheError> {
        self.check_owner(cache)?;
        let pf = cache.config.page_frames;
        if span.is_some_and(|span| usize::try_from(span.output_frames()) != Ok(frames))
            || frames > pf
            || index
                .checked_mul(pf)
                .and_then(|b| b.checked_add(frames))
                .is_none()
        {
            return Err(CacheError::Configuration);
        }
        Ok(())
    }

    /// Publish one complete page. An existing page is never mutated.
    ///
    /// # Errors
    /// Returns an error for cancellation, invalid samples, budget or disk invalidation failure.
    pub fn write<S, B, P>(
        &self,
        cache: &mut AudioCache<S, B>,
        index: usize,
        frames: usize,
        span: Option<SourceSpan>,
        producer: &mut P,
    ) -> Result<WriteStatus, CacheError>
    where
        S: Send + Sync + 'static,
        B: PlaneStorage + Send + Sync + 'static,
        B::Element: CacheElement,
        P: AudioProducer<B::Element> + ?Sized,
    {
        self.publish(
            cache,
            index,
            frames,
            span,
            PacketTimeline::default(),
            producer,
        )
    }

    fn existing_status<S: Send + Sync + 'static, B: PlaneStorage>(
        &self,
        cache: &mut AudioCache<S, B>,
        (index, frames): (usize, usize),
        span: Option<SourceSpan>,
        packets: &PacketTimeline,
    ) -> Option<WriteStatus> {
        let entry = cache.pages.get_mut(&(self.key.clone(), index))?;
        let session = cache.packets.as_ref().filter(|s| s.key == self.key);
        if entry.page.frames == frames
            && entry.page.span == span
            && entry.page.packets.visible(session)
        {
            cache.clock = cache.clock.saturating_add(1);
            entry.touched = cache.clock;
            return Some(WriteStatus::Resident);
        }
        let no_disk = cache.config.disk.is_none() || cache.config.codec.is_none();
        let skip = self.policy == CacheWritePolicy::BackgroundScan
            && (packets.owner() != Some(0) || entry.page.packets.owner() == Some(0) || no_disk);
        skip.then_some(WriteStatus::Skipped)
    }

    fn publish<S, B, P>(
        &self,
        cache: &mut AudioCache<S, B>,
        index: usize,
        frames: usize,
        span: Option<SourceSpan>,
        packets: PacketTimeline,
        producer: &mut P,
    ) -> Result<WriteStatus, CacheError>
    where
        S: Send + Sync + 'static,
        B: PlaneStorage + Send + Sync + 'static,
        B::Element: CacheElement,
        P: AudioProducer<B::Element> + ?Sized,
    {
        self.check_write(cache, index, frames, span)?;
        if let Some(status) = self.existing_status(cache, (index, frames), span, &packets) {
            return Ok(status);
        }
        let pf = cache.config.page_frames;
        let mut page = match cache.allocate_page(&self.key, self.policy, packets.bytes()) {
            Ok(p) => p,
            Err(CacheError::Budget) if self.policy == CacheWritePolicy::BackgroundScan => {
                return Ok(WriteStatus::Skipped);
            }
            Err(e) => return Err(e),
        };
        for (ch, plane) in page.chunks_exact_mut(pf).enumerate() {
            for (off, slot) in plane.iter_mut().take(frames).enumerate() {
                if self.cancel.is_cancelled() {
                    return Err(CacheError::Cancelled);
                }
                let val = producer.sample(index * pf + off, ch)?;
                if !val.is_valid() {
                    return Err(CacheError::Sample);
                }
                *slot = val;
            }
        }
        if self.cancel.is_cancelled() {
            return Err(CacheError::Cancelled);
        }
        let page = Page {
            packets,
            frames,
            span,
            samples: page,
        };
        if let (Some(disk), Some(_)) = (&mut cache.config.disk, &cache.config.codec) {
            if self.policy == CacheWritePolicy::BackgroundScan {
                return Ok(WriteStatus::Disk(cache.spill(
                    &self.key,
                    index,
                    &page,
                    Some(&self.lease),
                )));
            }
            if disk.invalidate_superseded(&self.key, (index, frames), span, &page.packets)? {
                tracing::warn!("stale audio page quarantined");
            }
        }
        cache.insert(&self.key, index, page);
        Ok(WriteStatus::Resident)
    }

    /// Publish packet boundaries only for PCM admitted to RAM or disk.
    ///
    /// # Errors
    /// Returns a page write error or an invalid packet range.
    pub fn write_packets<S, B, P>(
        &self,
        cache: &mut AudioCache<S, B>,
        index: usize,
        span: SourceSpan,
        producer: &mut P,
    ) -> Result<WriteStatus, CacheError>
    where
        S: Send + Sync + 'static,
        B: PlaneStorage + Send + Sync + 'static,
        B::Element: CacheElement,
        P: AudioProducer<B::Element> + ?Sized,
    {
        let frames =
            usize::try_from(span.output_frames()).map_err(|_| CacheError::Configuration)?;
        self.check_owner(cache)?;
        let packets = cache.take_packets(&self.key, frames)?;
        self.publish(cache, index, frames, Some(span), packets, producer)
    }
}

impl<S, B> AudioCache<S, B>
where
    S: Send + Sync + 'static,
    B: PlaneStorage + Send + Sync + 'static,
    B::Element: CacheElement,
{
    /// Render a short finite producer once and pin every page before the next write.
    ///
    /// # Errors
    /// Returns an error for cancellation, invalid samples, or insufficient RAM.
    pub fn materialize<P>(
        &mut self,
        key: &MaterializationKey,
        frames: usize,
        producer: &mut P,
    ) -> Result<MaterializedAudio<B>, CacheError>
    where
        P: AudioProducer<B::Element> + ?Sized,
    {
        self.validate_key(key)?;
        let (pf, pb) = (self.config.page_frames, self.page_payload_bytes(key.spec)?);
        let count = frames.div_ceil(pf);
        let cap = self.pools.stats().max_bytes.min(self.config.ram_bytes);
        if count.checked_mul(pb).is_none_or(|need| need > cap) {
            return Err(CacheError::Budget);
        }
        let writer = self.writer(key, CacheWritePolicy::Playback)?;
        let mut pins: Vec<MaterializedAudio<B>> = Vec::with_capacity(count);
        for idx in 0..count {
            writer.write(self, idx, (frames - idx * pf).min(pf), None, producer)?;
            pins.push(self.pin(key, idx..idx + 1)?);
        }
        self.pin(key, 0..count)
    }
}
