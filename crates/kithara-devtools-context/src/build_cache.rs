mod admission;
use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io,
    io::ErrorKind,
    path::{Path, PathBuf},
    process,
    time::{Duration, SystemTime},
};

pub use admission::Reclamation;
use anyhow::{Context, Result, bail, ensure};
use fs4::TryLockError;
use tempfile::NamedTempFile;
use tracing::{info, warn};

use crate::{lease, lock::FileLock};

#[derive(Clone, Copy, Debug)]
pub struct CargoLocks {
    pub name: &'static str,
    pub depth: usize,
}

#[derive(Clone, Copy, Debug)]
pub struct BuildCache {
    pub poll: Duration,
    pub protocol: lease::Protocol<'static>,
    pub lease_file: &'static str,
    pub heartbeat: &'static str,
    pub heartbeat_max_age: Duration,
    pub lease_depth: usize,
    pub locks: CargoLocks,
    pub evicting_prefix: &'static str,
    pub apple_derived_data_dir: &'static str,
    pub ios_build_retention_marker: &'static str,
    pub ios_build_retention: Duration,
    pub build_alias: &'static str,
    pub xtask_build: &'static str,
}

#[derive(Debug)]
pub struct Usage {
    pub logical_bytes: u64,
    pub protected_bytes: u64,
    pub reclaimable_bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CacheEntry {
    path: PathBuf,
    size_bytes: u64,
    logical_bytes: u64,
    used: SystemTime,
}

struct CacheContents {
    entries: Vec<CacheEntry>,
    held: Vec<CacheEntry>,
}

fn eviction_order(mut entries: Vec<CacheEntry>) -> Vec<CacheEntry> {
    entries.sort_by(|left, right| {
        left.used
            .cmp(&right.used)
            .then_with(|| left.path.cmp(&right.path))
    });
    entries
}

fn sum_entry_u64(entries: &[CacheEntry], field: fn(&CacheEntry) -> u64) -> u64 {
    entries.iter().map(field).fold(0_u64, u64::saturating_add)
}

fn total_bytes(entries: &[CacheEntry]) -> u64 {
    sum_entry_u64(entries, |entry| entry.size_bytes)
}

fn total_logical_bytes(entries: &[CacheEntry]) -> u64 {
    sum_entry_u64(entries, |entry| entry.logical_bytes)
}

fn still_there<T>(found: io::Result<T>) -> io::Result<Option<T>> {
    match found {
        Ok(found) => Ok(Some(found)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
}

fn directory_sizes(path: &Path) -> Result<(u64, u64)> {
    let Some(metadata) = still_there(fs::symlink_metadata(path))
        .with_context(|| format!("reading build cache metadata for {}", path.display()))?
    else {
        return Ok((0, 0));
    };
    let mut physical = allocated::bytes(&metadata);
    let mut logical = metadata.len();
    if !metadata.file_type().is_dir() {
        return Ok((physical, logical));
    }
    let Some(listing) = still_there(fs::read_dir(path))
        .with_context(|| format!("reading build cache directory {}", path.display()))?
    else {
        return Ok((physical, logical));
    };
    for entry in listing {
        let entry =
            entry.with_context(|| format!("reading an entry in build cache {}", path.display()))?;
        let (entry_physical, entry_logical) = directory_sizes(&entry.path())?;
        physical = physical.saturating_add(entry_physical);
        logical = logical.saturating_add(entry_logical);
    }
    Ok((physical, logical))
}

#[cfg(unix)]
mod allocated {
    use std::{fs, os::unix::fs::MetadataExt};

    pub(super) fn bytes(metadata: &fs::Metadata) -> u64 {
        metadata.blocks().saturating_mul(512)
    }
}

#[cfg(not(unix))]
mod allocated {
    use std::fs;

    pub(super) fn bytes(metadata: &fs::Metadata) -> u64 {
        metadata.len()
    }
}

fn lock_is_held(path: &Path) -> bool {
    !matches!(try_hold(path), Ok(Hold::Absent | Hold::Taken(_)))
}

enum Hold {
    Absent,
    Busy,
    Taken(FileLock),
}

fn try_hold(path: &Path) -> Result<Hold> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Hold::Absent),
        Err(error) => return Err(error).with_context(|| format!("opening {}", path.display())),
    };
    match FileLock::try_exclusive(file) {
        Ok(lock) => Ok(Hold::Taken(lock)),
        Err(TryLockError::WouldBlock) => Ok(Hold::Busy),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking {}", path.display()))
        }
    }
}

#[must_use]
pub fn lock_beside(entry: &Path) -> PathBuf {
    let mut lock = entry.as_os_str().to_owned();
    lock.push(".lock");
    PathBuf::from(lock)
}

fn levels(entry: &Path, depth: usize) -> Result<Vec<PathBuf>> {
    let mut found = vec![entry.to_path_buf()];
    let mut level = 0..1;
    for _ in 0..depth {
        let start = found.len();
        for index in level {
            let dir = found[index].clone();
            let Some(listing) = still_there(fs::read_dir(&dir))
                .with_context(|| format!("reading build cache {}", dir.display()))?
            else {
                continue;
            };
            for child in listing {
                let child = child.with_context(|| {
                    format!("reading an entry in build cache {}", dir.display())
                })?;
                if child
                    .file_type()
                    .with_context(|| format!("reading the type of {}", child.path().display()))?
                    .is_dir()
                {
                    found.push(child.path());
                }
            }
        }
        level = start..found.len();
    }
    Ok(found)
}

impl CargoLocks {
    /// # Errors
    /// Returns an error if a profile or lock cannot be read.
    pub fn hold_cargo_locks(&self, entry: &Path) -> Result<Option<Vec<FileLock>>> {
        let mut held = Vec::new();
        for dir in levels(entry, self.depth)? {
            match try_hold(&dir.join(self.name))? {
                Hold::Busy => return Ok(None),
                Hold::Absent => {}
                Hold::Taken(lock) => held.push(lock),
            }
        }
        Ok(Some(held))
    }
}

impl BuildCache {
    #[must_use]
    pub fn apple_derived_data_beside(&self, entry: &Path) -> Option<PathBuf> {
        let parent = entry.parent()?;
        let name = entry.file_name()?;
        let mut sibling = name.to_os_string();
        sibling.push(".");
        sibling.push(self.apple_derived_data_dir);
        Some(parent.join(sibling))
    }

    pub(crate) fn aside(&self, entry: &Path) -> Result<PathBuf> {
        let (Some(root), Some(name)) = (entry.parent(), entry.file_name()) else {
            bail!("build directory {} names no root", entry.display());
        };
        let at = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .context("reading the clock")?
            .as_nanos();
        let mut aside = OsString::from(self.evicting_prefix);
        aside.push(name);
        aside.push(format!("-{}-{at}", process::id()));
        Ok(root.join(aside))
    }

    /// # Errors
    /// Returns an error if a workspace directory cannot be read.
    pub fn build_roots(&self, root: &Path) -> Result<Vec<PathBuf>> {
        let metadata = still_there(fs::symlink_metadata(root))
            .with_context(|| format!("reading CI workspace metadata for {}", root.display()))?;
        if !metadata.is_some_and(|metadata| metadata.file_type().is_dir()) {
            return Ok(Vec::new());
        }

        let mut pending = vec![root.to_path_buf()];
        let mut roots = Vec::new();
        while let Some(directory) = pending.pop() {
            if self.is_leased_cargo_target(&directory) {
                roots.push(directory);
                continue;
            }
            let checkout = directory.join("Cargo.toml").is_file();
            if !checkout && self.holds_a_build(&directory) {
                roots.push(directory);
                continue;
            }
            let entries = fs::read_dir(&directory).with_context(|| {
                format!("reading CI workspace directory {}", directory.display())
            })?;
            for entry in entries {
                let entry = entry.with_context(|| {
                    format!(
                        "reading an entry in CI workspace directory {}",
                        directory.display()
                    )
                })?;
                let path = entry.path();
                if checkout && !self.is_leased_cargo_target(&path) {
                    continue;
                }
                if is_hidden(&path) && !self.holds_a_build(&path) {
                    continue;
                }
                let metadata = fs::symlink_metadata(&path).with_context(|| {
                    format!("reading CI workspace metadata for {}", path.display())
                })?;
                if metadata.file_type().is_dir() {
                    pending.push(path);
                }
            }
        }
        roots.sort();
        Ok(roots)
    }

    fn candidate_entries(
        &self,
        target_dir: &Path,
        preserved_roots: &[PathBuf],
    ) -> Result<CacheContents> {
        if target_dir.parent().is_none() || !target_dir.is_absolute() {
            bail!(
                "refusing to inspect unsafe build cache path {}",
                target_dir.display()
            );
        }
        let mut contents = CacheContents {
            entries: Vec::new(),
            held: Vec::new(),
        };
        let Some(metadata) = still_there(fs::symlink_metadata(target_dir)).with_context(|| {
            format!("reading build cache metadata for {}", target_dir.display())
        })?
        else {
            return Ok(contents);
        };
        if !metadata.file_type().is_dir() {
            bail!(
                "build cache path is not a directory: {}",
                target_dir.display()
            );
        }
        let preserves = |directory: &Path| {
            preserved_roots
                .iter()
                .any(|root| root.starts_with(directory))
        };
        if preserves(target_dir)
            && (lock_is_held(&target_dir.join(self.lease_file))
                || self.heartbeat_is_fresh(&target_dir.join(self.heartbeat)))
        {
            let (entry, _) = self.inspect_entry(target_dir.to_path_buf())?;
            return Ok(CacheContents {
                entries: Vec::new(),
                held: vec![entry],
            });
        }
        if !preserves(target_dir) && self.is_leased_cargo_target(target_dir) {
            let (entry, held) = self.inspect_entry(target_dir.to_path_buf())?;
            return Ok(if held {
                CacheContents {
                    entries: Vec::new(),
                    held: vec![entry],
                }
            } else {
                CacheContents {
                    entries: vec![entry],
                    held: Vec::new(),
                }
            });
        }
        let Some(listing) = still_there(fs::read_dir(target_dir))
            .with_context(|| format!("reading build cache {}", target_dir.display()))?
        else {
            return Ok(contents);
        };
        for entry in listing {
            let entry = entry.with_context(|| {
                format!("reading an entry in build cache {}", target_dir.display())
            })?;
            let path = entry.path();
            let Some(metadata) = still_there(fs::symlink_metadata(&path))
                .with_context(|| format!("reading build cache metadata for {}", path.display()))?
            else {
                continue;
            };
            if !metadata.file_type().is_dir() {
                continue;
            }
            if preserves(&path) {
                let nested = self.candidate_entries(&path, preserved_roots)?;
                contents.entries.extend(nested.entries);
                contents.held.extend(nested.held);
                continue;
            }
            if self.path_evicting(&path) {
                if let Err(error) = self.remove_leftover(&path) {
                    warn!(path = %path.display(), "{error:#}; it waits for a later pass");
                }
                continue;
            }
            if is_hidden(&path) {
                continue;
            }
            let (entry, held) = self.inspect_entry(path)?;
            if held {
                contents.held.push(entry);
            } else {
                contents.entries.push(entry);
            }
        }
        Ok(contents)
    }

    fn cargo_slot(&self, entry: &Path) -> PathBuf {
        let suffix = format!(".{}", self.apple_derived_data_dir);
        entry
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|name| name.strip_suffix(&suffix))
            .filter(|name| !name.is_empty())
            .map_or_else(|| entry.to_path_buf(), |name| entry.with_file_name(name))
    }

    fn collect(
        &self,
        target_dirs: &[PathBuf],
        preserved_roots: &[PathBuf],
    ) -> Result<(Vec<CacheEntry>, Vec<CacheEntry>)> {
        let mut target_dirs = target_dirs.to_vec();
        target_dirs.sort();
        let mut candidates = Vec::new();
        let mut held = Vec::new();
        for target_dir in &target_dirs {
            let contents = self.candidate_entries(target_dir, preserved_roots)?;
            let held_bytes = total_bytes(&contents.held);
            if held_bytes > 0 {
                info!(
                    path = %target_dir.display(),
                    held_bytes,
                    "keeping live or retained build directories"
                );
            }
            candidates.extend(contents.entries);
            held.extend(contents.held);
        }
        Ok((candidates, held))
    }

    /// # Errors
    /// Returns a scan error before eviction if a root cannot be measured.
    pub fn enforce_budget_preserving(
        &self,
        target_dirs: &[PathBuf],
        budget_bytes: u64,
        preserved_roots: &[PathBuf],
    ) -> Result<Usage> {
        let (candidates, held) = self.collect(target_dirs, preserved_roots)?;
        let accounting = Usage {
            logical_bytes: total_logical_bytes(&candidates)
                .saturating_add(total_logical_bytes(&held)),
            protected_bytes: total_bytes(&held),
            reclaimable_bytes: total_bytes(&candidates),
        };
        self.evict_to_budget(candidates, accounting.protected_bytes, budget_bytes);
        Ok(accounting)
    }

    fn evict(&self, entry: &CacheEntry) -> Result<u64> {
        let slot = self.cargo_slot(&entry.path);
        let _slot = match try_hold(&lock_beside(&slot))? {
            Hold::Busy => {
                info!(
                    path = %entry.path.display(),
                    "keeping the lane slot a job took after the scan"
                );
                return Ok(0);
            }
            Hold::Absent => None,
            Hold::Taken(lock) => Some(lock),
        };
        let Some(_eviction) = self.fence_entry(&entry.path)? else {
            return Ok(0);
        };
        if self.ios_build_is_retained(&slot)? {
            info!(
                path = %entry.path.display(),
                "keeping the published iOS build for its consumer"
            );
            return Ok(0);
        }
        let Some(_cargo) = self.locks.hold_cargo_locks(&entry.path)? else {
            info!(
                path = %entry.path.display(),
                "keeping the build directory Cargo started building in after the scan"
            );
            return Ok(0);
        };
        if self.taken_below(&entry.path)? {
            info!(
                path = %entry.path.display(),
                "keeping the build directory a job took after the scan"
            );
            return Ok(0);
        }
        let aside = self.aside(&entry.path)?;
        fs::rename(&entry.path, &aside).with_context(|| {
            format!(
                "moving build directory {} aside to {}",
                entry.path.display(),
                aside.display()
            )
        })?;
        info!(path = %entry.path.display(), bytes = entry.size_bytes, "evicting build cache");
        self.remove_aside(&aside)?;
        Ok(entry.size_bytes)
    }

    fn evict_to_budget(
        &self,
        candidates: Vec<CacheEntry>,
        held_bytes: u64,
        budget_bytes: u64,
    ) -> u64 {
        let candidate_bytes = total_bytes(&candidates);
        let bytes_before = candidate_bytes.saturating_add(held_bytes);
        let bytes_needed = candidate_bytes.saturating_sub(budget_bytes.saturating_sub(held_bytes));
        let mut bytes_freed = 0_u64;
        for entry in eviction_order(candidates) {
            if bytes_freed >= bytes_needed {
                break;
            }
            match self.evict(&entry) {
                Ok(bytes) => bytes_freed = bytes_freed.saturating_add(bytes),
                Err(error) => warn!(
                    path = %entry.path.display(),
                    "{error:#}; the build directory waits for a later pass"
                ),
            }
        }
        info!(
            bytes_before,
            bytes_freed, held_bytes, budget_bytes, "build cache budget enforced"
        );
        bytes_freed
    }

    fn fence_entry(&self, path: &Path) -> Result<Option<lease::Eviction>> {
        match self.protocol.evict(path) {
            Ok(None) => {
                info!(path = %path.display(), "keeping the build directory a job took after the scan");
                Ok(None)
            }
            Ok(eviction) => Ok(eviction),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => {
                Err(error).with_context(|| format!("fencing build directory {}", path.display()))
            }
        }
    }

    fn heartbeat_is_fresh(&self, path: &Path) -> bool {
        let Ok(modified) = fs::metadata(path).and_then(|metadata| metadata.modified()) else {
            return false;
        };
        SystemTime::now()
            .duration_since(modified)
            .map_or(true, |age| age <= self.heartbeat_max_age)
    }

    fn holds_a_build(&self, directory: &Path) -> bool {
        [self.build_alias, self.xtask_build]
            .iter()
            .any(|name| fs::symlink_metadata(directory.join(name)).is_ok())
    }

    fn inspect_entry(&self, path: PathBuf) -> Result<(CacheEntry, bool)> {
        let mut used = SystemTime::UNIX_EPOCH;
        let slot = self.cargo_slot(&path);
        let retained = match self.ios_build_is_retained(&slot) {
            Ok(retained) => retained,
            Err(error) => {
                warn!(
                    path = %path.display(),
                    "{error:#}; keeping the build and continuing with unrelated roots"
                );
                true
            }
        };
        let mut held = lock_is_held(&lock_beside(&slot)) || retained;
        for dir in levels(&path, self.lease_depth)? {
            for mark in [self.lease_file, self.heartbeat] {
                let mark = dir.join(mark);
                if let Some(found) = still_there(fs::metadata(&mark))
                    .with_context(|| format!("reading {}", mark.display()))?
                {
                    let date = found
                        .modified()
                        .with_context(|| format!("reading the date of {}", mark.display()))?;
                    used = used.max(date);
                }
            }
            held = held
                || lock_is_held(&dir.join(self.lease_file))
                || self.heartbeat_is_fresh(&dir.join(self.heartbeat));
        }
        held = held
            || levels(&path, self.locks.depth)?
                .iter()
                .any(|dir| lock_is_held(&dir.join(self.locks.name)));
        let (size_bytes, logical_bytes) = directory_sizes(&path)?;
        let entry = CacheEntry {
            path,
            size_bytes,
            logical_bytes,
            used,
        };
        Ok((entry, held))
    }

    fn ios_build_is_retained(&self, slot: &Path) -> Result<bool> {
        let marker = slot.join(self.ios_build_retention_marker);
        let Some(metadata) = still_there(fs::symlink_metadata(&marker))
            .with_context(|| format!("inspect iOS build retention {}", marker.display()))?
        else {
            return Ok(false);
        };
        ensure!(
            metadata.file_type().is_file(),
            "iOS build retention is not a regular file: {}",
            marker.display()
        );
        let published = metadata
            .modified()
            .with_context(|| format!("read iOS build retention time {}", marker.display()))?;
        Ok(SystemTime::now()
            .duration_since(published)
            .map_or(true, |age| age <= self.ios_build_retention))
    }

    fn is_leased_cargo_target(&self, directory: &Path) -> bool {
        fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.file_type().is_dir())
            && !directory.join("Cargo.toml").exists()
            && !self.holds_a_build(directory)
            && [".rustc_info.json", self.lease_file].iter().all(|name| {
                fs::symlink_metadata(directory.join(name))
                    .is_ok_and(|metadata| metadata.file_type().is_file())
            })
    }

    #[must_use]
    pub(crate) fn path_evicting(&self, path: &Path) -> bool {
        path.file_name().is_some_and(|name| {
            name.as_encoded_bytes()
                .starts_with(self.evicting_prefix.as_bytes())
        })
    }

    /// # Errors
    /// Returns a scan error if a root cannot be measured.
    pub fn reclaim_at_least(&self, target_dirs: &[PathBuf], bytes_needed: u64) -> Result<()> {
        let (candidates, held) = self.collect(target_dirs, &[])?;
        let held_bytes = total_bytes(&held);
        let keep = total_bytes(&candidates).saturating_sub(bytes_needed);
        let freed = self.evict_to_budget(candidates, held_bytes, keep.saturating_add(held_bytes));
        let shortfall = bytes_needed.saturating_sub(freed);
        if shortfall > 0 {
            let keep = held_bytes.saturating_sub(shortfall);
            self.evict_to_budget(held, 0, keep);
        }
        Ok(())
    }

    /// # Errors
    /// Returns an error if the slot cannot be resolved or its marker cannot be removed.
    pub fn release_ios_build(&self, target: &Path) -> Result<()> {
        let slot = fs::canonicalize(target)
            .with_context(|| format!("resolve consumed iOS build {}", target.display()))?;
        let marker = slot.join(self.ios_build_retention_marker);
        still_there(fs::remove_file(&marker))
            .with_context(|| format!("release iOS build retention {}", marker.display()))?;
        Ok(())
    }

    fn remove_aside(&self, aside: &Path) -> Result<()> {
        let listing = fs::read_dir(aside)
            .with_context(|| format!("reading build cache {}", aside.display()))?;
        for child in listing {
            let child = child
                .with_context(|| format!("reading an entry in build cache {}", aside.display()))?;
            if child.file_name() == self.lease_file {
                continue;
            }
            let path = child.path();
            let removed = if child.file_type()?.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            removed.with_context(|| format!("removing build cache {}", path.display()))?;
        }
        still_there(fs::remove_file(aside.join(self.lease_file)))
            .with_context(|| format!("removing the lease of {}", aside.display()))?;
        still_there(fs::remove_dir(aside))
            .with_context(|| format!("removing build cache {}", aside.display()))?;
        Ok(())
    }

    fn remove_leftover(&self, aside: &Path) -> Result<()> {
        let lease_file = aside.join(self.lease_file);
        let file = match OpenOptions::new().read(true).write(true).open(&lease_file) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                still_there(fs::remove_dir_all(aside))
                    .with_context(|| format!("removing build cache {}", aside.display()))?;
                return Ok(());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("opening {}", lease_file.display()));
            }
        };
        match FileLock::try_exclusive(file) {
            Ok(_eviction) => self.remove_aside(aside),
            Err(TryLockError::WouldBlock) => Ok(()),
            Err(TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("locking {}", lease_file.display()))
            }
        }
    }

    /// # Errors
    /// Returns an error if the retention marker cannot be published.
    pub fn retain_ios_build(&self, target: &Path) -> Result<()> {
        let slot = fs::canonicalize(target)
            .with_context(|| format!("resolve published iOS build {}", target.display()))?;
        let marker = slot.join(self.ios_build_retention_marker);
        NamedTempFile::new_in(&slot)
            .with_context(|| format!("stage iOS build retention in {}", slot.display()))?
            .persist(&marker)
            .with_context(|| format!("publish iOS build retention {}", marker.display()))?;
        Ok(())
    }

    fn taken_below(&self, entry: &Path) -> Result<bool> {
        let levels = levels(entry, self.lease_depth)?;
        Ok(levels
            .iter()
            .any(|dir| self.heartbeat_is_fresh(&dir.join(self.heartbeat)))
            || levels[1..]
                .iter()
                .any(|dir| lock_is_held(&dir.join(self.lease_file))))
    }
}

#[cfg(test)]
pub(crate) mod tests;
