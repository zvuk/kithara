#![forbid(unsafe_code)]

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};

use kithara_platform::sync::Arc;
use mmap_io::{MemoryMappedFile, MmapMode::ReadOnly};

use crate::{
    StorageError, StorageResult,
    backend::{
        mmap::driver::{MmapDriver, MmapState},
        traits::DriverIo,
    },
    resource::OpenMode,
};

impl DriverIo for MmapDriver {
    /// A re-download writes the new generation to a temp file so it never aliases the
    /// still-published committed snapshot; commit drops that map and renames the temp file over the
    /// canonical path. The read-only reopen shares the page cache with the dropped writable map, so
    /// it sees the new generation without `msync`; Windows flushes the view first. Durability
    /// belongs to the caller's barrier.
    fn commit(&self, final_len: Option<u64>) -> StorageResult<()> {
        self.retired.lock().collect();
        let mut mmap_guard = self.mmap.lock();
        let mut displaced = None;

        let rewrite_temp: Option<PathBuf> = match &*mmap_guard {
            MmapState::Active(_, Some(p)) | MmapState::Pending(_, Some(p)) => Some(p.to_path_buf()),
            _ => None,
        };

        if let Some(len) = final_len {
            if len > 0 {
                platform::Platform::flush_rewrite(&mmap_guard, rewrite_temp.is_some())?;

                self.prepare(&mut mmap_guard, Some(len))?;

                if let MmapState::Pending(f, _) = &*mmap_guard {
                    let file_len = f.metadata()?.len();
                    if file_len > len {
                        f.set_len(len)
                            .map_err(|e| StorageError::Failed(format!("truncate: {e}")))?;
                    }
                }

                displaced = self.publish(&mut mmap_guard)?;
            } else {
                displaced = self.commit_empty(&mut mmap_guard, rewrite_temp.as_deref())?;
            }
        } else {
            let active = matches!(*mmap_guard, MmapState::Active(..) | MmapState::Pending(..));
            if active {
                platform::Platform::flush_rewrite(&mmap_guard, rewrite_temp.is_some())?;
                self.prepare(&mut mmap_guard, None)?;
                displaced = self.publish(&mut mmap_guard)?;
            }
        }

        drop(mmap_guard);
        if let Some(displaced) = displaced {
            self.retired.lock().retire(displaced);
        }
        Ok(())
    }

    fn committed_len(&self) -> Option<u64> {
        self.committed.load().as_ref().map(|m| m.len())
    }

    fn path(&self) -> Option<&Path> {
        Some(&self.config.path)
    }

    /// Leaves an already-active mapping alone as long as its file still exists; otherwise
    /// re-downloads into a fresh temp file, dropping any stale temp a cancelled rewrite left, while
    /// keeping the committed snapshot published so in-flight readers keep serving the prior
    /// generation zero-copy.
    fn reactivate(&self) -> StorageResult<()> {
        let mut mmap_guard = self.mmap.lock();

        match &*mmap_guard {
            MmapState::Active(active, _) if active.path().exists() => {}
            _ => {
                let file = self.rewrite_temp()?;
                let rw = MemoryMappedFile::create_rw(&file, self.config.initial_len)?;
                *mmap_guard = MmapState::Active(rw, Some(file));
            }
        }

        drop(mmap_guard);
        Ok(())
    }

    fn read_at(&self, offset: u64, buf: &mut [u8], _effective_len: u64) -> StorageResult<usize> {
        {
            let mmap_guard = self.mmap.lock();
            if let Some(mmap) = mmap_guard.as_readable() {
                mmap.read_into(offset, buf)?;
            } else if matches!(*mmap_guard, MmapState::Pending(..)) {
                drop(mmap_guard);
                return Err(StorageError::Failed("unmapped rewrite".to_owned()));
            }
        }
        Ok(buf.len())
    }

    fn read_committed(&self, offset: u64, buf: &mut [u8]) -> StorageResult<Option<usize>> {
        let snapshot = self.committed.load();
        let Some(mmap) = snapshot.as_ref() else {
            return Ok(None);
        };

        let len = mmap.len();
        if offset >= len {
            return Ok(Some(0));
        }

        let buf_len = u64::try_from(buf.len()).map_err(|err| {
            StorageError::Failed(format!(
                "mmap read_committed: buf len {} does not fit u64: {err}",
                buf.len()
            ))
        })?;
        let to_read = usize::try_from((len - offset).min(buf_len)).map_err(|err| {
            StorageError::Failed(format!(
                "mmap read_committed: read count does not fit usize: {err}"
            ))
        })?;
        mmap.read_into(offset, &mut buf[..to_read])?;
        Ok(Some(to_read))
    }

    fn release_backing(&self, final_len: Option<u64>) -> StorageResult<()> {
        let mut mmap_guard = self.mmap.lock();
        platform::Platform::schedule_release_flush(&mmap_guard, final_len)?;
        let displaced = self.committed.swap(None);
        *mmap_guard = MmapState::Empty;
        drop(mmap_guard);
        let mut retired = self.retired.lock();
        if let Some(displaced) = displaced {
            retired.retire(displaced);
        }
        retired.collect();
        drop(retired);
        Ok(())
    }

    fn storage_len(&self) -> u64 {
        let mmap_guard = self.mmap.lock();
        mmap_guard.len()
    }

    fn write_at(&self, offset: u64, data: &[u8], committed: bool) -> StorageResult<()> {
        let end = offset + data.len() as u64;
        self.retired.lock().collect();
        let mut mmap_guard = self.mmap.lock();
        let mut displaced = None;
        let result = (|| {
            if committed {
                match (&*mmap_guard, self.config.mode) {
                    (MmapState::Committed(_), OpenMode::ReadWrite) => {
                        let file = self.rewrite_temp()?;
                        fs::copy(&self.config.path, &file)?;
                        let rw = MemoryMappedFile::open_rw(&file)?;
                        displaced = self.committed.swap(None);
                        *mmap_guard = MmapState::Active(rw, Some(file));
                    }
                    (MmapState::Active(..), _)
                    | (MmapState::Empty, OpenMode::Auto | OpenMode::ReadWrite) => {}
                    _ => {
                        return Err(StorageError::Failed(
                            "cannot write to committed resource".to_string(),
                        ));
                    }
                }
            }

            if matches!(*mmap_guard, MmapState::Empty) {
                let size = end.max(self.config.initial_len);
                let mmap = MemoryMappedFile::create_rw(&self.config.path, size)?;
                *mmap_guard = MmapState::Active(mmap, None);
            }

            let Some(mmap) = mmap_guard.as_readable() else {
                return Err(StorageError::Failed(
                    "cannot write to committed resource".to_string(),
                ));
            };
            if end > mmap.len() {
                let new_size = end.max(mmap.len() * self.config.growth_factor);
                mmap.resize(new_size)?;
            }

            mmap.update_region(offset, data)?;
            Ok(())
        })();
        drop(mmap_guard);
        if let Some(displaced) = displaced {
            self.retired.lock().retire(displaced);
        }
        result
    }
}

impl MmapDriver {
    fn commit_empty(
        &self,
        mmap: &mut MmapState,
        rewrite_temp: Option<&Path>,
    ) -> StorageResult<Option<Arc<MemoryMappedFile>>> {
        let parent =
            self.config.path.parent().ok_or_else(|| {
                StorageError::Failed("empty commit path has no parent".to_owned())
            })?;
        let generation = tempfile::tempdir_in(parent)?;
        let empty = generation.path().join("empty");
        File::create(&empty)?;
        platform::Platform::unmap_for_replace(self, mmap)?;
        platform::replace_file(self, || {
            fs::rename(&empty, &self.config.path).map_err(Into::into)
        })?;
        let displaced = self.committed.swap(None);
        *mmap = MmapState::Empty;
        if let Some(temp) = rewrite_temp {
            let _ = fs::remove_file(temp);
        }
        Ok(displaced)
    }

    fn publish(&self, state: &mut MmapState) -> StorageResult<Option<Arc<MemoryMappedFile>>> {
        let replacing = matches!(state, MmapState::Pending(_, Some(_)));
        let mut publish = || {
            let MmapState::Pending(file, temp) = state else {
                unreachable!("commit unmapped the driver")
            };
            let file = file.try_clone()?;
            if let Some(path) = temp.take() {
                path.persist(&self.config.path).map_err(|error| {
                    *temp = Some(error.path);
                    StorageError::from(error.error)
                })?;
            }
            let arc =
                MemoryMappedFile::from_file(file, ReadOnly, &self.config.path).map(Arc::new)?;
            *state = MmapState::Committed(Arc::clone(&arc));
            Ok(self.committed.swap(Some(arc)))
        };
        if replacing {
            platform::replace_file(self, publish)
        } else {
            publish()
        }
    }

    fn prepare(&self, state: &mut MmapState, len: Option<u64>) -> StorageResult<()> {
        *state = match std::mem::replace(state, MmapState::Empty) {
            MmapState::Active(m, p) => MmapState::Pending(m.unmap().expect("unique active map"), p),
            pending @ MmapState::Pending(..) => pending,
            MmapState::Empty if len == Some(0) => MmapState::Empty,
            _ => MmapState::Pending(File::open(&self.config.path)?, None),
        };
        Ok(())
    }

    fn rewrite_temp(&self) -> StorageResult<tempfile::TempPath> {
        let parent = self.config.path.parent();
        let parent = parent.ok_or_else(|| StorageError::Failed("rewrite needs parent".into()))?;
        Ok(tempfile::NamedTempFile::new_in(parent)?.into_temp_path())
    }
}

trait MmapPlatformOps {
    fn flush_rewrite(state: &MmapState, rewriting: bool) -> StorageResult<()>;
    fn unmap_for_replace(driver: &MmapDriver, state: &mut MmapState) -> StorageResult<()>;
    fn schedule_release_flush(state: &MmapState, final_len: Option<u64>) -> StorageResult<()>;
}

/// A rename leaves a live mapping on the old file, and the page cache carries
/// every write. A mapping needs no step around a replace or a drop.
#[cfg(not(windows))]
mod platform {
    use super::{MmapDriver, MmapPlatformOps, MmapState, StorageResult};

    pub(super) struct Platform;

    impl MmapPlatformOps for Platform {
        /// Does nothing. The page cache carries the writes of a re-download.
        fn flush_rewrite(_: &MmapState, _: bool) -> StorageResult<()> {
            Ok(())
        }

        /// Does nothing. A mapped file can be replaced.
        fn unmap_for_replace(_: &MmapDriver, _: &mut MmapState) -> StorageResult<()> {
            Ok(())
        }

        /// Does nothing. The page cache carries the writes of the active view.
        fn schedule_release_flush(_: &MmapState, _: Option<u64>) -> StorageResult<()> {
            Ok(())
        }
    }

    /// Replaces the canonical path. No mapping holds the path, so the driver
    /// collects retired mappings and runs the replace.
    pub(super) fn replace_file<T>(
        driver: &MmapDriver,
        replace: impl FnOnce() -> StorageResult<T>,
    ) -> StorageResult<T> {
        driver.retired.lock().collect();
        replace()
    }
}

/// Windows keeps a file open while a mapping holds it, and it writes a dirty
/// view back only on request. The driver flushes a mapping before a replace
/// of its file and releases it, so the replace can go through. The committed
/// snapshot waits on a private copy during the replace.
#[cfg(windows)]
mod platform {
    use std::io;

    use kithara_platform::sync::Arc;
    use mmap_io::{MemoryMappedFile, MmapMode::ReadOnly};

    use super::{MmapDriver, MmapPlatformOps, MmapState, StorageResult};

    pub(super) struct Platform;

    impl MmapPlatformOps for Platform {
        /// Writes the dirty pages of a re-download to its file before the driver
        /// drops the map and renames the file onto the canonical path.
        fn flush_rewrite(state: &MmapState, rewriting: bool) -> StorageResult<()> {
            if rewriting && let Some(map) = state.as_readable() {
                map.flush()?;
            }
            Ok(())
        }

        /// Releases the active mapping before an empty file moves onto the
        /// canonical path. Windows refuses the replace while the file is mapped.
        fn unmap_for_replace(driver: &MmapDriver, state: &mut MmapState) -> StorageResult<()> {
            driver.prepare(state, Some(0))
        }

        /// Writes the dirty pages of the active view back before the driver drops
        /// it. A final length shorter than the view limits the write to that
        /// range.
        fn schedule_release_flush(state: &MmapState, final_len: Option<u64>) -> StorageResult<()> {
            if let MmapState::Active(map, _) = state {
                match final_len.filter(|len| *len < map.len()) {
                    Some(len) => map.schedule_flush_range(0, len)?,
                    None => map.schedule_flush()?,
                }
            }
            Ok(())
        }
    }

    /// Replaces the canonical path. Windows refuses the replace while the
    /// committed mapping holds the path, so the snapshot waits on a private
    /// copy until publication completes and returns if replacement or remapping fails.
    pub(super) fn replace_file<T>(
        driver: &MmapDriver,
        replace: impl FnOnce() -> StorageResult<T>,
    ) -> StorageResult<T> {
        let previous = if let Some(old) = &*driver.committed.load() {
            let mut copy = tempfile::tempfile()?;
            io::copy(&mut old.reader(), &mut copy)?;
            let map = MemoryMappedFile::from_file(copy, ReadOnly, "<snapshot>").map(Arc::new)?;
            if let Some(old) = driver.committed.swap(None) {
                driver.retired.lock().retire(old);
            }
            Some(map)
        } else {
            None
        };
        driver.retired.lock().collect();
        let result = replace();
        if result.is_err() {
            driver.committed.store(previous);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    mod kithara {
        pub(crate) use kithara_test_macros::test;
    }

    use std::fs;

    use crate::backend::{
        mmap::driver::{MmapDriver, MmapOptions, MmapState},
        traits::{Driver, DriverIo},
    };

    #[kithara::test]
    fn failed_remap_after_persist_restores_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remap.dat");
        let (driver, _) = MmapDriver::open(MmapOptions::for_path(path.clone()).build()).unwrap();
        driver.write_at(0, b"first", false).unwrap();
        driver.commit(Some(5)).unwrap();
        driver.reactivate().unwrap();
        driver.write_at(0, b"other", false).unwrap();
        let mut state = driver.mmap.lock();
        state.as_readable().unwrap().flush().unwrap();
        driver.prepare(&mut state, Some(5)).unwrap();
        let MmapState::Pending(file, Some(temp)) = &mut *state else {
            panic!("rewrite must be pending");
        };
        // Persist can use this handle, but a read-only remap cannot.
        *file = fs::OpenOptions::new().write(true).open(temp).unwrap();
        drop(state);

        assert!(driver.commit(Some(5)).is_err());

        assert_eq!(fs::read(&path).unwrap(), b"other");
        assert!(matches!(*driver.mmap.lock(), MmapState::Pending(_, None)));
        let mut bytes = [0; 5];
        assert_eq!(driver.committed_len(), Some(5));
        assert_eq!(driver.read_committed(0, &mut bytes).unwrap(), Some(5));
        assert_eq!(&bytes, b"first");

        *driver.mmap.lock() = MmapState::Pending(fs::File::open(&path).unwrap(), None);
        driver.commit(Some(5)).unwrap();
        assert_eq!(driver.read_committed(0, &mut bytes).unwrap(), Some(5));
        assert_eq!(&bytes, b"other");
    }
}
