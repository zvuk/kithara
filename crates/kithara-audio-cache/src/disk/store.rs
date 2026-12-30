use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use kithara_assets::{
    AcquisitionResult, AssetLayout, AssetLayoutRegistry, AssetReader, AssetResource,
    AssetResourceState, AssetScope, AssetSource, AssetStore, AssetStoreConfig, DefaultLayout,
    LayoutHasher, ReadSide, ResourceKey, StorageBackend, WriteSide,
};
use kithara_bufpool::HasPool;
use kithara_platform::sync::{Arc, CondvarGate, Weak};
use kithara_signal::SourceSpan;

use crate::{
    CacheError, DiskCodec, MaterializationKey, PacketTimeline,
    timeline::wire::{Descriptor, PacketLayout},
    writer::DiskLease,
};

mod consts {
    pub(super) const MAGIC_LEN: usize = 4;
    pub(super) const CHUNK_BYTES: usize = 4096;
    pub(super) const SPAN_BYTES: usize = 24 * size_of::<u64>();
    pub(super) const MAX_HEADER: usize = 128 + SPAN_BYTES + size_of::<super::Descriptor>();
    pub(super) const VALID_FRAMES: std::ops::Range<usize> = 12..20;
}

fn dp<T, E>(res: Result<T, E>) -> Result<T, CacheError> {
    res.map_err(|_| CacheError::DiskPage)
}

fn to_u64(value: usize) -> Result<u64, CacheError> {
    dp(u64::try_from(value))
}

fn resource_path(root: &Path, res: &ResourceKey) -> Option<PathBuf> {
    Some(root.join(res.asset_root()?).join(res.rel_path()?))
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), CacheError> {
    dp(File::open(dir).and_then(|handle| handle.sync_all()))
}

#[cfg(not(unix))]
fn sync_dir(dir: &Path) -> Result<(), CacheError> {
    dp(fs::metadata(dir))?
        .is_dir()
        .then_some(())
        .ok_or(CacheError::DiskPage)
}

fn sync_removed_parent(root: &Path, res: &ResourceKey) -> Result<(), CacheError> {
    let mut cur = resource_path(root, res).ok_or(CacheError::DiskPage)?;
    while let Some(dir) = cur.parent().filter(|d| d.starts_with(root)) {
        match fs::symlink_metadata(dir) {
            Ok(m) if m.is_dir() => return sync_dir(dir),
            Err(e) if e.kind() == ErrorKind::NotFound && dir != root => cur = dir.to_path_buf(),
            _ => return Err(CacheError::DiskPage),
        }
    }
    Err(CacheError::DiskPage)
}

fn quarantine_footer(body: &str, count: usize) -> String {
    let mut h = LayoutHasher::new(b"audio-page-quarantine-v1");
    h.update_len(count);
    h.update_field(body.as_bytes());
    format!("END {count} {}\n", h.finish())
}

fn parse_clean_quarantine(raw: &str) -> Option<&str> {
    let split = raw.strip_suffix('\n')?.rfind('\n')?;
    let (body, footer) = raw.split_at(split + 1);
    let rows_str = body.strip_prefix("CLEAN\n")?;
    let mut count = 0;
    for line in rows_str.lines() {
        let (dir, name) = line.split_once('\t')?;
        if dir.is_empty() || dir.contains(['/', '\\']) || name.is_empty() {
            return None;
        }
        count += 1;
    }
    (footer == quarantine_footer(body, count)).then_some(rows_str)
}

fn mark_dirty(root: &Path, qpath: &Path, mark: &Path, has_assets: bool) -> bool {
    let idx = root.join("_index");
    let trunc = OpenOptions::new().write(true).truncate(true).open(qpath);
    (trunc.and_then(|f| f.sync_all()).is_ok() && sync_dir(&idx).is_ok())
        || (has_assets && fs::remove_file(qpath).is_ok() && sync_dir(&idx).is_ok())
        || (File::create(mark).and_then(|f| f.sync_all()).is_ok() && sync_dir(root).is_ok())
}

fn write_quarantine(
    root: &Path,
    clean: bool,
    set: &HashSet<ResourceKey>,
) -> Result<(), CacheError> {
    let err = CacheError::DiskPage;
    let mut rows = Vec::<String>::with_capacity(set.len());
    for r in set {
        let (dir, rel) = (r.asset_root().ok_or(err)?, r.rel_path().ok_or(err)?);
        let name = rel.strip_prefix("audio-pages/").ok_or(err)?;
        rows.push(format!("{dir}\t{name}\n"));
    }
    rows.sort_unstable();
    let mut out = String::from(if clean { "CLEAN\n" } else { "OPEN\n" });
    out.extend(rows.iter().map(String::as_str));
    out.push_str(&quarantine_footer(&out, rows.len()));
    let idx = root.join("_index");
    dp(fs::create_dir_all(&idx))?;
    let tmp = idx.join("quarantine.tmp");
    let mut file = dp(File::create(&tmp))?;
    if file.write_all(out.as_bytes()).is_err() || file.sync_all().is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(CacheError::DiskPage);
    }
    drop(file);
    dp(fs::rename(&tmp, idx.join("quarantine.v1"))).inspect_err(|_| drop(fs::remove_file(&tmp)))?;
    sync_dir(&idx)
}

#[derive(Debug)]
struct AudioPages;

impl AssetLayout for AudioPages {
    fn path(&self, resource: &AssetResource) -> String {
        DefaultLayout.path(resource)
    }

    fn root(&self, source: &AssetSource) -> String {
        let AssetSource::Local { path } = source else {
            return String::new();
        };
        let name = path.file_name().and_then(std::ffi::OsStr::to_str);
        name.unwrap_or_default().into()
    }
}

/// Derived-page disk lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DiskRetentionPolicy {
    QuotaLru,
    Ephemeral,
}

/// Non-fatal disk spill result. Playback continues in RAM-only mode on failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SpillStatus {
    Disabled,
    Stored,
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuarantineState {
    Uncertain,
    CleanDegraded,
    Open,
}

/// One owner for a dedicated derived-page store.
#[non_exhaustive]
pub struct AudioDisk<S: HasPool<u8> + Send + Sync + 'static> {
    roots: Arc<RootRegistry<S>>,
    store: AssetStore<S>,
    retention: DiskRetentionPolicy,
    quarantined: HashSet<ResourceKey>,
    verified: HashSet<ResourceKey>,
    state: QuarantineState,
}

impl<S: HasPool<u8> + Send + Sync + 'static> Drop for AudioDisk<S> {
    fn drop(&mut self) {
        let root = self.store.root_dir().to_path_buf();
        if self.state == QuarantineState::Open
            && let Err(error) = write_quarantine(&root, true, &self.quarantined)
        {
            tracing::warn!(%error, "audio page quarantine seal failed");
        }
    }
}

type RootRegistry<S> = CondvarGate<HashMap<MaterializationKey, Weak<ActiveRoot<S>>>>;

struct ActiveRoot<S: HasPool<u8> + Send + Sync + 'static> {
    scope: AssetScope<S>,
    key: MaterializationKey,
    roots: Arc<RootRegistry<S>>,
    retention: DiskRetentionPolicy,
    retiring: AtomicBool,
    reader: Option<AssetReader<S>>,
}

impl<S: HasPool<u8> + Send + Sync + 'static> Drop for ActiveRoot<S> {
    fn drop(&mut self) {
        drop(self.reader.take());
        if (self.retention == DiskRetentionPolicy::Ephemeral
            || self.retiring.load(Ordering::Acquire))
            && let Err(error) = self.scope.delete_asset()
        {
            tracing::warn!(%error, "audio page retirement failed");
        }
        self.roots.lock().remove(&self.key);
        self.roots.notify_all();
    }
}

type OpenPage<S> = (AssetScope<S>, AssetReader<S>);
type PageHeader = (usize, usize, usize, Option<SourceSpan>, PacketLayout);

type PageRead<E> = (
    usize,
    Box<dyn FnOnce(&mut [E]) -> Result<(usize, Option<SourceSpan>, PacketTimeline), CacheError>>,
);

pub(crate) trait DiskStore<E>: Send + Sync {
    fn activate(&mut self, k: &MaterializationKey) -> Result<Arc<dyn Send + Sync>, CacheError>;
    fn evict_source(&mut self, source_id: u64);

    fn invalidate_superseded(
        &mut self,
        k: &MaterializationKey,
        coord: (usize, usize),
        span: Option<SourceSpan>,
        packets: &PacketTimeline,
    ) -> Result<bool, CacheError>;

    fn load_page(
        &self,
        k: &MaterializationKey,
        coord: (usize, usize),
        codec: &DiskCodec<E>,
        refresh: bool,
        owner: Option<u64>,
    ) -> Result<Option<PageRead<E>>, CacheError>;

    fn write_page(
        &mut self,
        k: &MaterializationKey,
        coord: (usize, usize),
        span: Option<SourceSpan>,
        payload: (&[E], &PacketTimeline),
        codec: &DiskCodec<E>,
        scan: Option<&DiskLease>,
    ) -> SpillStatus;
}

impl<S: HasPool<u8> + Send + Sync + 'static> AudioDisk<S> {
    fn activate(
        &mut self,
        k: &MaterializationKey,
        page: Option<(&AssetResource, u64)>,
    ) -> Result<Arc<ActiveRoot<S>>, CacheError> {
        if let Some(active) = self.active_root(k)? {
            return Ok(active);
        }
        let scope = self.scope(k)?;
        let lease = AssetResource::Named {
            namespace: "audio-pages".into(),
            name: "v1-lease.raw".into(),
        };
        let res = dp(scope.key(&lease))?;
        let additional = if let Some((index, bytes)) = page {
            self.admission_bytes(&scope, index, bytes)?
        } else {
            0
        };
        if !dp(self.store.make_room(&res, additional))? {
            return Err(CacheError::DiskPage);
        }
        self.committed(&res, 0, &[])?;
        let reader = match dp(self.store.acquire_resource(&res, None))? {
            AcquisitionResult::Pending(w) => {
                let committed = dp(w.commit(Some(0)))?;
                let local = dp(self.store.open_resource(&res, None))?;
                drop(committed);
                local
            }
            AcquisitionResult::Ready(r) => r,
            _ => return Err(CacheError::DiskPage),
        };
        dp(scope.refresh_recency())?;
        let active = Arc::new(ActiveRoot {
            key: k.clone(),
            roots: Arc::clone(&self.roots),
            retention: self.retention,
            retiring: AtomicBool::new(false),
            scope,
            reader: Some(reader),
        });
        self.roots.lock().insert(k.clone(), Arc::downgrade(&active));
        Ok(active)
    }

    fn active_root(
        &self,
        k: &MaterializationKey,
    ) -> Result<Option<Arc<ActiveRoot<S>>>, CacheError> {
        let mut roots = self.roots.lock();
        while let Some(previous) = roots.get(k) {
            if let Some(active) = previous.upgrade() {
                drop(roots);
                if active.retiring.load(Ordering::Acquire) {
                    return Err(CacheError::DiskPage);
                }
                return Ok(Some(active));
            }
            roots = self.roots.wait(roots);
        }
        drop(roots);
        Ok(None)
    }

    fn admission_bytes(
        &self,
        scope: &AssetScope<S>,
        page: &AssetResource,
        bytes: u64,
    ) -> Result<u64, CacheError> {
        let resource = dp(scope.key(page))?;
        let current = self
            .store
            .final_len(&resource)
            .or_else(|| self.on_disk_len(&resource));
        Ok(bytes.saturating_sub(current.unwrap_or(0)))
    }

    fn committed(&mut self, res: &ResourceKey, exp: u64, hdr: &[u8]) -> Result<bool, CacheError> {
        let state = self.store.resource_state(res);
        let had_voucher = self.store.final_len(res).is_some()
            || matches!(state, Ok(AssetResourceState::Committed { .. }));
        if !had_voucher && !self.may_exist_on_disk(res) && !self.quarantined.contains(res) {
            let _ = dp(self.store.invalidate_unopenable(res))?;
            return Ok(false);
        }
        if dp(self.store.invalidate_unopenable(res))? {
            self.purge_page(res)?;
            return Ok(false);
        }
        if self.store.final_len(res) == Some(exp) && self.matches_page(res, exp, hdr)? {
            return Ok(true);
        }
        self.purge_page(res)?;
        Ok(false)
    }

    fn decode_samples<E: Copy>(
        r: &AssetReader<S>,
        range: (usize, usize),
        dst: &mut [E],
        c: &DiskCodec<E>,
    ) -> Result<(), CacheError> {
        let mut bytes = [0_u8; consts::CHUNK_BYTES];
        let (mut sample, mut off) = (0, range.0);
        while off < range.1 {
            let n = (range.1 - off).min(bytes.len() / c.width * c.width);
            if dp(r.read_at(to_u64(off)?, &mut bytes[..n]))? != n {
                return Err(CacheError::DiskPage);
            }
            for chunk in bytes[..n].chunks_exact(c.width) {
                *dst.get_mut(sample).ok_or(CacheError::DiskPage)? = (c.decode)(chunk)?;
                sample += 1;
            }
            off += n;
        }
        Ok(())
    }

    fn evict_source(&mut self, source_id: u64) {
        let mut deferred = HashSet::new();
        let matching: Vec<_> = self
            .roots
            .lock()
            .iter()
            .filter(|(k, _)| k.source_id == source_id)
            .filter_map(|(_, weak)| weak.upgrade())
            .collect();
        for active in matching {
            active.retiring.store(true, Ordering::Release);
            deferred.insert(active.scope.asset_root().to_owned());
        }
        let pfx = format!("s{source_id:016x}-");
        let evict = |r: &str| r.starts_with(&pfx) && !deferred.contains(r);
        if let Err(error) = self.store.evict_assets(evict) {
            tracing::warn!(%error, "audio source eviction failed");
        }
        self.verified
            .retain(|r| !r.asset_root().is_some_and(|a| a.starts_with(&pfx)));
        let (root, store, n) = (
            self.store.root_dir().to_path_buf(),
            &self.store,
            self.quarantined.len(),
        );
        self.quarantined.retain(|r| {
            !r.asset_root().is_some_and(&evict) || Self::remove_durable(store, &root, r).is_err()
        });
        if self.quarantined.len() != n
            && self.state == QuarantineState::Open
            && let Err(error) = write_quarantine(&root, false, &self.quarantined)
        {
            self.state = QuarantineState::Uncertain;
            tracing::warn!(%error, "audio page quarantine update failed");
        }
    }

    fn header(
        k: &MaterializationKey,
        coord: (usize, usize),
        span: Option<SourceSpan>,
        packets: Option<Descriptor>,
    ) -> Result<([u8; consts::MAX_HEADER], usize), CacheError> {
        const FIXED_LEN: usize = 44;
        const MAX_LEN: usize = 128;
        const U64_LEN: usize = 8;
        let spec = k.spec_hash.as_bytes();
        let Some(len) = FIXED_LEN.checked_add(spec.len()).filter(|&n| n <= MAX_LEN) else {
            return Err(CacheError::DiskPage);
        };
        let mut out = [0_u8; consts::MAX_HEADER];
        out[..consts::MAGIC_LEN].copy_from_slice(if span.is_some() { b"KAM2" } else { b"KAC2" });
        let c0 = to_u64(coord.0)?;
        let c1 = to_u64(coord.1)?;
        let fields = [c0, c1, k.source_id, k.revision, k.params_hash];
        let slots = out[consts::MAGIC_LEN..FIXED_LEN]
            .as_chunks_mut::<U64_LEN>()
            .0;
        for (slot, val) in slots.iter_mut().zip(fields) {
            slot.copy_from_slice(&val.to_le_bytes());
        }
        out[FIXED_LEN..len].copy_from_slice(spec);
        let mut end = len;
        if let Some(span) = span {
            if usize::try_from(span.output_frames()) != Ok(coord.1) {
                return Err(CacheError::DiskPage);
            }
            for word in <[u64; 24]>::from(span) {
                out[end..end + U64_LEN].copy_from_slice(&word.to_le_bytes());
                end += U64_LEN;
            }
        }
        if let Some(descriptor) = packets {
            out[..consts::MAGIC_LEN].copy_from_slice(b"KAP3");
            out[end..end + descriptor.len()].copy_from_slice(&descriptor);
            end += descriptor.len();
        }
        Ok((out, end))
    }

    fn matches_page(
        &self,
        res: &ResourceKey,
        expected: u64,
        header: &[u8],
    ) -> Result<bool, CacheError> {
        if self.on_disk_len(res) != Some(expected) {
            return Ok(false);
        }
        let reader = dp(self.store.open_resource(res, None))?;
        if reader.len() != Some(expected) {
            return Ok(false);
        }
        if header.is_empty() {
            return Ok(true);
        }
        let mut bytes = [0; consts::MAX_HEADER];
        let got = &mut bytes[..header.len()];
        Ok(dp(reader.read_at(0, got))? == header.len() && got == header)
    }

    fn may_exist_on_disk(&self, res: &ResourceKey) -> bool {
        resource_path(self.store.root_dir(), res).is_some_and(
            |p| !matches!(fs::symlink_metadata(p), Err(e) if e.kind() == ErrorKind::NotFound),
        )
    }

    fn on_disk_len(&self, res: &ResourceKey) -> Option<u64> {
        let meta = fs::symlink_metadata(resource_path(self.store.root_dir(), res)?).ok()?;
        meta.is_file().then_some(meta.len())
    }
}

impl<S: HasPool<u8> + Send + Sync + 'static> AudioDisk<S> {
    /// Open a dedicated `audio-pages-v2` child root with explicit quotas.
    ///
    /// # Errors
    /// Returns an error for invalid configuration or unwritable clean quarantine state.
    pub fn open(
        mut cfg: AssetStoreConfig<S>,
        retention: DiskRetentionPolicy,
    ) -> Result<Self, CacheError> {
        if cfg.max_bytes.is_none_or(|n| n == 0) || cfg.max_assets.is_none_or(|n| n == 0) {
            return Err(CacheError::Configuration);
        }
        let Some(StorageBackend::Disk { root }) = &mut cfg.backend else {
            return Err(CacheError::Configuration);
        };
        if !root.is_absolute() {
            return Err(CacheError::Configuration);
        }
        *root = root.join("audio-pages-v2");
        cfg.layouts = Some(AssetLayoutRegistry::new(Arc::new(AudioPages)));
        let store = AssetStore::open(cfg);
        if store.ephemeral_cache_capacity().is_some() {
            return Err(CacheError::Configuration);
        }
        let mut disk = Self {
            store,
            retention,
            roots: Arc::new(CondvarGate::default()),
            quarantined: HashSet::new(),
            verified: HashSet::new(),
            state: QuarantineState::Uncertain,
        };
        let root = disk.store.root_dir().to_path_buf();
        disk.recover_quarantine(&root)?;
        Ok(disk)
    }

    fn load_quarantine_rows(&mut self, root: &Path, raw: &str, degraded: bool) -> bool {
        let Some(rows) = parse_clean_quarantine(raw) else {
            return false;
        };
        for line in rows.lines() {
            let Some((dir, name)) = line.split_once('\t') else {
                return false;
            };
            let (namespace, name) = ("audio-pages".into(), name.into());
            let src = AssetSource::Local {
                path: root.join(dir),
            };
            let res = AssetResource::Named { namespace, name };
            let Ok(key) = self.store.scope::<Self>(&src).and_then(|s| s.key(&res)) else {
                return false;
            };
            if degraded || Self::remove_durable(&self.store, root, &key).is_err() {
                self.quarantined.insert(key);
            }
        }
        true
    }

    fn check_quarantine_root(root: &Path) -> Result<Option<bool>, CacheError> {
        let keep = |n: &str| n != "_index" && !n.starts_with('.');
        let has_assets = match fs::read_dir(root) {
            Ok(mut entries) => entries.try_fold(false, |acc, r| {
                Ok(acc || dp(r)?.file_name().to_str().is_none_or(keep))
            })?,
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => return dp(Err(e)),
        };
        match fs::symlink_metadata(root.join(".quarantine")) {
            Ok(m) if m.is_file() => Ok(None),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Some(has_assets)),
            Ok(_) => Ok(Some(has_assets)),
            Err(_) => Err(CacheError::DiskPage),
        }
    }

    fn recover_quarantine(&mut self, root: &Path) -> Result<(), CacheError> {
        let Some(has_assets) = Self::check_quarantine_root(root)? else {
            return Ok(());
        };
        let (qpath, mark) = (root.join("_index/quarantine.v1"), root.join(".quarantine"));
        let degraded = self.store.offline_manifest_error().is_some();
        let clean_ok = match fs::read_to_string(&qpath) {
            Ok(raw) => {
                if !self.load_quarantine_rows(root, &raw, degraded) {
                    return Ok(());
                }
                true
            }
            Err(e) if e.kind() == ErrorKind::NotFound && !has_assets => true,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidData) => {
                return Ok(());
            }
            Err(_) => false,
        };
        if clean_ok && degraded {
            self.state = QuarantineState::CleanDegraded;
            return Ok(());
        }
        if clean_ok && write_quarantine(root, false, &self.quarantined).is_ok() {
            self.state = QuarantineState::Open;
            return Ok(());
        }
        mark_dirty(root, &qpath, &mark, has_assets)
            .then_some(())
            .ok_or(CacheError::DiskPage)
    }

    fn purge_page(&mut self, res: &ResourceKey) -> Result<(), CacheError> {
        let root = self.store.root_dir().to_path_buf();
        self.verified.remove(res);
        if let Err(err) = Self::remove_durable(&self.store, &root, res) {
            let trunc = |p: PathBuf| {
                OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(p)
                    .and_then(|f| f.sync_all())
            };
            let _ = resource_path(&root, res).map(trunc);
            self.quarantined.insert(res.clone());
            match self.state {
                QuarantineState::Open => {
                    if let Err(error) = write_quarantine(&root, false, &self.quarantined) {
                        self.state = QuarantineState::Uncertain;
                        tracing::warn!(%error, "audio page quarantine update failed");
                    }
                }
                QuarantineState::CleanDegraded => {
                    if write_quarantine(&root, false, &self.quarantined).is_ok() {
                        self.state = QuarantineState::Open;
                    } else {
                        let q = root.join("_index/quarantine.v1");
                        let present = self.may_exist_on_disk(res);
                        if mark_dirty(&root, &q, &root.join(".quarantine"), present) {
                            self.state = QuarantineState::Uncertain;
                        }
                    }
                }
                QuarantineState::Uncertain => {}
            }
            return Err(err);
        }
        if self.quarantined.remove(res)
            && self.state == QuarantineState::Open
            && write_quarantine(&root, false, &self.quarantined).is_err()
        {
            self.state = QuarantineState::Uncertain;
        }
        Ok(())
    }

    fn remove_durable(
        store: &AssetStore<S>,
        root: &Path,
        res: &ResourceKey,
    ) -> Result<(), CacheError> {
        if store.offline_manifest_error().is_some() {
            return Err(CacheError::DiskPage);
        }
        dp(store.remove_resource(res))?;
        sync_removed_parent(root, res)?;
        dp(store.checkpoint())?;
        sync_dir(&root.join("_index"))
    }

    fn untrusted(&self, res: &ResourceKey) -> bool {
        self.quarantined.contains(res)
            || (self.state != QuarantineState::Open && !self.verified.contains(res))
    }

    fn open_page(
        &self,
        k: &MaterializationKey,
        resource: &AssetResource,
    ) -> Result<Option<OpenPage<S>>, CacheError> {
        let scope = self.scope(k)?;
        let res = dp(scope.key(resource))?;
        if self.untrusted(&res) {
            return Ok(None);
        }
        let Some(idx_len) = self.store.final_len(&res) else {
            return Ok(None);
        };
        if dp(self.store.invalidate_unopenable(&res))? {
            return Err(CacheError::DiskPage);
        }
        if self.on_disk_len(&res) != Some(idx_len) {
            dp(self.store.remove_resource(&res))?;
            return Err(CacheError::DiskPage);
        }
        match self.store.open_resource(&res, None) {
            Ok(r) if r.len() == Some(idx_len) => Ok(Some((scope, r))),
            _ => {
                let _ = self.store.invalidate_unopenable(&res);
                let _ = self.store.remove_resource(&res);
                Err(CacheError::DiskPage)
            }
        }
    }

    fn read_geometry(
        r: &AssetReader<S>,
        got: &mut [u8; consts::MAX_HEADER],
        base: usize,
    ) -> Result<Option<SourceSpan>, CacheError> {
        match &got[..consts::MAGIC_LEN] {
            b"KAC2" => Ok(None),
            b"KAM2" | b"KAP3" => {
                let bytes = &mut got[base..base + consts::SPAN_BYTES];
                if dp(r.read_at(to_u64(base)?, bytes))? != bytes.len() {
                    return Err(CacheError::DiskPage);
                }
                let mut words = <[u64; 24]>::default();
                for (word, bytes) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
                    *word = u64::from_le_bytes(*bytes);
                }
                Ok(Some(dp(SourceSpan::try_from(words))?))
            }
            _ => Err(CacheError::DiskPage),
        }
    }

    fn resource(index: usize, owner: Option<u64>) -> AssetResource {
        let prefix = match owner {
            None => "v1",
            Some(0) => "scan",
            Some(_) => "private",
        };
        AssetResource::Named {
            namespace: "audio-pages".into(),
            name: format!("{prefix}-{index:06}.raw"),
        }
    }

    fn scope(&self, k: &MaterializationKey) -> Result<AssetScope<S>, CacheError> {
        let (sid, rev, ph) = (k.source_id, k.revision, k.params_hash);
        let sh = &k.spec_hash;
        let dir = format!("s{sid:016x}-{rev}-{ph}-{sh}");
        let path = self.store.root_dir().join(dir);
        dp(self.store.scope::<Self>(&AssetSource::Local { path }))
    }

    fn read_packet_layout(
        r: &AssetReader<S>,
        got: &mut [u8; consts::MAX_HEADER],
        base: usize,
        valid: usize,
    ) -> Result<(Option<Descriptor>, PacketLayout), CacheError> {
        if &got[..consts::MAGIC_LEN] != b"KAP3" {
            return Ok((None, PacketLayout::default()));
        }
        let at = base + consts::SPAN_BYTES;
        let bytes = &mut got[at..at + size_of::<Descriptor>()];
        if dp(r.read_at(to_u64(at)?, bytes))? != bytes.len() {
            return Err(CacheError::DiskPage);
        }
        let descriptor: Descriptor = dp(bytes.try_into())?;
        Ok((Some(descriptor), PacketLayout::parse(descriptor, valid)?))
    }

    fn verify_header(
        r: &AssetReader<S>,
        k: &MaterializationKey,
        c: (usize, usize),
        w: usize,
    ) -> Result<PageHeader, CacheError> {
        let (_, base) = Self::header(k, c, None, None)?;
        let mut got = [0_u8; consts::MAX_HEADER];
        if dp(r.read_at(0, &mut got[..base]))? != base {
            return Err(CacheError::DiskPage);
        }
        let valid = got[consts::VALID_FRAMES]
            .try_into()
            .ok()
            .and_then(|b| usize::try_from(u64::from_le_bytes(b)).ok())
            .filter(|&v| v <= c.1)
            .ok_or(CacheError::DiskPage)?;
        let span = Self::read_geometry(r, &mut got, base)?;
        let (packets, layout) = Self::read_packet_layout(r, &mut got, base, valid)?;
        let (hdr, hlen) = Self::header(k, (c.0, valid), span, packets)?;
        let wb = layout.wire_bytes()?;
        let (len, total) =
            c.1.checked_mul(usize::from(k.spec.channels()))
                .and_then(|n| n.checked_mul(w))
                .and_then(|pay| hlen.checked_add(pay))
                .and_then(|l| Some((l, l.checked_add(wb)?)))
                .ok_or(CacheError::DiskPage)?;
        if r.len() != Some(to_u64(total)?) || got[..hlen] != hdr[..hlen] {
            return Err(CacheError::DiskPage);
        }
        Ok((hlen, len, valid, span, layout))
    }
}

impl<S: HasPool<u8> + Send + Sync + 'static, E: Copy + 'static> DiskStore<E> for AudioDisk<S> {
    fn activate(&mut self, k: &MaterializationKey) -> Result<Arc<dyn Send + Sync>, CacheError> {
        Ok(Self::activate(self, k, None)?)
    }

    fn evict_source(&mut self, source_id: u64) {
        Self::evict_source(self, source_id);
    }

    fn invalidate_superseded(
        &mut self,
        k: &MaterializationKey,
        coord: (usize, usize),
        span: Option<SourceSpan>,
        packets: &PacketTimeline,
    ) -> Result<bool, CacheError> {
        let r = Self::resource(coord.0, packets.owner());
        let res = dp(self.scope(k)?.key(&r))?;
        let len = self
            .store
            .final_len(&res)
            .or_else(|| self.on_disk_len(&res));
        if len.is_none() && !self.may_exist_on_disk(&res) && !self.quarantined.contains(&res) {
            return Ok(false);
        }
        if let Some(len) = len
            && !self.untrusted(&res)
            && let Ok(descriptor) = packets.descriptor()
            && let Ok((header, size)) = Self::header(k, coord, span, descriptor)
            && self
                .matches_page(&res, len, &header[..size])
                .unwrap_or(false)
        {
            return Ok(false);
        }
        match self.purge_page(&res) {
            Ok(()) => Ok(false),
            Err(_) if self.state != QuarantineState::CleanDegraded => Ok(true),
            Err(err) => Err(err),
        }
    }

    fn load_page(
        &self,
        k: &MaterializationKey,
        coord: (usize, usize),
        codec: &DiskCodec<E>,
        refresh: bool,
        owner: Option<u64>,
    ) -> Result<Option<PageRead<E>>, CacheError> {
        let Ok(active) = self.active_root(k) else {
            return Ok(None);
        };
        let resource = Self::resource(coord.0, owner);
        let Some((scope, reader)) = self.open_page(k, &resource)? else {
            return Ok(None);
        };
        if refresh {
            scope.refresh_recency().map_err(|_| CacheError::DiskPage)?;
        }
        let res = dp(scope.key(&resource))?;
        let (start, len, valid, span, layout) =
            match Self::verify_header(&reader, k, coord, codec.width) {
                Ok(v) => v,
                Err(err) => {
                    drop(reader);
                    dp(self.store.remove_resource(&res))?;
                    return Err(err);
                }
            };
        if layout.owner() != owner {
            return Ok(None);
        }
        let store = self.store.clone();
        let codec = codec.clone();
        Ok(Some((
            layout.bytes()?,
            Box::new(move |dst| {
                let _lease = active;
                let mut offset = len;
                let result =
                    Self::decode_samples(&reader, (start, len), dst, &codec).and_then(|()| {
                        layout.read(valid, |bytes| {
                            if dp(reader.read_at(to_u64(offset)?, bytes))? != bytes.len() {
                                return Err(CacheError::DiskPage);
                            }
                            offset += bytes.len();
                            Ok(())
                        })
                    });
                drop(reader);
                if result.is_err() {
                    dp(store.remove_resource(&res))?;
                }
                dp(result).map(|packets| (valid, span, packets))
            }),
        )))
    }

    fn write_page(
        &mut self,
        k: &MaterializationKey,
        coord: (usize, usize),
        span: Option<SourceSpan>,
        payload: (&[E], &PacketTimeline),
        codec: &DiskCodec<E>,
        scan: Option<&DiskLease>,
    ) -> SpillStatus {
        let result = (|| {
            let (samples, packets) = payload;
            let (hdr, hlen) = Self::header(k, coord, span, packets.descriptor()?)?;
            let ns = samples.len();
            let pay = ns.checked_mul(codec.width).ok_or(CacheError::Budget)?;
            let len = hlen
                .checked_add(pay)
                .and_then(|n| n.checked_add(packets.wire_bytes()))
                .ok_or(CacheError::Budget)?;
            let page_bytes = to_u64(len)?;
            let resource = Self::resource(coord.0, packets.owner());
            let res = dp(self.scope(k)?.key(&resource))?;
            if self.untrusted(&res)
                && (self.store.final_len(&res).is_some()
                    || self.may_exist_on_disk(&res)
                    || self.quarantined.contains(&res))
            {
                self.purge_page(&res)?;
            }
            let page = Some((&resource, page_bytes));
            if let Some(lease) = scan {
                if let Some(current) = self.store.final_len(&res)
                    && current != page_bytes
                {
                    return Err(CacheError::DiskPage);
                }
                let held = lease.get_or_init(|| {
                    let active = self.activate(k, page).ok()?;
                    Some(active)
                });
                if held.is_none() {
                    return Err(CacheError::DiskPage);
                }
            }
            let _lease = match self.retention {
                DiskRetentionPolicy::Ephemeral => {
                    self.active_root(k)?.ok_or(CacheError::DiskPage)?
                }
                DiskRetentionPolicy::QuotaLru => self.activate(k, page)?,
            };
            if scan.is_some() && self.store.final_len(&res).is_some() {
                return if self.matches_page(&res, page_bytes, &hdr[..hlen])? {
                    Ok(())
                } else {
                    Err(CacheError::DiskPage)
                };
            }
            if self.committed(&res, page_bytes, &hdr[..hlen])? {
                return Ok(());
            }
            if !dp(self.store.make_room(&res, page_bytes))? {
                return Err(CacheError::DiskPage);
            }
            let AcquisitionResult::Pending(w) = dp(self.store.acquire_resource(&res, None))? else {
                return Err(CacheError::DiskPage);
            };
            dp(w.write_at(0, &hdr[..hlen]))?;
            let mut offset = hlen;
            let mut bytes = [0_u8; consts::CHUNK_BYTES];
            for block in samples.chunks(bytes.len() / codec.width) {
                for (s, chunk) in block.iter().zip(bytes.chunks_exact_mut(codec.width)) {
                    (codec.encode)(*s, chunk);
                }
                let n = block.len() * codec.width;
                dp(w.write_at(to_u64(offset)?, &bytes[..n]))?;
                offset += n;
            }
            packets.write_records(|bytes| {
                dp(w.write_at(to_u64(offset)?, bytes))?;
                offset += bytes.len();
                Ok(())
            })?;
            dp(w.commit(Some(page_bytes)))?;
            if self.state != QuarantineState::Open {
                self.verified.insert(res);
            }
            Ok(())
        })();
        result.map_or(SpillStatus::Unavailable, |()| SpillStatus::Stored)
    }
}
