#![forbid(unsafe_code)]
#![cfg(not(target_arch = "wasm32"))]

use std::{
    fs,
    io::{self, Error as IoError, ErrorKind},
    path::{Path, PathBuf},
};

use kithara_bufpool::HasPool;
use kithara_platform::{CancelToken, sync::Arc, tokio::sync::watch};
use kithara_storage::{
    AtomicChunked, AvailabilityObserver, MmapDriver, MmapOptions, MmapResource, OpenIntent,
    OpenMode, Resource, ResourceRead, ResourceStatus, StorageError, StorageResource,
};

use super::AssetDeleter;
use crate::{
    consts,
    decorator::{Assets, Capabilities},
    error::{AssetsError, AssetsResult},
    index::{AvailabilityIndex, OfflinePinIndex},
    layout::{ResourceKey, ResourceKeyKind},
    resource::{
        AcquisitionResult, AssetResourceState, BaseReader, BaseWriter, RequestIdentity,
        WriteAdmission,
    },
    store::AssetStoreConfig,
};

trait DiskPolicy: Send + Sync {
    fn segment_reservation(&self) -> u64;

    fn offline_quota_bytes(&self) -> Option<u64> {
        None
    }
}

impl DiskPolicy for u64 {
    fn segment_reservation(&self) -> u64 {
        *self
    }
}

impl<S> DiskPolicy for AssetStoreConfig<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn segment_reservation(&self) -> u64 {
        self.segment_reservation
            .unwrap_or(consts::DEFAULT_SEGMENT_RESERVATION)
    }

    fn offline_quota_bytes(&self) -> Option<u64> {
        self.offline_quota_bytes
    }
}

/// Concrete on-disk [`Assets`] implementation.
///
/// One `DiskAssetStore` services every asset under its `root_dir`;
/// `asset_root` is a per-call parameter.
#[derive(Clone, derive_more::Debug)]
pub struct DiskAssetStore {
    /// Single canonical removal channel. Synchronises FS deletion with
    /// the [`AvailabilityIndex`]. See [`AssetDeleter`] for the contract.
    deleter: Arc<dyn AssetDeleter>,
    availability: AvailabilityIndex,
    offline: OfflinePinIndex,
    cancel: CancelToken,
    root_dir: PathBuf,
    /// Bytes a fresh segment's temp file reserves on open. Small chunks
    /// trigger costly re-maps whenever writes outgrow the mapping. Reserving
    /// one typical segment avoids those re-maps. Larger segments still grow,
    /// and commit trims excess back to `final_len`, costing only sparse extent.
    #[debug(skip)]
    policy: Arc<dyn DiskPolicy>,
    /// Declared last so release waiters wake after checkpointing and field teardown.
    #[debug(skip)]
    released: watch::Sender<()>,
}

impl Drop for DiskAssetStore {
    fn drop(&mut self) {
        if let Err(error) = self.checkpoint() {
            tracing::warn!(%error, "DiskAssetStore: final checkpoint failed");
        }
    }
}

/// Disk-backed [`AssetDeleter`].
///
/// Owns clones of every shared in-memory + disk-backed index handle
/// (`availability`, `pins`, `lru`) plus `root_dir`. `asset_root` is **not**
/// stored here. Every method takes it so one deleter handles teardown,
/// removal, and foreign-asset LRU eviction.
///
/// Contract: every method synchronises the FS-side change (or absence
/// thereof) with **all** indexes that reflect on-disk state - see
/// [`AssetDeleter`] for normative wording.
#[derive(Debug)]
pub(crate) struct DiskAssetDeleter {
    availability: AvailabilityIndex,
    lru: crate::index::LruIndex,
    offline: OfflinePinIndex,
    root_dir: PathBuf,
    pins: crate::index::PinsIndex,
}

impl DiskAssetDeleter {
    pub(crate) fn new(
        root_dir: PathBuf,
        availability: AvailabilityIndex,
        pins: crate::index::PinsIndex,
        lru: crate::index::LruIndex,
    ) -> Self {
        Self::with_offline(
            root_dir,
            availability,
            pins,
            lru,
            OfflinePinIndex::ephemeral(),
        )
    }

    pub(crate) fn with_offline(
        root_dir: PathBuf,
        availability: AvailabilityIndex,
        pins: crate::index::PinsIndex,
        lru: crate::index::LruIndex,
        offline: OfflinePinIndex,
    ) -> Self {
        Self {
            availability,
            lru,
            offline,
            root_dir,
            pins,
        }
    }
}

impl AssetDeleter for DiskAssetDeleter {
    fn delete_asset(&self, asset_root: &str) -> AssetsResult<()> {
        self.offline.with_deletion_permit(asset_root, || {
            delete_asset_dir(&self.root_dir, asset_root).map_err(AssetsError::from)?;
            super::cleanup::clear_asset_indexes(
                &self.availability,
                &self.pins,
                &self.lru,
                asset_root,
            )
        })
    }

    fn remove_resource(&self, key: &ResourceKey) -> AssetsResult<()> {
        if key.is_absolute() {
            return Err(AssetsError::InvalidKey);
        }
        let path = match key.kind() {
            ResourceKeyKind::Relative {
                asset_root,
                rel_path,
            } => {
                let safe_root = sanitize_rel(asset_root).map_err(|()| AssetsError::InvalidKey)?;
                let safe_rel = sanitize_rel(rel_path).map_err(|()| AssetsError::InvalidKey)?;
                self.root_dir.join(safe_root).join(safe_rel)
            }
            ResourceKeyKind::Absolute(_) => return Err(AssetsError::InvalidKey),
        };
        self.offline.with_resource_removal(key, || {
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::error!(operation = "remove-resource", path = %path.display(), error = ?error, "asset resource I/O failed");
                    return Err(error.into());
                }
            }
            self.availability.remove(key);
            Ok(())
        })
    }
}

#[bon::bon]
impl DiskAssetStore {
    /// Create a store rooted at `root_dir` with its own unshared
    /// [`AvailabilityIndex`]. Convenient for tests; production
    /// construction (through `AssetStore::builder(pools).build()`) uses
    /// [`DiskAssetStore::with_availability_and_deleter`].
    pub fn new<P: Into<PathBuf>>(root_dir: P, cancel: CancelToken) -> Self {
        let root_dir = root_dir.into();
        let availability = AvailabilityIndex::new();
        let pins = crate::index::PinsIndex::ephemeral();
        let lru = crate::index::LruIndex::ephemeral();
        let deleter: Arc<dyn AssetDeleter> = Arc::new(DiskAssetDeleter::new(
            root_dir.clone(),
            availability.clone(),
            pins,
            lru,
        ));
        Self::with_availability_and_deleter()
            .root_dir(root_dir)
            .cancel(cancel)
            .availability(availability)
            .deleter(deleter)
            .call()
    }

    /// Persist the current [`AvailabilityIndex`] snapshot to
    /// `_index/availability.bin`. If a shared [`crate::index::FlushHub`] is
    /// attached, it drains every dirty source (pins, lru, availability) with
    /// independent serialization. Otherwise it writes inline.
    ///
    /// # Errors
    ///
    /// Returns `AssetsError` if the index resource cannot be opened
    /// or the atomic write fails.
    pub(crate) fn checkpoint(&self) -> AssetsResult<()> {
        self.availability.flush()
    }

    fn from_policy<P: Into<PathBuf>>(
        root_dir: P,
        cancel: CancelToken,
        availability: AvailabilityIndex,
        deleter: Arc<dyn AssetDeleter>,
        policy: Arc<dyn DiskPolicy>,
        offline: OfflinePinIndex,
    ) -> Self {
        Self {
            cancel,
            availability,
            deleter,
            policy,
            offline,
            root_dir: root_dir.into(),
            released: watch::channel(()).0,
        }
    }

    /// Whether `key`'s bytes are known durable. Existence alone is not enough
    /// because `rename` makes the file visible before disk flush. An
    /// unconfirmed file can show the right length over unwritten blocks. The
    /// availability manifest is written after that barrier and is the authority.
    fn is_confirmed(&self, key: &ResourceKey, path: &Path) -> bool {
        self.availability.final_len(key).is_some_and(|len| {
            path.symlink_metadata()
                .is_ok_and(|meta| meta.is_file() && meta.len() == len)
        })
    }

    fn open_absolute_resource(&self, key: &ResourceKey) -> AssetsResult<Option<BaseReader>> {
        let Some(path) = key.as_absolute_path() else {
            return Ok(None);
        };
        Ok(Some(BaseReader::open_read_only_file(path, &self.cancel)?))
    }

    /// Open a fresh segment as an `AtomicChunked<MmapResource>`. The inner mmap
    /// binds to `<path>.tmp`. On `commit()`, it renames to `path` and defers
    /// durability flush to manifest flush. The availability observer stays on
    /// the inner mmap so `record_write` / `record_commit` fire as bytes arrive.
    fn open_atomic_chunked_resource(
        &self,
        key: &ResourceKey,
        path: PathBuf,
    ) -> AssetsResult<AtomicChunked<MmapDriver>> {
        let observer = self.segment_observer(key, path.clone());
        let cancel = self.cancel.clone();
        let reservation = self.policy.segment_reservation();
        let chunked = AtomicChunked::open_deferred(path, move |target, intent| {
            let mode = match &intent {
                OpenIntent::Fresh(_) => OpenMode::ReadWrite,
                OpenIntent::Reopen => OpenMode::ReadOnly,
            };
            {
                let cancel = cancel.clone();
                let opts = MmapOptions::for_path(target.to_path_buf())
                    .mode(mode)
                    .maybe_initial_len(
                        (matches!(&intent, OpenIntent::Fresh(_))).then_some(reservation),
                    )
                    .build();
                let observer = Some(Arc::clone(&observer) as Arc<dyn AvailabilityObserver>);
                match intent {
                    OpenIntent::Fresh(lease) => {
                        Resource::open_with_lease(cancel, opts, lease, observer)
                    }
                    OpenIntent::Reopen => Resource::open_with_observer(cancel, opts, observer),
                }
            }
        })?;
        Ok(chunked)
    }

    fn open_storage_resource(
        &self,
        key: &ResourceKey,
        path: PathBuf,
        mode: OpenMode,
    ) -> AssetsResult<MmapResource> {
        let observer = self.segment_observer(key, path.clone());
        let resource = Resource::open_with_observer(
            self.cancel.clone(),
            MmapOptions::for_path(path).mode(mode).build(),
            Some(observer),
        )?;
        if let ResourceStatus::Committed {
            final_len: Some(len),
        } = resource.status()
        {
            self.availability.record_commit(key, len);
        }
        Ok(resource)
    }

    /// Disconnects after the last backend owner finishes its final checkpoint.
    pub(crate) fn released(&self) -> watch::Receiver<()> {
        self.released.subscribe()
    }

    fn resource_path(&self, key: &ResourceKey) -> AssetsResult<PathBuf> {
        match key.kind() {
            ResourceKeyKind::Relative {
                asset_root,
                rel_path,
            } => {
                let asset_root_safe =
                    sanitize_rel(asset_root).map_err(|()| AssetsError::InvalidKey)?;
                let rel = sanitize_rel(rel_path).map_err(|()| AssetsError::InvalidKey)?;
                Ok(self.root_dir.join(asset_root_safe).join(rel))
            }
            ResourceKeyKind::Absolute(path) => Ok(path.clone()),
        }
    }

    #[must_use]
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Observer for a disk payload: its commit hands the file to the manifest's
    /// durability barrier instead of paying one inline.
    fn segment_observer(&self, key: &ResourceKey, path: PathBuf) -> Arc<dyn AvailabilityObserver> {
        crate::index::ScopedAvailabilityObserver::for_file(
            key.clone(),
            self.availability.clone(),
            path,
        )
    }

    /// Share aggregate availability and the canonical deleter with the owning store and evictor.
    /// Resource observers update this same availability handle; enable its persistence before
    /// construction to retain it on disk. Segment reservation defaults to one mebibyte.
    #[builder]
    pub(crate) fn with_availability_and_deleter<P: Into<PathBuf>>(
        root_dir: P,
        cancel: CancelToken,
        availability: AvailabilityIndex,
        deleter: Arc<dyn AssetDeleter>,
        #[builder(default = consts::DEFAULT_SEGMENT_RESERVATION)] segment_reservation: u64,
    ) -> Self {
        Self::from_policy(
            root_dir,
            cancel,
            availability,
            deleter,
            Arc::new(segment_reservation),
            OfflinePinIndex::ephemeral(),
        )
    }

    pub(crate) fn with_config<S>(
        root_dir: PathBuf,
        cancel: CancelToken,
        availability: AvailabilityIndex,
        deleter: Arc<dyn AssetDeleter>,
        config: Arc<AssetStoreConfig<S>>,
        offline: OfflinePinIndex,
    ) -> Self
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        Self::from_policy(root_dir, cancel, availability, deleter, config, offline)
    }

    fn write_admission(&self, key: &ResourceKey) -> WriteAdmission {
        WriteAdmission::new(
            self.offline.clone(),
            self.availability.clone(),
            key.clone(),
            self.policy.offline_quota_bytes(),
        )
    }
}

impl Assets for DiskAssetStore {
    type ActiveRes = BaseWriter;
    type Context = ();
    type ReadyRes = BaseReader;

    /// Unconfirmed leftovers look like torn writes, so they are refetched. The
    /// path is cleared first so the fresh get can claim its temp file.
    fn acquire_resource_with_ctx(
        &self,
        key: &ResourceKey,
        _identity: Option<&RequestIdentity>,
        _ctx: Option<Self::Context>,
    ) -> AssetsResult<AcquisitionResult<BaseWriter, BaseReader>> {
        if let Some(reader) = self.open_absolute_resource(key)? {
            return Ok(AcquisitionResult::Ready(reader));
        }

        let path = self.resource_path(key)?;
        if self.is_confirmed(key, &path) {
            let storage =
                StorageResource::from(self.open_storage_resource(key, path, OpenMode::Auto)?);
            if matches!(storage.status(), ResourceStatus::Committed { .. }) {
                return Ok(AcquisitionResult::Ready(BaseReader::with_admission(
                    storage,
                    self.write_admission(key),
                )));
            }
            return Ok(AcquisitionResult::Pending(BaseWriter::with_admission(
                storage,
                self.write_admission(key),
            )));
        }
        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        let chunked = self.open_atomic_chunked_resource(key, path)?;
        Ok(AcquisitionResult::Pending(BaseWriter::with_admission(
            StorageResource::from(chunked),
            self.write_admission(key),
        )))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::all()
    }

    fn delete_asset(&self, asset_root: &str) -> AssetsResult<()> {
        if self.cancel.is_cancelled() {
            return Err(StorageError::Cancelled.into());
        }
        self.deleter.delete_asset(asset_root)
    }

    fn open_resource_with_ctx(
        &self,
        key: &ResourceKey,
        _identity: Option<&RequestIdentity>,
        _ctx: Option<Self::Context>,
    ) -> AssetsResult<BaseReader> {
        if let Some(reader) = self.open_absolute_resource(key)? {
            return Ok(reader);
        }

        let path = self.resource_path(key)?;
        if !self.is_confirmed(key, &path) {
            return Err(
                IoError::new(ErrorKind::NotFound, "resource missing or unconfirmed").into(),
            );
        }
        let mmap = self.open_storage_resource(key, path, OpenMode::ReadOnly)?;
        Ok(BaseReader::with_admission(
            StorageResource::from(mmap),
            self.write_admission(key),
        ))
    }

    fn remove_resource(&self, key: &ResourceKey) -> AssetsResult<()> {
        self.deleter.remove_resource(key)
    }

    fn resource_state(&self, key: &ResourceKey) -> AssetsResult<AssetResourceState> {
        let path = self.resource_path(key)?;
        match fs::metadata(&path) {
            Ok(metadata)
                if metadata.is_file() && (key.is_absolute() || self.is_confirmed(key, &path)) =>
            {
                Ok(AssetResourceState::Committed {
                    final_len: Some(metadata.len()),
                })
            }
            Ok(_) => Ok(AssetResourceState::Missing),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(AssetResourceState::Missing),
            Err(error) => {
                tracing::error!(operation = "metadata", path = %path.display(), error = ?error, "asset resource I/O failed");
                Err(error.into())
            }
        }
    }

    fn root_dir(&self) -> &Path {
        &self.root_dir
    }
}

/// Delete an asset directory by `asset_root` directly through filesystem.
pub(crate) fn delete_asset_dir(root_dir: &Path, asset_root: &str) -> io::Result<()> {
    let safe = sanitize_rel(asset_root)
        .map_err(|()| IoError::new(ErrorKind::InvalidInput, "invalid asset_root"))?;
    let path = root_dir.join(safe);
    match fs::remove_dir_all(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The file an availability-index entry names.
pub(crate) fn indexed_path(root_dir: &Path, root: &str, path: &str) -> Option<PathBuf> {
    if root == consts::ABSOLUTE_ROOT {
        return Some(PathBuf::from(path));
    }
    Some(
        root_dir
            .join(sanitize_rel(root).ok()?)
            .join(sanitize_rel(path).ok()?),
    )
}

pub(crate) fn sanitize_rel(input: &str) -> Result<String, ()> {
    let s = input.replace('\\', "/");
    if s.is_empty() || s.starts_with('/') || s.split('/').any(|seg| seg.is_empty() || seg == "..") {
        return Err(());
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use kithara_platform::CancelToken;
    use kithara_storage::ResourceStatus;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        index::{EvictConfig, LruIndex, PinDurability, PinsIndex},
        resource::{ReadSide, WriteSide},
    };

    #[kithara::test]
    #[case("valid.txt", true, "Simple filename")]
    #[case("dir/valid.txt", true, "Nested path")]
    #[case("a/b/c/file.mp3", true, "Multiple levels")]
    #[case("audio-file_123.m4a", true, "Filename with special chars")]
    #[case("/absolute", false, "Absolute path (leading slash)")]
    #[case("../traversal", false, "Dotdot traversal at start")]
    #[case("dir/../file", false, "Dotdot traversal in middle")]
    #[case("a/b/../c", false, "Dotdot traversal")]
    #[case("", false, "Empty string")]
    #[case("dir//file", false, "Double slash (empty component)")]
    #[case("dir/", false, "Trailing slash (empty component)")]
    #[case("/", false, "Single slash")]
    #[case(".", true, "Current directory reference")]
    #[case("dir/./file.txt", true, "Dot component (allowed)")]
    #[case("windows\\path", true, "Windows backslash (gets normalized)")]
    #[case("dir\\file.txt", true, "Mixed slashes")]
    fn test_path_validation(
        #[case] path: &str,
        #[case] is_valid: bool,
        #[case] _description: &str,
    ) {
        let result = sanitize_rel(path);
        assert_eq!(result.is_ok(), is_valid, "Path: {:?}", path);

        if is_valid {
            let normalized = result.unwrap();
            assert!(
                !normalized.contains('\\'),
                "Backslashes should be normalized"
            );
        }
    }

    #[kithara::test]
    fn test_open_absolute_resource_readonly() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("local_audio.mp3");
        fs::write(&file_path, b"fake audio data").unwrap();

        let store = DiskAssetStore::new(dir.path().join("cache"), CancelToken::never());

        let key = ResourceKey::absolute(&file_path).expect("absolute test path");
        let res = store.open_resource(&key, None).unwrap();

        assert!(matches!(res.status(), ResourceStatus::Committed { .. }));

        let mut buf = [0u8; 15];
        let n = res.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"fake audio data");
    }

    /// Bytes reach disk before the durability barrier, so a file alone proves
    /// nothing. After power loss, it can hold unwritten blocks. Only the
    /// availability manifest, written after that barrier, says a resource is
    /// readable.
    #[kithara::test]
    fn an_unconfirmed_file_is_not_served_as_ready() {
        let dir = tempfile::tempdir().unwrap();
        let store = DiskAssetStore::new(dir.path().to_path_buf(), CancelToken::never());
        let key = ResourceKey::relative("asset", "segments/0001.bin");
        let path = dir.path().join("asset").join("segments").join("0001.bin");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![0xeeu8; 4096]).unwrap();

        let acquired = store.acquire_resource(&key, None).unwrap();

        assert!(
            !acquired.is_ready(),
            "a file the manifest never confirmed must not be handed out as committed"
        );
    }

    #[kithara::test]
    fn recommitting_a_reopened_payload_requires_a_file_barrier() {
        let dir = tempfile::tempdir().unwrap();
        let store = DiskAssetStore::new(dir.path().to_path_buf(), CancelToken::never());
        let pools = crate::test_pools::pools();
        store.availability.enable_persistence(
            dir.path().join("_index/availability.bin"),
            crate::test_pools::byte_buffer(&pools),
        );
        let key = ResourceKey::relative("asset", "segment.bin");
        let AcquisitionResult::Pending(writer) = store.acquire_resource(&key, None).unwrap() else {
            panic!("a fresh resource must acquire a writer");
        };
        writer.write_at(0, b"old").unwrap();
        drop(writer.commit(Some(3)).unwrap());
        store.checkpoint().unwrap();

        let AcquisitionResult::Ready(reader) = store.acquire_resource(&key, None).unwrap() else {
            panic!("the committed payload must reopen as ready");
        };
        let writer = reader.reactivate().unwrap();
        writer.write_at(0, b"new").unwrap();
        drop(writer.commit(Some(3)).unwrap());
        let path = dir.path().join("asset/segment.bin");
        fs::remove_file(&path).unwrap();

        assert!(
            store.checkpoint().is_err(),
            "the rewritten payload still needs its barrier"
        );
        fs::write(&path, b"new").unwrap();
        store.checkpoint().unwrap();
    }

    /// A media segment arrives in many small chunks. If the backing file grows
    /// by doubling, every crossing re-maps it. Build a store whose fresh
    /// segments reserve `reservation` bytes, bypassing [`DiskAssetStore::new`].
    fn store_reserving(root: &Path, reservation: u64) -> DiskAssetStore {
        let root = root.to_path_buf();
        let availability = AvailabilityIndex::new();
        let deleter: Arc<dyn AssetDeleter> = Arc::new(DiskAssetDeleter::new(
            root.clone(),
            availability.clone(),
            PinsIndex::ephemeral(),
            LruIndex::ephemeral(),
        ));
        DiskAssetStore::with_availability_and_deleter()
            .root_dir(root)
            .cancel(CancelToken::never())
            .availability(availability)
            .deleter(deleter)
            .segment_reservation(reservation)
            .call()
    }

    fn segment_tmp_len(store: &DiskAssetStore, root: &Path) -> u64 {
        let key = ResourceKey::relative("asset", "segments/0001.bin");
        let AcquisitionResult::Pending(writer) = store.acquire_resource(&key, None).unwrap() else {
            panic!("a fresh segment key must acquire a writer");
        };
        let len = fs::metadata(root.join("asset").join("segments").join("0001.bin.tmp"))
            .unwrap()
            .len();
        drop(writer);
        len
    }

    #[kithara::test]
    #[case::unreserved(0)]
    #[case::small(8)]
    fn a_fresh_segment_keeps_its_lease_when_it_outgrows_the_reservation(#[case] reservation: u64) {
        let dir = tempfile::tempdir().unwrap();
        let store = store_reserving(dir.path(), reservation);
        let key = ResourceKey::relative("asset", "segments/0001.bin");
        let AcquisitionResult::Pending(writer) = store.acquire_resource(&key, None).unwrap() else {
            panic!("a fresh segment key must acquire a writer");
        };
        let tmp = dir.path().join("asset/segments/0001.bin.tmp");
        assert_eq!(fs::metadata(&tmp).unwrap().len(), reservation);

        writer.write_at(0, b"payload!tail").unwrap();
        drop(writer.commit(Some(12)).unwrap());

        assert_eq!(
            fs::read(dir.path().join("asset/segments/0001.bin")).unwrap(),
            b"payload!tail"
        );
        assert!(!tmp.exists());
    }

    /// The reservation is the caller's, not a crate constant: a store built
    /// with a small one sizes its fresh temp file to exactly that.
    #[kithara::test]
    fn a_fresh_segment_reserves_the_size_the_store_was_built_with() {
        const RESERVATION: u64 = 8 * 1024;
        let dir = tempfile::tempdir().unwrap();

        let reserved = segment_tmp_len(&store_reserving(dir.path(), RESERVATION), dir.path());

        assert_eq!(reserved, RESERVATION);
    }

    #[kithara::test]
    fn a_larger_reservation_reaches_the_temp_file_too() {
        const RESERVATION: u64 = 512 * 1024;
        let dir = tempfile::tempdir().unwrap();

        let reserved = segment_tmp_len(&store_reserving(dir.path(), RESERVATION), dir.path());

        assert_eq!(reserved, RESERVATION);
    }

    /// cost of a segment commit. Writing a typical segment must leave the
    /// file's size untouched.
    #[kithara::test]
    fn writing_a_segment_does_not_resize_its_backing_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = DiskAssetStore::new(dir.path().to_path_buf(), CancelToken::never());
        let key = ResourceKey::relative("asset", "segments/0001.bin");
        let AcquisitionResult::Pending(writer) = store.acquire_resource(&key, None).unwrap() else {
            panic!("a fresh segment key must acquire a writer");
        };
        let tmp = dir
            .path()
            .join("asset")
            .join("segments")
            .join("0001.bin.tmp");
        let reserved = fs::metadata(&tmp).unwrap().len();

        let chunk = vec![0xabu8; 16 * 1024];
        for i in 0..12u64 {
            writer.write_at(i * chunk.len() as u64, &chunk).unwrap();
        }

        assert_eq!(
            fs::metadata(&tmp).unwrap().len(),
            reserved,
            "a segment-sized write must fit the reservation instead of re-mapping the file"
        );
    }

    #[kithara::test]
    fn a_committed_segment_keeps_only_its_own_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = DiskAssetStore::new(dir.path().to_path_buf(), CancelToken::never());
        let key = ResourceKey::relative("asset", "segments/0001.bin");
        let AcquisitionResult::Pending(writer) = store.acquire_resource(&key, None).unwrap() else {
            panic!("a fresh segment key must acquire a writer");
        };
        let payload = vec![0xcdu8; 100_000];
        writer.write_at(0, &payload).unwrap();

        drop(writer.commit(Some(payload.len() as u64)).unwrap());

        let canonical = dir.path().join("asset").join("segments").join("0001.bin");
        assert_eq!(
            fs::metadata(&canonical).unwrap().len(),
            payload.len() as u64,
            "the reservation must be trimmed back to the committed length"
        );
    }

    #[kithara::test]
    fn direct_store_cannot_remove_absolute_resource() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("local_audio.mp3");
        fs::write(&file_path, b"fake audio data").unwrap();
        let store = DiskAssetStore::new(dir.path().join("cache"), CancelToken::never());
        let key = ResourceKey::absolute(&file_path).expect("absolute test path");

        assert!(matches!(
            store.remove_resource(&key),
            Err(AssetsError::InvalidKey)
        ));
        assert_eq!(fs::read(file_path).unwrap(), b"fake audio data");
    }

    #[kithara::test]
    fn failed_asset_delete_keeps_all_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let asset_root = "undeletable-asset";
        let asset_path = dir.path().join(asset_root);
        fs::write(&asset_path, b"not a directory").unwrap();

        let availability = AvailabilityIndex::new();
        let key = ResourceKey::relative(asset_root, "track.bin");
        availability.record_commit(&key, 4);

        let pins = PinsIndex::ephemeral();
        pins.add(asset_root, PinDurability::Durable).unwrap();
        let lru = LruIndex::ephemeral();
        lru.touch(asset_root, Some(4)).unwrap();

        let deleter = DiskAssetDeleter::new(
            dir.path().into(),
            availability.clone(),
            pins.clone(),
            lru.clone(),
        );

        assert!(matches!(
            deleter.delete_asset(asset_root),
            Err(AssetsError::Io(_))
        ));
        assert!(asset_path.is_file());
        assert!(availability.contains_range(&key, 0..4));
        assert!(pins.snapshot().contains(asset_root));
        assert_eq!(
            lru.eviction_candidates(
                &EvictConfig {
                    max_assets: Some(0),
                    max_bytes: None,
                },
                &HashSet::new(),
                &HashSet::new(),
            ),
            vec![asset_root.to_string()]
        );
    }

    #[kithara::test]
    fn failed_resource_delete_keeps_availability() {
        let dir = tempfile::tempdir().unwrap();
        let asset_root = "asset";
        let rel_path = "track.bin";
        let resource_path = dir.path().join(asset_root).join(rel_path);
        fs::create_dir_all(&resource_path).unwrap();

        let availability = AvailabilityIndex::new();
        let key = ResourceKey::relative(asset_root, rel_path);
        availability.record_commit(&key, 4);
        let deleter = DiskAssetDeleter::new(
            dir.path().into(),
            availability.clone(),
            PinsIndex::ephemeral(),
            LruIndex::ephemeral(),
        );

        assert!(matches!(
            deleter.remove_resource(&key),
            Err(AssetsError::Io(_))
        ));
        assert!(resource_path.is_dir());
        assert!(availability.contains_range(&key, 0..4));
    }

    #[kithara::test]
    fn delete_asset_keeps_an_offline_pinned_root() {
        let dir = tempfile::tempdir().unwrap();
        let asset_root = "offline-asset";
        let asset_path = dir.path().join(asset_root);
        fs::create_dir_all(&asset_path).unwrap();
        let availability = AvailabilityIndex::new();
        let key = ResourceKey::relative(asset_root, "track.bin");
        availability.record_commit(&key, 4);
        let offline = OfflinePinIndex::ephemeral();
        offline
            .pin(
                crate::OfflinePinRecord {
                    key: crate::OfflinePinKey {
                        source_identity: "track".to_string(),
                        variant: None,
                    },
                    asset_root: asset_root.to_string(),
                    state: crate::OfflinePinState::Downloading {
                        bytes: 4,
                        total: Some(4),
                    },
                    required_resources: vec!["track.bin".to_string()],
                },
                None,
                &availability,
            )
            .unwrap();
        let deleter = DiskAssetDeleter::with_offline(
            dir.path().into(),
            availability.clone(),
            PinsIndex::ephemeral(),
            LruIndex::ephemeral(),
            offline,
        );

        deleter.delete_asset(asset_root).unwrap();

        assert!(asset_path.is_dir(), "an offline pin blocks root deletion");
        assert!(availability.contains_range(&key, 0..4));
    }
}
