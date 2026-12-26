use kithara_bufpool::HasPool;
use kithara_platform::sync::Arc;
use kithara_sample::{Sample, SamplePolicy, SampleRepr};
use kithara_signal::AudioSpec;

use crate::{AudioDisk, DiskCodec, disk::DiskStore};

/// Cache admission or producer failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum CacheError {
    #[error("invalid audio cache configuration or key")]
    Configuration,
    #[error("audio cache RAM budget exhausted")]
    Budget,
    #[error("audio materialization cancelled")]
    Cancelled,
    #[error("invalid producer sample")]
    Sample,
    #[error("cross-format preparation is unavailable")]
    UnsupportedPreparation,
    #[error("invalid audio page descriptor or payload")]
    DiskPage,
}

/// Sample validity at the materialization boundary.
pub trait CacheElement: Copy + Send + Sync + 'static {
    /// Check a value before it enters the resident table.
    fn is_valid(self) -> bool {
        true
    }
}

impl CacheElement for f32 {
    fn is_valid(self) -> bool {
        self.is_finite()
    }
}

impl<T: SampleRepr, P: SamplePolicy<T>> CacheElement for Sample<T, P> where Self: Send + Sync {}

/// Off-RT scalar producer. Coordinates are absolute frames and channel indices.
pub trait AudioProducer<E = f32> {
    /// Produce one scalar or stop materialization.
    ///
    /// # Errors
    /// Returns the producer's admission or cancellation error.
    fn sample(&mut self, frame: usize, channel: usize) -> Result<E, CacheError>;
}

impl<E, F: FnMut(usize, usize) -> Result<E, CacheError>> AudioProducer<E> for F {
    fn sample(&mut self, frame: usize, channel: usize) -> Result<E, CacheError> {
        self(frame, channel)
    }
}

impl<E> dyn AudioProducer<E> {
    /// Adapt an off-RT generator without allocating an adapter.
    #[must_use]
    pub const fn from_fn<F: FnMut(usize, usize) -> Result<E, CacheError>>(function: F) -> F {
        function
    }
}

/// Content identity. A changed revision or parameter digest creates new pages.
#[derive(Clone, Debug, PartialEq, Eq, Hash, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct MaterializationKey {
    #[field(get, deref = "str")]
    pub(crate) spec_hash: Arc<str>,
    #[field(get, copy)]
    pub(crate) spec: AudioSpec,
    #[field(get, copy)]
    pub(crate) params_hash: u64,
    #[field(get, copy)]
    pub(crate) revision: u64,
    #[field(get, copy)]
    pub(crate) source_id: u64,
}

/// Admission lane. Scans never displace playback pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CacheWritePolicy {
    Playback,
    BackgroundScan,
}

/// Source identity, revision, parameter digest, and admission policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, with, const_fn)]
#[non_exhaustive]
pub struct TrackScope {
    #[field(get, copy, with(doc = "Set the RAM and disk admission policy."))]
    pub(crate) policy: CacheWritePolicy,
    #[field(get, copy, with(doc = "Set the producer parameter digest."))]
    pub(crate) params_hash: u64,
    #[field(get, copy, with(doc = "Set the source revision or variant ordinal."))]
    pub(crate) revision: u64,
    #[field(get, copy)]
    pub(crate) source_id: u64,
}

impl TrackScope {
    /// Create a playback scope at revision zero and parameter digest zero.
    #[must_use]
    pub const fn new(source_id: u64) -> Self {
        Self {
            source_id,
            params_hash: 0,
            policy: CacheWritePolicy::Playback,
            revision: 0,
        }
    }
}

/// Cache resources and page geometry.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
#[non_exhaustive]
pub struct AudioCacheConfig<E = f32> {
    /// Attach a stable wire encoding for disk pages.
    #[field(with, option_set_some)]
    pub(crate) codec: Option<DiskCodec<E>>,
    pub(crate) disk: Option<Box<dyn DiskStore<E>>>,
    pub(crate) page_frames: usize,
    pub(crate) ram_bytes: usize,
}

impl<E> AudioCacheConfig<E> {
    /// Build a RAM-only cache config with the given budget and page size.
    #[must_use]
    pub const fn new(ram_bytes: usize, page_frames: usize) -> Self {
        Self {
            page_frames,
            ram_bytes,
            codec: None,
            disk: None,
        }
    }

    /// Attach a dedicated derived-page store.
    #[must_use]
    pub fn with_disk<S>(mut self, disk: AudioDisk<S>) -> Self
    where
        S: HasPool<u8> + Send + Sync + 'static,
        E: Copy + 'static,
    {
        self.disk = Some(Box::new(disk));
        self
    }
}
