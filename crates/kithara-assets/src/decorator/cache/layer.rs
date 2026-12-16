#![forbid(unsafe_code)]

use std::{fmt, num::NonZeroUsize, path::Path};

use dashmap::DashSet;
use kithara_platform::sync::{Arc, Mutex};
use kithara_storage::ResourceStatus;
use lru::LruCache;

use super::{
    handle::{CachedReader, CachedWriter, EnforceCapacity, WriterLive, WriterWatch},
    policy::CachePolicy,
};
use crate::{
    decorator::{Assets, Capabilities},
    error::{AssetsError, AssetsResult},
    layout::ResourceKey,
    resource::{AcquisitionResult, AssetResourceState, ReadSide, RequestIdentity, WriteSide},
};

/// Opaque byte discriminator for cache entries. `Debug` is redacted: the
/// bytes can be key material (e.g. AES `key||iv`).
#[derive(Clone, derive_more::Debug, Eq, PartialEq, Hash)]
#[debug("CtxIdentity(<{} bytes>)", _0.len())]
pub(crate) struct CtxIdentity(Box<[u8]>);

impl From<&[u8]> for CtxIdentity {
    fn from(bytes: &[u8]) -> Self {
        Self(bytes.into())
    }
}

/// Projects a processing context to its [`CtxIdentity`] cache discriminator.
pub(crate) trait CacheIdentity {
    fn cache_identity(&self) -> CtxIdentity;
}

impl CacheIdentity for crate::decorator::ProcessCtx {
    fn cache_identity(&self) -> CtxIdentity {
        self.identity().into()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct CacheKey {
    key: ResourceKey,
    identity: Option<RequestIdentity>,
    ctx: Option<CtxIdentity>,
}

#[derive(Clone, Debug)]
struct CacheEntry<R> {
    reader: R,
    writer: WriterWatch,
}

impl<R: ReadSide> CacheEntry<R> {
    fn is_committed(&self) -> bool {
        !self.is_writing() && matches!(self.reader.status(), ResourceStatus::Committed { .. })
    }

    fn is_dead(&self) -> bool {
        !self.is_writing() && !self.is_committed()
    }

    fn is_writing(&self) -> bool {
        self.writer.is_live()
    }
}

type Cache<R> = Mutex<LruCache<CacheKey, CacheEntry<R>>>;
type SharedCache<A> = Arc<Cache<<A as Assets>::ReadyRes>>;
type CacheMap<A> = LruCache<CacheKey, CacheEntry<<A as Assets>::ReadyRes>>;

/// A decorator that caches opened resources in memory with LRU eviction.
///
/// Cache key is `(ResourceKey, Option<RequestIdentity>, Option<Ctx>)`; the
/// `ResourceKey` carries its own asset namespace. Absolute keys bypass caching.
#[derive_where::derive_where(Clone; A: Assets, C: Clone)]
pub struct CachedAssets<A, C = (NonZeroUsize, Option<u64>)>
where
    A: Assets,
    C: CachePolicy,
{
    inner: Arc<A>,
    pinned: Arc<DashSet<ResourceKey>>,
    policy: C,
    enforce_capacity: Option<EnforceCapacity>,
    on_invalidated: Option<crate::store::OnInvalidatedFn>,
    cache: SharedCache<A>,
    /// True when dropping a resource handle frees its bytes (ephemeral
    /// backing). Only then does LRU displacement mean the data is gone
    /// and `on_invalidated` must fire. For durable backends the bytes
    /// survive on disk, so displacement is a transparent cache miss.
    volatile: bool,
}

impl<A, C> fmt::Debug for CachedAssets<A, C>
where
    A: Assets,
    C: CachePolicy,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let size = self.cache.try_lock().ok().map(|c| c.len());
        f.debug_struct("CachedAssets")
            .field("cache_size", &size)
            .finish_non_exhaustive()
    }
}

impl<A, C> CachedAssets<A, C>
where
    A: Assets,
    C: CachePolicy,
{
    /// Repair a stale availability voucher without retiring a live or restored generation.
    /// Acquisition and removal share this cache lock. A writer stays protected through
    /// commit, so publication either precedes this check or remains owned by that writer.
    pub(crate) fn invalidate_unopenable(&self, key: &ResourceKey) -> AssetsResult<bool> {
        if key.is_absolute() {
            return Err(AssetsError::InvalidKey);
        }
        let mut cache = self.cache.lock();
        if cache.iter().any(|(candidate, entry)| {
            candidate.key == *key && (Self::is_protected_resource(entry) || entry.is_committed())
        }) {
            return Ok(false);
        }
        match self.inner.open_resource(key, None) {
            Ok(_) => return Ok(false),
            Err(AssetsError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        self.inner.remove_resource(key)?;
        let keys: Vec<_> = cache
            .iter()
            .filter(|(candidate, _)| candidate.key == *key)
            .map(|(candidate, _)| candidate.clone())
            .collect();
        for candidate in keys {
            cache.pop(&candidate);
        }
        drop(cache);
        self.pinned.remove(key);
        Ok(true)
    }

    pub(crate) fn cache_capacity(&self) -> NonZeroUsize {
        self.policy.capacity()
    }

    fn cache_entry(
        &self,
        cache: &mut CacheMap<A>,
        key: CacheKey,
        entry: CacheEntry<A::ReadyRes>,
    ) -> Vec<ResourceKey> {
        let mut invalidated: Vec<ResourceKey> = Vec::new();

        let effective = self.policy.capacity().get() + self.pinned_cache_count(cache);

        while cache.len() >= effective {
            let Some(displaced) = self.pop_evictable(cache) else {
                break;
            };
            if self.volatile {
                invalidated.push(displaced.key);
            }
        }

        if cache.len() >= cache.cap().get() {
            let grow = NonZeroUsize::new(cache.len() + 1)
                .expect("BUG: cache overflow capacity must stay non-zero");
            cache.resize(grow);
        }

        if let Some((displaced, _)) = cache.push(key, entry)
            && self.volatile
        {
            invalidated.push(displaced.key);
        }

        invalidated
    }

    fn cached_state(&self, key: &ResourceKey) -> Option<AssetResourceState> {
        let (committed, has_active) = {
            let mut cache = self.cache.lock();
            let mut committed = None;
            let mut has_active = false;
            let mut promote_key = None;

            for (cache_key, entry) in cache.iter() {
                if cache_key.key != *key {
                    continue;
                }

                match entry.reader.status() {
                    ResourceStatus::Failed(reason) => {
                        return Some(AssetResourceState::Failed(reason));
                    }
                    ResourceStatus::Active | ResourceStatus::Cancelled => has_active = true,
                    ResourceStatus::Committed { final_len } => {
                        if committed.is_none() {
                            committed = Some(AssetResourceState::Committed { final_len });
                            promote_key = Some(cache_key.clone());
                        }
                    }
                }
            }

            if let Some(pk) = promote_key {
                cache.promote(&pk);
            }
            drop(cache);
            (committed, has_active)
        };

        if has_active {
            return Some(AssetResourceState::Active);
        }

        committed
    }

    /// A committed resource of unknown length counts as unbounded, so it cannot stay in a
    /// byte-bounded cache.
    fn committed_bytes(entry: &CacheEntry<A::ReadyRes>) -> Option<u64> {
        let ResourceStatus::Committed { final_len } = entry.reader.status() else {
            return None;
        };
        Some(final_len.or_else(|| entry.reader.len()).unwrap_or(u64::MAX))
    }

    /// Finishes an insertion whose cache guard the caller has already dropped:
    /// notify the invalidation callback for each displaced key, then run
    /// capacity enforcement. The guard stays in the caller so the lock
    /// boundary and the callback's reentrant access remain visible.
    fn complete_insertion(&self, displaced: Vec<ResourceKey>) {
        if let Some(cb) = &self.on_invalidated {
            for displaced_key in displaced {
                cb(&displaced_key);
            }
        }
        if let Some(enforce) = &self.enforce_capacity {
            enforce();
        }
    }

    fn is_pinned(pinned: &DashSet<ResourceKey>, key: &CacheKey) -> bool {
        pinned.contains(&key.key)
    }

    fn is_pinned_key(&self, key: &CacheKey) -> bool {
        Self::is_pinned(&self.pinned, key)
    }

    fn is_protected_resource(entry: &CacheEntry<A::ReadyRes>) -> bool {
        entry.is_writing() || matches!(entry.reader.status(), ResourceStatus::Active)
    }

    fn pinned_cache_count(&self, cache: &CacheMap<A>) -> usize {
        cache
            .iter()
            .filter(|(k, e)| Self::is_protected_resource(e) || self.pinned.contains(&k.key))
            .count()
    }

    /// The victim is the least recently used evictable entry: iteration yields most- to
    /// least-recently-used, so the last candidate is the one to drop.
    fn pop_evictable(&self, cache: &mut CacheMap<A>) -> Option<CacheKey> {
        let key = cache
            .iter()
            .filter(|(key, entry)| !Self::is_protected_resource(entry) && !self.is_pinned_key(key))
            .map(|(key, _)| key.clone())
            .last()?;
        cache.pop(&key)?;
        Some(key)
    }

    fn retained_bytes(cache: &CacheMap<A>, pinned: &DashSet<ResourceKey>) -> u64 {
        cache
            .iter()
            .filter(|(key, _)| !Self::is_pinned(pinned, key))
            .filter_map(|(_, entry)| Self::committed_bytes(entry))
            .fold(0_u64, u64::saturating_add)
    }

    fn trim_to_max_bytes(
        cache: &mut CacheMap<A>,
        pinned: &DashSet<ResourceKey>,
        max_bytes: u64,
    ) -> Vec<ResourceKey> {
        let mut invalidated: Vec<ResourceKey> = Vec::new();
        while Self::retained_bytes(cache, pinned) > max_bytes {
            let Some(key) = cache
                .iter()
                .filter(|(key, entry)| {
                    Self::committed_bytes(entry).is_some_and(|bytes| bytes > 0)
                        && !Self::is_protected_resource(entry)
                        && !Self::is_pinned(pinned, key)
                })
                .map(|(key, _)| key.clone())
                .last()
            else {
                break;
            };
            if cache.pop(&key).is_some() && !invalidated.contains(&key.key) {
                invalidated.push(key.key);
            }
        }
        invalidated
    }

    pub(crate) fn with_policy(
        inner: Arc<A>,
        policy: C,
        on_invalidated: Option<crate::store::OnInvalidatedFn>,
        volatile: bool,
    ) -> Self {
        let cache = Arc::new(Mutex::new(LruCache::new(policy.capacity())));
        let pinned = Arc::new(DashSet::new());
        let enforce_capacity = (volatile && policy.max_bytes().is_some()).then(|| {
            let cache = Arc::clone(&cache);
            let pinned = Arc::clone(&pinned);
            let on_invalidated = on_invalidated.clone();
            let policy = policy.clone();
            Arc::new(move || {
                let invalidated = {
                    let mut cache = cache.lock();
                    policy.max_bytes().map_or_else(Vec::new, |max_bytes| {
                        Self::trim_to_max_bytes(&mut cache, &pinned, max_bytes)
                    })
                };
                if let Some(cb) = &on_invalidated {
                    for key in invalidated {
                        cb(&key);
                    }
                }
            }) as EnforceCapacity
        });
        Self {
            inner,
            pinned,
            policy,
            enforce_capacity,
            on_invalidated,
            cache,
            volatile,
        }
    }

    /// Wrap an [`AcquisitionResult`] from the inner store in cache wrappers.
    fn wrap_acq(
        &self,
        key: &ResourceKey,
        acq: AcquisitionResult<A::ActiveRes, A::ReadyRes>,
        live: WriterLive,
    ) -> AcquisitionResult<CachedWriter<A::ActiveRes>, CachedReader<A::ReadyRes>> {
        match acq {
            AcquisitionResult::Pending(w) => {
                AcquisitionResult::Pending(self.wrap_writer(key, w, live))
            }
            AcquisitionResult::Ready(r) => AcquisitionResult::Ready(self.wrap_reader(key, r)),
            AcquisitionResult::Joined(r) => AcquisitionResult::Joined(self.wrap_reader(key, r)),
        }
    }

    /// Wrap a reader of the generation `writer` watches.
    fn wrap_joined(
        &self,
        key: &ResourceKey,
        inner: A::ReadyRes,
        writer: WriterWatch,
    ) -> CachedReader<A::ReadyRes> {
        CachedReader::new(
            Arc::clone(&self.pinned),
            key.clone(),
            inner,
            self.enforce_capacity.clone(),
            writer,
        )
    }

    fn wrap_reader(&self, key: &ResourceKey, inner: A::ReadyRes) -> CachedReader<A::ReadyRes> {
        self.wrap_joined(key, inner, WriterWatch::none())
    }

    fn wrap_writer(
        &self,
        key: &ResourceKey,
        inner: A::ActiveRes,
        live: WriterLive,
    ) -> CachedWriter<A::ActiveRes> {
        CachedWriter::new(
            Arc::clone(&self.pinned),
            key.clone(),
            inner,
            self.enforce_capacity.clone(),
            live,
        )
    }
}

impl<A> CachedAssets<A>
where
    A: Assets,
{
    pub fn new(
        inner: Arc<A>,
        capacity: NonZeroUsize,
        on_invalidated: Option<crate::store::OnInvalidatedFn>,
        volatile: bool,
    ) -> Self {
        Self::with_max_bytes(inner, capacity, on_invalidated, volatile, None)
    }

    pub(crate) fn with_max_bytes(
        inner: Arc<A>,
        capacity: NonZeroUsize,
        on_invalidated: Option<crate::store::OnInvalidatedFn>,
        volatile: bool,
        max_bytes: Option<u64>,
    ) -> Self {
        Self::with_policy(inner, (capacity, max_bytes), on_invalidated, volatile)
    }
}

impl<A, C> Assets for CachedAssets<A, C>
where
    A: Assets,
    A::Context: CacheIdentity,
    C: CachePolicy,
{
    type ActiveRes = CachedWriter<A::ActiveRes>;
    type Context = A::Context;
    type ReadyRes = CachedReader<A::ReadyRes>;

    /// A live writer stays the only writer of its generation, so a second party joins as a reader.
    /// A slot without one mints a fresh-generation writer, and its current-generation reader view
    /// is cached so concurrent opens block on the new generation's gate.
    fn acquire_resource_with_ctx(
        &self,
        key: &ResourceKey,
        identity: Option<&RequestIdentity>,
        ctx: Option<Self::Context>,
    ) -> AssetsResult<AcquisitionResult<Self::ActiveRes, Self::ReadyRes>> {
        if key.is_absolute() {
            return Ok(self.wrap_acq(
                key,
                self.inner.acquire_resource_with_ctx(key, identity, ctx)?,
                WriterLive::new().0,
            ));
        }

        let cache_key = CacheKey {
            key: key.clone(),
            identity: identity.cloned(),
            ctx: ctx.as_ref().map(CacheIdentity::cache_identity),
        };
        let mut cache = self.cache.lock();

        let hit = cache.get(&cache_key).cloned();
        if let Some(hit) = hit {
            if hit.is_writing() {
                drop(cache);
                return Ok(AcquisitionResult::Joined(
                    self.wrap_joined(key, hit.reader, hit.writer),
                ));
            }
            if hit.is_committed() {
                drop(cache);
                return Ok(AcquisitionResult::Ready(self.wrap_reader(key, hit.reader)));
            }
            let writer = hit.reader.reactivate()?;
            let (live, watch) = WriterLive::new();
            cache.put(
                cache_key,
                CacheEntry {
                    reader: writer.reader(),
                    writer: watch,
                },
            );
            drop(cache);
            return Ok(AcquisitionResult::Pending(
                self.wrap_writer(key, writer, live),
            ));
        }

        let acq = self.inner.acquire_resource_with_ctx(key, identity, ctx)?;
        let (live, watch) = WriterLive::new();
        let (reader_for_cache, writer) = match &acq {
            AcquisitionResult::Pending(w) => (w.reader(), watch),
            AcquisitionResult::Ready(r) | AcquisitionResult::Joined(r) => {
                (r.clone(), WriterWatch::none())
            }
        };
        let displaced = self.cache_entry(
            &mut cache,
            cache_key,
            CacheEntry {
                reader: reader_for_cache,
                writer,
            },
        );
        drop(cache);
        self.complete_insertion(displaced);

        Ok(self.wrap_acq(key, acq, live))
    }

    fn delete_asset(&self, asset_root: &str) -> AssetsResult<()> {
        {
            let mut cache = self.cache.lock();

            let keys_to_remove: Vec<CacheKey> = cache
                .iter()
                .filter(|(k, _)| k.key.asset_root() == Some(asset_root))
                .map(|(k, _)| k.clone())
                .collect();

            for key in keys_to_remove {
                cache.pop(&key);
            }
        }

        self.inner.delete_asset(asset_root)
    }

    fn open_resource_with_ctx(
        &self,
        key: &ResourceKey,
        identity: Option<&RequestIdentity>,
        ctx: Option<Self::Context>,
    ) -> AssetsResult<Self::ReadyRes> {
        if key.is_absolute() {
            return Ok(
                self.wrap_reader(key, self.inner.open_resource_with_ctx(key, identity, ctx)?)
            );
        }

        let cache_key = CacheKey {
            key: key.clone(),
            identity: identity.cloned(),
            ctx: ctx.as_ref().map(CacheIdentity::cache_identity),
        };

        let mut cache = self.cache.lock();

        let dead = cache.peek(&cache_key).is_some_and(CacheEntry::is_dead);
        if !dead && let Some(entry) = cache.get(&cache_key) {
            return Ok(self.wrap_reader(key, entry.reader.clone()));
        }

        if ctx.is_none()
            && let Some(res) = cache
                .iter()
                .find(|(candidate_key, entry)| candidate_key.key == *key && entry.is_committed())
                .map(|(_, entry)| entry.reader.clone())
        {
            return Ok(self.wrap_reader(key, res));
        }

        let res = self.inner.open_resource_with_ctx(key, identity, ctx)?;
        if dead {
            cache.put(
                cache_key,
                CacheEntry {
                    reader: res.clone(),
                    writer: WriterWatch::none(),
                },
            );
            drop(cache);
            return Ok(self.wrap_reader(key, res));
        }
        let displaced = self.cache_entry(
            &mut cache,
            cache_key,
            CacheEntry {
                reader: res.clone(),
                writer: WriterWatch::none(),
            },
        );
        drop(cache);
        self.complete_insertion(displaced);

        Ok(self.wrap_reader(key, res))
    }

    fn remove_resource(&self, key: &ResourceKey) -> AssetsResult<()> {
        {
            let mut cache = self.cache.lock();
            let keys_to_remove: Vec<CacheKey> = cache
                .iter()
                .filter(|(cache_key, _)| cache_key.key == *key)
                .map(|(cache_key, _)| cache_key.clone())
                .collect();
            for cache_key in keys_to_remove {
                cache.pop(&cache_key);
            }
        }
        self.pinned.remove(key);
        self.inner.remove_resource(key)
    }

    fn resource_state(&self, key: &ResourceKey) -> AssetsResult<AssetResourceState> {
        if let Some(state) = self.cached_state(key) {
            return Ok(state);
        }

        self.inner.resource_state(key)
    }

    delegate::delegate! {
        to self.inner {
            fn capabilities(&self) -> Capabilities;
            fn root_dir(&self) -> &Path;
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::{
        fs,
        path::Path,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use kithara_platform::{CancelToken, sync::Arc, thread, tokio::sync::mpsc};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        backend::{DiskAssetStore, MemAssetStore},
        consts,
        decorator::Capabilities,
        resource::{BaseReader, BaseWriter},
    };

    /// Stream `data` through a Pending writer and commit it.
    fn commit_writer<W: WriteSide>(acq: AcquisitionResult<W, W::Reader>, data: &[u8]) {
        let AcquisitionResult::Pending(w) = acq else {
            panic!("expected a Pending writer");
        };
        w.write_at(0, data)
            .expect("invariant: pending test writer accepts payload bytes");
        w.commit(Some(data.len() as u64))
            .expect("invariant: pending test writer commits its complete payload");
    }

    /// Extract the Pending writer or panic.
    fn pending<W: WriteSide>(acq: AcquisitionResult<W, W::Reader>) -> W {
        match acq {
            AcquisitionResult::Pending(w) => w,
            AcquisitionResult::Ready(_) | AcquisitionResult::Joined(_) => {
                panic!("expected a Pending writer")
            }
        }
    }

    /// The base stores (`DiskAssetStore` / `MemAssetStore`) carry `Context =
    /// ()`: no processing, so every entry shares one empty identity.
    impl CacheIdentity for () {
        fn cache_identity(&self) -> CtxIdentity {
            [].as_slice().into()
        }
    }

    /// Exact-byte cache identity for the `u8` mock context: the single byte
    /// is its own discriminator, so two distinct ctx values key separately.
    impl CacheIdentity for u8 {
        fn cache_identity(&self) -> CtxIdentity {
            [*self].as_slice().into()
        }
    }

    /// The identity bytes can be AES `key||iv`; `Debug` must never print them,
    /// neither directly nor via `CacheKey`'s derived `Debug`.
    #[kithara::test(native)]
    fn debug_redacts_identity_bytes() {
        let key = [0xab_u8; 16];
        let iv = [0xcd_u8; 16];
        let bytes: Vec<u8> = key.iter().chain(iv.iter()).copied().collect();
        let identity = CtxIdentity::from(bytes.as_slice());

        let direct = format!("{identity:?}");
        assert_eq!(direct, "CtxIdentity(<32 bytes>)");

        let cache_key = CacheKey {
            key: ResourceKey::relative("root", "seg.m4s"),
            identity: None,
            ctx: Some(identity),
        };
        let via_key = format!("{cache_key:?}");
        assert!(via_key.contains("CtxIdentity(<32 bytes>)"), "{via_key}");
        assert!(
            !via_key.contains("171"),
            "leaked key byte 0xAB (171): {via_key}"
        );
        assert!(
            !via_key.contains("205"),
            "leaked iv byte 0xCD (205): {via_key}"
        );
    }

    #[derive(Clone, Debug)]
    struct ContextMemStore {
        inner: MemAssetStore<crate::test_pools::TestPools>,
    }

    impl Default for ContextMemStore {
        fn default() -> Self {
            Self {
                inner: MemAssetStore::new(CancelToken::never(), None, crate::test_pools::pools()),
            }
        }
    }

    impl Assets for ContextMemStore {
        type ActiveRes = BaseWriter;
        type Context = u8;
        type ReadyRes = BaseReader;

        fn acquire_resource_with_ctx(
            &self,
            key: &ResourceKey,
            identity: Option<&RequestIdentity>,
            _ctx: Option<Self::Context>,
        ) -> AssetsResult<AcquisitionResult<BaseWriter, BaseReader>> {
            self.inner.acquire_resource(key, identity)
        }

        fn open_resource_with_ctx(
            &self,
            key: &ResourceKey,
            identity: Option<&RequestIdentity>,
            _ctx: Option<Self::Context>,
        ) -> AssetsResult<BaseReader> {
            self.inner.open_resource(key, identity)
        }

        delegate::delegate! {
            to self.inner {
                fn capabilities(&self) -> Capabilities;
                fn delete_asset(&self, asset_root: &str) -> AssetsResult<()>;
                fn resource_state(&self, key: &ResourceKey) -> AssetsResult<AssetResourceState>;
                fn root_dir(&self) -> &Path;
            }
        }
    }

    fn make_cached(dir: &Path, capacity: NonZeroUsize) -> CachedAssets<DiskAssetStore> {
        let disk = Arc::new(DiskAssetStore::new(dir, CancelToken::never()));
        CachedAssets::new(disk, capacity, None, false)
    }

    /// A `CachePolicy` whose capacity and byte limit stay adjustable after
    /// construction, so a test can arm byte enforcement after seeding committed
    /// entries without trimming them during setup.
    #[derive(Clone)]
    struct MockCachePolicy {
        capacity: Arc<Mutex<NonZeroUsize>>,
        max_bytes: Arc<Mutex<Option<u64>>>,
    }

    impl MockCachePolicy {
        fn new(capacity: NonZeroUsize, max_bytes: Option<u64>) -> Self {
            Self {
                capacity: Arc::new(Mutex::new(capacity)),
                max_bytes: Arc::new(Mutex::new(max_bytes)),
            }
        }

        fn set_max_bytes(&self, max_bytes: Option<u64>) {
            *self.max_bytes.lock() = max_bytes;
        }
    }

    impl CachePolicy for MockCachePolicy {
        fn capacity(&self) -> NonZeroUsize {
            *self.capacity.lock()
        }

        fn max_bytes(&self) -> Option<u64> {
            *self.max_bytes.lock()
        }
    }

    #[kithara::test(timeout(Long))]
    fn cache_reads_capacity_from_its_policy_on_each_insert() {
        let dir = tempfile::tempdir().unwrap();
        let policy = MockCachePolicy::new(NonZeroUsize::new(3).unwrap(), None);
        let disk = Arc::new(DiskAssetStore::new(dir.path(), CancelToken::never()));
        let cached = CachedAssets::with_policy(disk, policy.clone(), None, false);
        for i in 0..3 {
            let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, format!("seg_{i}.m4s"));
            commit_writer(cached.acquire_resource(&key, None).unwrap(), b"data");
        }
        *policy.capacity.lock() = NonZeroUsize::new(1).unwrap();
        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "seg_3.m4s");
        commit_writer(cached.acquire_resource(&key, None).unwrap(), b"data");
        assert_eq!(cached.cache.lock().len(), 1);
    }

    #[kithara::test(timeout(Long))]
    fn evicts_at_custom_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let cap = NonZeroUsize::new(3).unwrap();
        let cached = make_cached(dir.path(), cap);

        let keys: Vec<ResourceKey> = (0..4)
            .map(|i| ResourceKey::relative(consts::TEST_ASSET_ROOT, format!("seg_{i}.m4s")))
            .collect();

        for key in &keys {
            commit_writer(cached.acquire_resource(key, None).unwrap(), b"data");
        }

        assert_eq!(cached.cache.lock().len(), 3);
    }

    fn record_invalidations() -> (
        mpsc::UnboundedReceiver<ResourceKey>,
        crate::store::OnInvalidatedFn,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let cb: crate::store::OnInvalidatedFn = Arc::new(move |key: &ResourceKey| {
            tx.send(key.clone()).ok();
        });
        (rx, cb)
    }

    fn drained(rx: &mut mpsc::UnboundedReceiver<ResourceKey>) -> Vec<ResourceKey> {
        let mut keys = Vec::new();
        while let Ok(key) = rx.try_recv() {
            keys.push(key);
        }
        keys
    }

    #[kithara::test(timeout(Long))]
    fn durable_displacement_does_not_invalidate() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Arc::new(DiskAssetStore::new(dir.path(), CancelToken::never()));
        let (mut invalidations, cb) = record_invalidations();
        let cached = CachedAssets::new(disk, NonZeroUsize::new(2).unwrap(), Some(cb), false);

        let keys: Vec<ResourceKey> = (0..3)
            .map(|i| ResourceKey::relative(consts::TEST_ASSET_ROOT, format!("seg_{i}.m4s")))
            .collect();
        for key in &keys {
            commit_writer(cached.acquire_resource(key, None).unwrap(), b"data");
        }

        // The oldest handle was displaced from the 2-slot in-memory LRU,
        // but its bytes survive on disk, so no invalidation must fire.
        assert_eq!(cached.cache.lock().len(), 2);
        let invalidated = drained(&mut invalidations);
        assert!(
            invalidated.is_empty(),
            "durable backend must treat LRU displacement as transparent, got {invalidated:?}"
        );
        assert!(
            matches!(
                cached.resource_state(&keys[0]).unwrap(),
                AssetResourceState::Committed { .. }
            ),
            "displaced resource must remain committed on disk"
        );
    }

    #[kithara::test(timeout(Long))]
    fn volatile_displacement_invalidates() {
        let mem = Arc::new(MemAssetStore::new(
            CancelToken::never(),
            None,
            crate::test_pools::pools(),
        ));
        let (mut invalidations, cb) = record_invalidations();
        let cached = CachedAssets::new(mem, NonZeroUsize::new(2).unwrap(), Some(cb), true);

        let keys: Vec<ResourceKey> = (0..3)
            .map(|i| ResourceKey::relative(consts::TEST_ASSET_ROOT, format!("seg_{i}.m4s")))
            .collect();
        for key in &keys {
            commit_writer(cached.acquire_resource(key, None).unwrap(), b"data");
        }

        // Ephemeral backing frees bytes when the last handle drops, so
        // displacement is real data loss and must invalidate the key.
        assert_eq!(cached.cache.lock().len(), 2);
        assert_eq!(
            drained(&mut invalidations),
            [keys[0].clone()],
            "ephemeral backend must invalidate the displaced key"
        );
    }

    #[kithara::test(timeout(Long))]
    fn an_unread_arrival_outlives_entries_read_before_it() {
        let mem = Arc::new(MemAssetStore::new(
            CancelToken::never(),
            None,
            crate::test_pools::pools(),
        ));
        let (mut invalidations, cb) = record_invalidations();
        let cached = CachedAssets::new(mem, NonZeroUsize::new(3).unwrap(), Some(cb), true);
        let keys: Vec<ResourceKey> = (0..5)
            .map(|i| ResourceKey::relative(consts::TEST_ASSET_ROOT, format!("seg_{i}.m4s")))
            .collect();
        let mut readers = Vec::new();
        for key in &keys[..3] {
            commit_writer(cached.acquire_resource(key, None).unwrap(), b"data");
            readers.push(cached.acquire_resource(key, None).unwrap());
        }

        commit_writer(cached.acquire_resource(&keys[3], None).unwrap(), b"data");
        commit_writer(cached.acquire_resource(&keys[4], None).unwrap(), b"data");

        // A prefetched segment the reader has not reached yet is the newest
        // data in an ephemeral store; displacing it ahead of segments already
        // played makes the next arrival evict it again, and the refetches
        // never let the reader catch up.
        assert_eq!(
            drained(&mut invalidations),
            [keys[0].clone(), keys[1].clone()],
            "the least recently used entries must go first"
        );
        drop(readers);
    }

    #[kithara::test(timeout(Long))]
    fn byte_limit_is_enforced_when_retained_resource_is_released() {
        let mem = Arc::new(MemAssetStore::new(
            CancelToken::never(),
            None,
            crate::test_pools::pools(),
        ));
        let (mut invalidations, cb) = record_invalidations();
        let cached = CachedAssets::with_max_bytes(
            mem,
            NonZeroUsize::new(5).unwrap(),
            Some(cb),
            true,
            Some(3),
        );
        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "retained.mp3");
        let writer = pending(cached.acquire_resource(&key, None).unwrap()).retain();
        writer.write_at(0, b"data").unwrap();

        let reader = writer.commit(Some(4)).unwrap();
        assert_eq!(cached.cache.lock().len(), 1);
        assert!(drained(&mut invalidations).is_empty());

        let reader = reader.release();
        assert!(cached.cache.lock().is_empty());
        assert_eq!(drained(&mut invalidations), [key]);
        drop(reader);
    }

    #[kithara::test(timeout(Long))]
    fn pinned_resources_survive_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let cap = NonZeroUsize::new(3).unwrap();
        let cached = make_cached(dir.path(), cap);

        let keys: Vec<ResourceKey> = (0..5)
            .map(|i| ResourceKey::relative(consts::TEST_ASSET_ROOT, format!("seg_{i}.m4s")))
            .collect();

        let first = pending(cached.acquire_resource(&keys[0], None).unwrap()).retain();
        first.write_at(0, b"data").unwrap();
        first.commit(Some(4)).unwrap();

        for key in &keys[1..] {
            commit_writer(cached.acquire_resource(key, None).unwrap(), b"data");
        }

        assert_eq!(cached.cache.lock().len(), 4);
        assert!(
            matches!(
                cached.resource_state(&keys[0]),
                Ok(AssetResourceState::Committed { .. })
            ),
            "pinned resource must survive"
        );
    }

    #[kithara::test(timeout(Long))]
    fn release_unpins_and_allows_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let cap = NonZeroUsize::new(3).unwrap();
        let cached = make_cached(dir.path(), cap);

        let keys: Vec<ResourceKey> = (0..5)
            .map(|i| ResourceKey::relative(consts::TEST_ASSET_ROOT, format!("seg_{i}.m4s")))
            .collect();

        let first = pending(cached.acquire_resource(&keys[0], None).unwrap()).retain();
        first.write_at(0, b"data").unwrap();
        let first = first.commit(Some(4)).unwrap();

        for key in &keys[1..4] {
            commit_writer(cached.acquire_resource(key, None).unwrap(), b"data");
        }
        assert_eq!(cached.cache.lock().len(), 4, "3 normal + 1 pinned");

        first.release();

        commit_writer(cached.acquire_resource(&keys[4], None).unwrap(), b"data");

        assert_eq!(
            cached.cache.lock().len(),
            3,
            "released resource must be evicted, cache back to capacity"
        );
    }

    #[kithara::test(timeout(Long))]
    fn cache_hit_returns_same_resource() {
        let dir = tempfile::tempdir().unwrap();
        let cap = NonZeroUsize::new(5).unwrap();
        let cached = make_cached(dir.path(), cap);
        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "audio.mp3");

        let writer = pending(cached.acquire_resource(&key, None).unwrap());
        let AcquisitionResult::Joined(joined) = cached.acquire_resource(&key, None).unwrap() else {
            panic!("a second acquire must join the live writer");
        };

        assert_eq!(writer.reader().path(), joined.path());
    }

    /// Counts disk opens and acquires so a test can see a cache hit skip the store.
    #[derive(Clone, Debug)]
    struct CountingDiskStore {
        inner: DiskAssetStore,
        opens: Arc<AtomicUsize>,
        acquires: Arc<AtomicUsize>,
    }

    impl Assets for CountingDiskStore {
        type ActiveRes = BaseWriter;
        type Context = ();
        type ReadyRes = BaseReader;

        fn acquire_resource_with_ctx(
            &self,
            key: &ResourceKey,
            identity: Option<&RequestIdentity>,
            ctx: Option<Self::Context>,
        ) -> AssetsResult<AcquisitionResult<BaseWriter, BaseReader>> {
            self.acquires.fetch_add(1, Ordering::Relaxed);
            self.inner.acquire_resource_with_ctx(key, identity, ctx)
        }

        fn open_resource_with_ctx(
            &self,
            key: &ResourceKey,
            identity: Option<&RequestIdentity>,
            ctx: Option<Self::Context>,
        ) -> AssetsResult<BaseReader> {
            self.opens.fetch_add(1, Ordering::Relaxed);
            self.inner.open_resource_with_ctx(key, identity, ctx)
        }

        delegate::delegate! {
            to self.inner {
                fn capabilities(&self) -> Capabilities;
                fn delete_asset(&self, asset_root: &str) -> AssetsResult<()>;
                fn resource_state(&self, key: &ResourceKey) -> AssetsResult<AssetResourceState>;
                fn root_dir(&self) -> &Path;
            }
        }
    }

    #[kithara::test(timeout(Long))]
    fn an_open_over_an_abandoned_generation_is_cached() {
        let dir = tempfile::tempdir().unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let counting = CountingDiskStore {
            inner: DiskAssetStore::new(dir.path(), CancelToken::never()),
            opens: Arc::clone(&opens),
            acquires: Arc::new(AtomicUsize::new(0)),
        };
        let cached = CachedAssets::new(
            Arc::new(counting),
            NonZeroUsize::new(4).unwrap(),
            None,
            false,
        );
        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "seg.m4s");

        // Committing through the cache replaces the abandoned slot, so abandon
        // the generation the cache still holds. The file stays on disk and the
        // cached reader is no longer a committed generation.
        let writer = pending(cached.acquire_resource(&key, None).unwrap());
        writer
            .write_at(0, b"data")
            .expect("invariant: pending test writer accepts payload bytes");
        let reader = writer
            .commit(Some(4))
            .expect("invariant: pending test writer commits its complete payload");
        reader.reactivate().unwrap().abandon();

        let opens_before = opens.load(Ordering::Relaxed);
        let reader = cached.open_resource(&key, None).unwrap();
        drop(cached.open_resource(&key, None).unwrap());
        drop(cached.open_resource(&key, None).unwrap());
        assert_eq!(
            opens.load(Ordering::Relaxed) - opens_before,
            1,
            "an open over an abandoned generation must be cached, not re-open the segment each time"
        );

        let mut buf = [0u8; 4];
        assert_eq!(reader.read_at(0, &mut buf).unwrap(), 4);
        assert_eq!(&buf, b"data");
    }

    /// Acquires the key the moment it is woken and records what the store
    /// handed out then.
    struct AcquireOnWake {
        cached: CachedAssets<DiskAssetStore>,
        key: ResourceKey,
        seen: Mutex<Option<&'static str>>,
    }

    impl std::task::Wake for AcquireOnWake {
        fn wake(self: Arc<Self>) {
            let seen = match self
                .cached
                .acquire_resource(&self.key, None)
                .expect("invariant: wake callback can acquire the test resource")
            {
                AcquisitionResult::Pending(_) => "a fresh writer",
                AcquisitionResult::Ready(_) => "the stored resource",
                AcquisitionResult::Joined(_) => "the generation that ended",
            };
            *self.seen.lock() = Some(seen);
        }
    }

    /// A reader that joined a writer is woken only once that writer is gone:
    /// an acquire made the moment it wakes gets the stored resource after a
    /// commit and a fresh writer after a failure, never the generation that
    /// ended.
    #[kithara::test(timeout(Long))]
    #[case::committed(true)]
    #[case::failed(false)]
    fn a_joined_reader_wakes_only_after_its_writer_lets_go(#[case] commits: bool) {
        use std::{
            future::Future,
            pin::pin,
            task::{Context, Waker},
        };

        let dir = tempfile::tempdir().unwrap();
        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "doc.bin");
        let woken = Arc::new(AcquireOnWake {
            cached: make_cached(dir.path(), NonZeroUsize::new(5).unwrap()),
            key: key.clone(),
            seen: Mutex::new(None),
        });
        let writer = pending(woken.cached.acquire_resource(&key, None).unwrap());
        let AcquisitionResult::Joined(joined) = woken.cached.acquire_resource(&key, None).unwrap()
        else {
            panic!("a second acquire must join the live writer");
        };
        let waker = Waker::from(Arc::clone(&woken));
        let mut cx = Context::from_waker(&waker);
        let mut released = pin!(joined.writer_released());
        assert!(
            released.as_mut().poll(&mut cx).is_pending(),
            "the writer still holds the resource"
        );

        if commits {
            writer.write_at(0, b"data").unwrap();
            drop(writer.commit(Some(4)).unwrap());
        } else {
            writer.fail("the download ended".to_owned());
        }

        let expected = if commits {
            "the stored resource"
        } else {
            "a fresh writer"
        };
        assert_eq!(*woken.seen.lock(), Some(expected));
        assert!(released.as_mut().poll(&mut cx).is_ready());
    }

    #[kithara::test(timeout(Long))]
    fn concurrent_opens_do_not_block_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let cap = NonZeroUsize::new(5).unwrap();
        let cached = make_cached(dir.path(), cap);
        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "audio.mp3");

        commit_writer(cached.acquire_resource(&key, None).unwrap(), b"hello");

        let read_res = cached.open_resource(&key, None).unwrap();
        let mut buf = [0u8; 5];
        read_res.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello");
    }

    #[kithara::test(timeout(Long))]
    fn delete_asset_clears_resource_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cap = NonZeroUsize::new(5).unwrap();
        let cached = make_cached(dir.path(), cap);

        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "delete_me.mp3");
        let _res = pending(cached.acquire_resource(&key, None).unwrap());

        assert!(!cached.cache.lock().is_empty());

        cached.delete_asset(consts::TEST_ASSET_ROOT).unwrap();

        assert_eq!(cached.cache.lock().len(), 0);
    }

    #[kithara::test(timeout(Long))]
    fn remove_resource_clears_from_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cap = NonZeroUsize::new(5).unwrap();
        let cached = make_cached(dir.path(), cap);

        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "remove_me.mp3");
        commit_writer(cached.acquire_resource(&key, None).unwrap(), b"data");

        assert!(matches!(
            cached.resource_state(&key),
            Ok(AssetResourceState::Committed { .. })
        ));

        cached.remove_resource(&key).unwrap();

        let state = cached.resource_state(&key).unwrap();
        assert_eq!(state, AssetResourceState::Missing);
    }

    #[kithara::test(timeout(Long))]
    fn open_resource_returns_committed_entry() {
        let dir = tempfile::tempdir().unwrap();
        let cap = NonZeroUsize::new(3).unwrap();
        let cached = make_cached(dir.path(), cap);
        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "committed.m4s");

        commit_writer(cached.acquire_resource(&key, None).unwrap(), b"hello");

        let opened = cached.open_resource(&key, None).unwrap();
        let mut buf = [0u8; 5];
        opened.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello");
    }

    #[kithara::test(timeout(Long))]
    fn context_aware_caching_separates_keys() {
        let store = ContextMemStore::default();
        let cached = CachedAssets::new(Arc::new(store), NonZeroUsize::new(5).unwrap(), None, true);
        let key = ResourceKey::relative("ctx_test", "seg.m4s");

        commit_writer(
            cached
                .acquire_resource_with_ctx(&key, None, Some(1))
                .unwrap(),
            b"aaa",
        );
        commit_writer(
            cached
                .acquire_resource_with_ctx(&key, None, Some(2))
                .unwrap(),
            b"bbb",
        );

        let check1 = cached.open_resource_with_ctx(&key, None, Some(1)).unwrap();
        let check2 = cached.open_resource_with_ctx(&key, None, Some(2)).unwrap();
        let mut b1 = [0u8; 3];
        let mut b2 = [0u8; 3];
        check1.read_at(0, &mut b1).unwrap();
        check2.read_at(0, &mut b2).unwrap();
        assert_eq!(&b1, b"aaa");
        assert_eq!(&b2, b"bbb");
    }

    #[kithara::test(timeout(Long))]
    fn disk_lru_keeps_committed_data_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let cap = NonZeroUsize::new(2).unwrap();
        let cached = make_cached(dir.path(), cap);

        let key_a = ResourceKey::relative(consts::TEST_ASSET_ROOT, "a.m4s");
        commit_writer(cached.acquire_resource(&key_a, None).unwrap(), b"aaaa");

        let key_b = ResourceKey::relative(consts::TEST_ASSET_ROOT, "b.m4s");
        commit_writer(cached.acquire_resource(&key_b, None).unwrap(), b"bbbb");

        let key_c = ResourceKey::relative(consts::TEST_ASSET_ROOT, "c.m4s");
        commit_writer(cached.acquire_resource(&key_c, None).unwrap(), b"cccc");

        let a_path = dir.path().join(consts::TEST_ASSET_ROOT).join("a.m4s");
        assert!(a_path.exists(), "committed data must remain on disk");
        assert_eq!(fs::read(&a_path).unwrap(), b"aaaa");
    }

    #[kithara::test(timeout(Long))]
    fn open_resource_with_none_context_finds_committed() {
        let store = ContextMemStore::default();
        let cached = CachedAssets::new(Arc::new(store), NonZeroUsize::new(5).unwrap(), None, true);
        let key = ResourceKey::relative("ctx_test2", "seg.m4s");

        commit_writer(
            cached
                .acquire_resource_with_ctx(&key, None, Some(42))
                .unwrap(),
            b"data",
        );

        let found = cached.open_resource(&key, None).unwrap();
        let mut buf = [0u8; 4];
        found.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"data");
    }

    #[kithara::test(timeout(Long))]
    fn concurrent_acquire_returns_same_resource() {
        let dir = tempfile::tempdir().unwrap();
        let cap = NonZeroUsize::new(5).unwrap();
        let cached = Arc::new(make_cached(dir.path(), cap));

        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "concurrent.m4s");
        let key2 = key.clone();
        let cached2 = Arc::clone(&cached);

        let h = thread::spawn(move || {
            let _res = cached2.acquire_resource(&key2, None).unwrap();
        });

        let _res = cached.acquire_resource(&key, None).unwrap();
        h.join().unwrap();

        assert_eq!(cached.cache.lock().len(), 1);
    }

    type ObservedInvalidation = (ResourceKey, Vec<ResourceKey>);
    type ObservedInvalidations = Arc<Mutex<Vec<ObservedInvalidation>>>;

    /// A cache whose invalidation callback queries the owner reentrantly: for
    /// every notified key it records the key together with the set of keys the
    /// cache held at that moment. Locking the cache from the callback proves
    /// the guard was dropped before completion ran; a held guard would
    /// deadlock and trip the test timeout.
    fn observing_cached<A>(
        inner: Arc<A>,
        capacity: NonZeroUsize,
        max_bytes: Option<u64>,
    ) -> (Arc<CachedAssets<A>>, ObservedInvalidations)
    where
        A: Assets,
    {
        let log: ObservedInvalidations = Arc::new(Mutex::new(Vec::new()));
        let cached: Arc<CachedAssets<A>> =
            Arc::new_cyclic(|weak: &std::sync::Weak<CachedAssets<A>>| {
                let weak = weak.clone();
                let log = Arc::clone(&log);
                let cb: crate::store::OnInvalidatedFn = Arc::new(move |key: &ResourceKey| {
                    let owner = weak
                        .upgrade()
                        .expect("the cache owner is alive while its callback runs");
                    let present = {
                        let cache = owner.cache.lock();
                        cache.iter().map(|(k, _)| k.key.clone()).collect()
                    };
                    log.lock().push((key.clone(), present));
                });
                CachedAssets::with_max_bytes(inner, capacity, Some(cb), true, max_bytes)
            });
        (cached, log)
    }

    #[kithara::test(timeout(Long))]
    fn acquire_insertion_completes_after_publishing_without_a_held_guard() {
        let mem = Arc::new(MemAssetStore::new(
            CancelToken::never(),
            None,
            crate::test_pools::pools(),
        ));
        let (cached, log) = observing_cached(mem, NonZeroUsize::new(1).unwrap(), None);

        let key0 = ResourceKey::relative(consts::TEST_ASSET_ROOT, "seg_0.m4s");
        let key1 = ResourceKey::relative(consts::TEST_ASSET_ROOT, "seg_1.m4s");
        commit_writer(cached.acquire_resource(&key0, None).unwrap(), b"data");
        commit_writer(cached.acquire_resource(&key1, None).unwrap(), b"data");

        let observed = log.lock().clone();
        assert_eq!(observed.len(), 1, "only the displaced key0 is notified");
        let (displaced, present) = &observed[0];
        assert_eq!(displaced, &key0);
        assert!(
            present.contains(&key1),
            "the published entry must be visible to the callback, saw {present:?}"
        );
        assert!(
            !present.contains(&key0),
            "the displaced entry must already be gone, saw {present:?}"
        );
    }

    #[kithara::test(timeout(Long))]
    fn open_insertion_notifies_displacement_before_capacity_enforcement() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Arc::new(DiskAssetStore::new(dir.path(), CancelToken::never()));
        let keys: Vec<ResourceKey> = (0..3)
            .map(|i| ResourceKey::relative(consts::TEST_ASSET_ROOT, format!("seg_{i}.m4s")))
            .collect();

        // Seed committed files on disk, then wrap the store in a 2-slot,
        // 2-byte cache.
        for (key, data) in [
            (&keys[0], &b"a"[..]),
            (&keys[1], &b"b"[..]),
            (&keys[2], &b"cc"[..]),
        ] {
            commit_writer(disk.acquire_resource(key, None).unwrap(), data);
        }

        let (cached, log) = observing_cached(disk, NonZeroUsize::new(2).unwrap(), Some(2));

        cached.open_resource(&keys[0], None).unwrap();
        cached.open_resource(&keys[1], None).unwrap();

        // Opening the 2-byte key2 first displaces key0 from the LRU and then
        // pushes retained bytes past the limit, so enforcement trims key1.
        cached.open_resource(&keys[2], None).unwrap();

        let observed = log.lock().clone();
        let notified: Vec<ResourceKey> = observed.iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(
            notified,
            [keys[0].clone(), keys[1].clone()],
            "the LRU displacement notification must precede the capacity-policy invalidation"
        );
        for (_, present) in &observed {
            assert!(
                present.contains(&keys[2]),
                "the opened entry must be visible to every completion callback, saw {present:?}"
            );
        }
    }

    #[kithara::test(timeout(Long))]
    fn hit_and_join_do_not_complete() {
        let mem = Arc::new(MemAssetStore::new(
            CancelToken::never(),
            None,
            crate::test_pools::pools(),
        ));
        let (mut invalidations, cb) = record_invalidations();
        // Start unbounded so setup commits do not trim, but keep enforcement
        // armed (a `Some` limit is required at construction); lower it below
        // the retained bytes before exercising the join and hit paths.
        let policy = MockCachePolicy::new(NonZeroUsize::new(3).unwrap(), Some(u64::MAX));
        let cached = CachedAssets::with_policy(mem, policy.clone(), Some(cb), true);

        let seeded = ResourceKey::relative(consts::TEST_ASSET_ROOT, "seeded.m4s");
        commit_writer(cached.acquire_resource(&seeded, None).unwrap(), b"data");

        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "audio.mp3");

        // Arm byte enforcement below the retained 4 bytes before joining so an
        // accidental completion or enforcement on the join path trims and invalidates.
        let writer = pending(cached.acquire_resource(&key, None).unwrap());
        policy.set_max_bytes(Some(2));

        // A live writer is joined, not re-inserted.
        let AcquisitionResult::Joined(_) = cached.acquire_resource(&key, None).unwrap() else {
            panic!("a second acquire must join the live writer");
        };
        assert!(
            drained(&mut invalidations).is_empty(),
            "join must not invalidate"
        );
        assert!(
            cached.cache.lock().iter().any(|(k, _)| k.key == seeded),
            "join must not trim retained entries"
        );

        // A committed entry is a cache hit, not an insertion.
        policy.set_max_bytes(Some(u64::MAX));
        writer.write_at(0, b"data").unwrap();
        drop(writer.commit(Some(4)).unwrap());

        // Arm byte enforcement below the retained bytes so any accidental
        // completion or enforcement on the hit path trims and invalidates.
        policy.set_max_bytes(Some(2));

        let AcquisitionResult::Ready(_) = cached.acquire_resource(&key, None).unwrap() else {
            panic!("an acquire of a committed entry must be a ready hit");
        };
        assert!(
            drained(&mut invalidations).is_empty(),
            "hit must not invalidate"
        );
        assert!(
            cached.cache.lock().iter().any(|(k, _)| k.key == seeded),
            "hit must not trim retained entries"
        );
    }

    #[kithara::test(timeout(Long))]
    fn absolute_key_bypasses_cache_without_completing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("song.mp3");
        fs::write(&path, b"hello").unwrap();

        let mem = Arc::new(MemAssetStore::new(
            CancelToken::never(),
            None,
            crate::test_pools::pools(),
        ));
        let (mut invalidations, cb) = record_invalidations();
        // Start unbounded so the seed commit does not trim, but keep
        // enforcement armed (a `Some` limit is required at construction).
        let policy = MockCachePolicy::new(NonZeroUsize::new(1).unwrap(), Some(u64::MAX));
        let cached = CachedAssets::with_policy(mem, policy.clone(), Some(cb), true);

        // Seed a committed entry so an accidental cache insertion (or its
        // enforcement) must displace or trim it and fire an invalidation.
        let seeded = ResourceKey::relative(consts::TEST_ASSET_ROOT, "seeded.m4s");
        commit_writer(cached.acquire_resource(&seeded, None).unwrap(), b"data");

        // Arm byte enforcement below the retained 4 bytes.
        policy.set_max_bytes(Some(2));

        let key = ResourceKey::absolute(&path).unwrap();
        let opened = cached.open_resource(&key, None).unwrap();
        let mut buf = [0u8; 5];
        opened.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        assert!(
            drained(&mut invalidations).is_empty(),
            "absolute open must not invalidate"
        );
        let cached_keys: Vec<ResourceKey> = cached
            .cache
            .lock()
            .iter()
            .map(|(k, _)| k.key.clone())
            .collect();
        assert_eq!(
            cached_keys,
            [seeded],
            "absolute open must not touch the cache"
        );
    }

    #[kithara::test(timeout(Long))]
    fn dead_entry_open_replaces_in_place_without_completing() {
        let dir = tempfile::tempdir().unwrap();
        let disk = Arc::new(DiskAssetStore::new(dir.path(), CancelToken::never()));
        let (mut invalidations, cb) = record_invalidations();
        let policy = MockCachePolicy::new(NonZeroUsize::new(3).unwrap(), Some(u64::MAX));
        let cached = CachedAssets::with_policy(Arc::clone(&disk), policy.clone(), Some(cb), true);

        let seeded = ResourceKey::relative(consts::TEST_ASSET_ROOT, "seeded.m4s");
        commit_writer(cached.acquire_resource(&seeded, None).unwrap(), b"data");

        let key = ResourceKey::relative(consts::TEST_ASSET_ROOT, "dead.m4s");

        // A failed writer leaves a dead cache entry.
        let writer = pending(cached.acquire_resource(&key, None).unwrap());
        writer.fail("the download ended".to_owned());

        // Commit the resource on disk behind the cache's back, then lower
        // the byte limit below the retained 4 bytes before reopening: the
        // dead entry must not be served, and replacing it in place must not
        // run the insertion completion that trims and invalidates.
        commit_writer(disk.acquire_resource(&key, None).unwrap(), b"data");
        policy.set_max_bytes(Some(2));

        let opened = cached.open_resource(&key, None).unwrap();
        let mut buf = [0u8; 4];
        opened.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"data");
        assert!(
            drained(&mut invalidations).is_empty(),
            "replacing a dead entry in place must not invalidate"
        );
        assert!(
            cached.cache.lock().iter().any(|(k, _)| k.key == seeded),
            "replacing a dead entry in place must not trim retained entries"
        );
        let cache_key = CacheKey {
            key: key.clone(),
            identity: None,
            ctx: None,
        };
        assert!(
            cached
                .cache
                .lock()
                .peek(&cache_key)
                .is_some_and(CacheEntry::is_committed),
            "the reopened resource must take the dead entry's slot"
        );
    }
}
