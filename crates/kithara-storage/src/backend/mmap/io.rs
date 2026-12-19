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
            MmapState::Rewrite { file, .. } => Some(file.to_path_buf()),
            _ => None,
        };

        if let Some(len) = final_len {
            if len > 0 {
                let needs_truncate = matches!(
                    &*mmap_guard,
                    MmapState::Active(_) | MmapState::Rewrite { .. }
                ) && len < mmap_guard.len();

                #[cfg(windows)]
                if rewrite_temp.is_some()
                    && let Some(m) = mmap_guard.as_readable()
                {
                    m.flush()?;
                }

                Self::unmap_for_commit(&mut mmap_guard);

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

                *mmap_guard = MmapState::Empty;
                let arc = Arc::new(MemoryMappedFile::open_ro(&self.config.path)?);
                *mmap_guard = MmapState::Committed(Arc::clone(&arc));
                displaced = self.committed.swap(Some(arc));
            } else {
                displaced = self.commit_empty(&mut mmap_guard, rewrite_temp.as_deref())?;
            }
        } else {
            let is_active = matches!(
                *mmap_guard,
                MmapState::Active(_) | MmapState::Rewrite { .. }
            );
            if is_active {
                #[cfg(windows)]
                if rewrite_temp.is_some()
                    && let Some(m) = mmap_guard.as_readable()
                {
                    m.flush()?;
                }
                Self::unmap_for_commit(&mut mmap_guard);
                if let Some(temp) = rewrite_temp.as_deref() {
                    fs::rename(temp, &self.config.path)
                        .map_err(|e| StorageError::Failed(format!("rewrite rename: {e}")))?;
                }
                *mmap_guard = MmapState::Empty;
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
            MmapState::Rewrite { file, .. } if file.exists() => {}
            _ => {
                let file = self.rewrite_temp()?;
                let rw = MemoryMappedFile::create_rw(&file, self.config.initial_len)?;
                *mmap_guard = MmapState::Rewrite {
                    mapping: Some(rw),
                    file,
                };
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
            } else if matches!(*mmap_guard, MmapState::Rewrite { .. }) {
                drop(mmap_guard);
                return Err(StorageError::Failed(
                    "rewrite awaiting commit retry".to_owned(),
                ));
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
        if matches!(
            *mmap_guard,
            MmapState::Active(_) | MmapState::Rewrite { .. }
        ) && let Some(mmap) = mmap_guard.as_readable()
        {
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
                        let file = self.rewrite_temp()?;
                        fs::copy(&self.config.path, &file)?;
                        let rw = MemoryMappedFile::open_rw(&file)?;
                        displaced = self.committed.swap(None);
                        *mmap_guard = MmapState::Rewrite {
                            mapping: Some(rw),
                            file,
                        };
                    }
                    (MmapState::Active(_) | MmapState::Rewrite { .. }, _)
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

            if let MmapState::Rewrite {
                mapping: slot @ None,
                file,
            } = &mut *mmap_guard
            {
                *slot = Some(MemoryMappedFile::open_rw(&*file)?);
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
        fs::rename(&empty, &self.config.path)?;
        let displaced = self.committed.swap(None);
        *mmap = MmapState::Empty;
        if let Some(temp) = rewrite_temp {
            let _ = fs::remove_file(temp);
        }
        Ok(displaced)
    }

    fn unmap_for_commit(state: &mut MmapState) {
        if let MmapState::Rewrite { mapping, .. } = state {
            *mapping = None;
        } else {
            *state = MmapState::Empty;
        }
    }

    /// Each generation owns its unique staging file until publication or drop.
    fn rewrite_temp(&self) -> StorageResult<tempfile::TempPath> {
        let parent = self
            .config
            .path
            .parent()
            .ok_or_else(|| StorageError::Failed("rewrite path has no parent".to_owned()))?;
        Ok(tempfile::NamedTempFile::new_in(parent)?.into_temp_path())
    }
}
