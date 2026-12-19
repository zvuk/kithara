#![forbid(unsafe_code)]

use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};

use kithara_platform::sync::Arc;
use mmap_io::MemoryMappedFile;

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
            MmapState::Active(m) if m.path() != self.config.path => Some(m.path().to_path_buf()),
            _ => None,
        };

        if let Some(len) = final_len {
            if len > 0 {
                let needs_truncate = matches!(
                    &*mmap_guard,
                    MmapState::Active(mmap) if len < mmap.len()
                );

                #[cfg(windows)]
                if rewrite_temp.is_some()
                    && let MmapState::Active(m) = &*mmap_guard
                {
                    m.flush()?;
                }

                *mmap_guard = MmapState::Empty;

                let source = rewrite_temp.as_deref().unwrap_or(&self.config.path);

                if needs_truncate {
                    let file_len = fs::metadata(source).map_or(0, |m| m.len());
                    if file_len > len {
                        let f = OpenOptions::new()
                            .write(true)
                            .open(source)
                            .map_err(|e| StorageError::Failed(format!("truncate open: {e}")))?;
                        f.set_len(len)
                            .map_err(|e| StorageError::Failed(format!("truncate: {e}")))?;
                    }
                }

                if let Some(temp) = rewrite_temp.as_deref() {
                    fs::rename(temp, &self.config.path)
                        .map_err(|e| StorageError::Failed(format!("rewrite rename: {e}")))?;
                }

                let arc = Arc::new(MemoryMappedFile::open_ro(&self.config.path)?);
                *mmap_guard = MmapState::Committed(Arc::clone(&arc));
                displaced = self.committed.swap(Some(arc));
            } else {
                displaced = self.commit_empty(&mut mmap_guard, rewrite_temp.as_deref())?;
            }
        } else {
            let is_active = matches!(*mmap_guard, MmapState::Active(_));
            if is_active {
                #[cfg(windows)]
                if rewrite_temp.is_some()
                    && let MmapState::Active(m) = &*mmap_guard
                {
                    m.flush()?;
                }
                *mmap_guard = MmapState::Empty;
                if let Some(temp) = rewrite_temp.as_deref() {
                    fs::rename(temp, &self.config.path)
                        .map_err(|e| StorageError::Failed(format!("rewrite rename: {e}")))?;
                }
                if self.config.path.exists()
                    && fs::metadata(&self.config.path).is_ok_and(|m| m.len() > 0)
                {
                    let arc = Arc::new(MemoryMappedFile::open_ro(&self.config.path)?);
                    *mmap_guard = MmapState::Committed(Arc::clone(&arc));
                    displaced = self.committed.swap(Some(arc));
                }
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
            MmapState::Active(active) if active.path().exists() => {}
            MmapState::Active(_) | MmapState::Committed(_) | MmapState::Empty => {
                let temp = self.rewrite_temp_path();
                let _ = fs::remove_file(&temp);
                let rw = MemoryMappedFile::create_rw(&temp, self.config.initial_len)?;
                *mmap_guard = MmapState::Active(rw);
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
        #[cfg(windows)]
        if let MmapState::Active(mmap) = &*mmap_guard {
            match final_len.filter(|len| *len < mmap.len()) {
                Some(len) => mmap.schedule_flush_range(0, len)?,
                None => mmap.schedule_flush()?,
            }
        }
        #[cfg(not(windows))]
        let _ = final_len;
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
                        // Preserve untouched bytes in a separate generation: readers may
                        // still hold the immutable committed mapping of the original file.
                        let temp = self.rewrite_temp_path();
                        let _ = fs::remove_file(&temp);
                        fs::copy(&self.config.path, &temp)?;
                        let rw = MemoryMappedFile::open_rw(&temp)?;
                        displaced = self.committed.swap(None);
                        *mmap_guard = MmapState::Active(rw);
                    }
                    (MmapState::Active(_), _)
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
                *mmap_guard = MmapState::Active(mmap);
            }

            let MmapState::Active(mmap) = &*mmap_guard else {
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
        fs::rename(&empty, &self.config.path)?;
        let displaced = self.committed.swap(None);
        *mmap = MmapState::Empty;
        if let Some(temp) = rewrite_temp {
            let _ = fs::remove_file(temp);
        }
        Ok(displaced)
    }

    /// Path the new generation of a re-download is written to, kept separate
    /// from the committed file so the published RO snapshot is never aliased.
    /// [`commit`](DriverIo::commit) renames it onto `self.config.path` atomically.
    fn rewrite_temp_path(&self) -> PathBuf {
        let mut name = self.config.path.clone().into_os_string();
        name.push(".kithara-rewrite");
        PathBuf::from(name)
    }
}
