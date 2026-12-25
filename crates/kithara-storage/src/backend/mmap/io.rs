#![forbid(unsafe_code)]

use std::{
    fs::{self, File},
    io::{self, Read, Seek},
    path::{Path, PathBuf},
};

use fs4::FileExt;
use kithara_platform::sync::Arc;
use mmap_io::{MemoryMappedFile, MmapMode};

use crate::{
    FileLease, StorageError, StorageResult,
    backend::{
        mmap::driver::{BackingClaim, MmapDriver, MmapState},
        traits::DriverIo,
    },
    resource::OpenMode,
};

impl DriverIo for MmapDriver {
    /// A re-download writes the new generation to a temp file so it never
    /// aliases the still-published committed snapshot.
    /// Commit drops that map and renames the temp file over the canonical path.
    /// Snapshot preparation finishes before the rename. Unix keeps the page cache;
    /// Windows flushes the view and maps a private copy. Durability belongs to the caller's barrier.
    fn commit(&self, final_len: Option<u64>) -> StorageResult<()> {
        self.retired.lock().collect();
        let mut mmap_guard = self.mmap.lock();
        let mut displaced = None;

        let rewrite_temp: Option<PathBuf> = match &*mmap_guard {
            MmapState::Active(_, Some(p), _) | MmapState::Pending { temp: Some(p), .. } => {
                Some(p.to_path_buf())
            }
            _ => None,
        };

        if let Some(len) = final_len {
            if len > 0 {
                self.prepare(&mut mmap_guard, Some(len))?;
                displaced = self.publish(&mut mmap_guard)?;
            } else {
                displaced = self.commit_empty(&mut mmap_guard, rewrite_temp.as_deref())?;
            }
        } else {
            let active = match &*mmap_guard {
                MmapState::Active(..) => true,
                MmapState::Pending { len, .. } => *len > 0,
                MmapState::Committed(_) | MmapState::Empty => false,
            };
            if active {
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

    /// Keeps an active mapping, or a leased pending mapping, while the backing
    /// path exists. Otherwise writes a new temp file and keeps the prior
    /// committed snapshot published for readers.
    fn reactivate(&self) -> StorageResult<()> {
        let mut mmap_guard = self.mmap.lock();

        match &*mmap_guard {
            MmapState::Active(active, _, _) if active.path().exists() => {}
            MmapState::Pending {
                claim: BackingClaim::Leased,
                ..
            } if self.config.path.exists() => {}
            _ => {
                let file = self.rewrite_temp()?;
                let rw = create_backing(&file, self.config.initial_len)?;
                *mmap_guard = MmapState::Active(rw, Some(file), BackingClaim::Local);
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
            } else if matches!(*mmap_guard, MmapState::Pending { len: 0, .. }) {
                return Ok(0);
            } else if matches!(*mmap_guard, MmapState::Pending { .. }) {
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
                        *mmap_guard = MmapState::Active(rw, Some(file), BackingClaim::Local);
                    }
                    (MmapState::Active(..), _)
                    | (MmapState::Pending { .. }, OpenMode::ReadWrite)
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
                let temp = if self.config.path.metadata().is_ok_and(|m| m.len() > 0) {
                    Some(self.rewrite_temp()?)
                } else {
                    None
                };
                let path = temp.as_deref().unwrap_or(&self.config.path);
                let mmap = create_backing(path, size)?;
                *mmap_guard = MmapState::Active(mmap, temp, BackingClaim::Local);
            }

            if matches!(*mmap_guard, MmapState::Pending { len, .. } if len > 0) {
                self.map_writable(&mut mmap_guard)?;
            }
            let previous_len = mmap_guard.len();
            let mapped: StorageResult<()> = (|| {
                if end > previous_len {
                    let new_size = end.max(previous_len * self.config.growth_factor);
                    self.prepare(&mut mmap_guard, None)?;
                    let MmapState::Pending { file, len, .. } = &mut *mmap_guard else {
                        unreachable!("active mapping must become pending")
                    };
                    let allocated = file.allocate(new_size);
                    *len = file.metadata()?.len();
                    allocated?;
                }
                if matches!(*mmap_guard, MmapState::Pending { len, .. } if len > 0) {
                    self.map_writable(&mut mmap_guard)?;
                }
                Ok(())
            })();
            if mapped.is_err()
                && previous_len == 0
                && let MmapState::Pending {
                    file,
                    len,
                    claim: BackingClaim::Leased,
                    ..
                } = &mut *mmap_guard
            {
                if let Err(rollback) = file.set_len(0) {
                    tracing::error!(%rollback, "failed to restore empty leased backing");
                    return Err(rollback.into());
                }
                *len = 0;
            }
            mapped?;
            let Some(mmap) = mmap_guard.as_readable() else {
                return Err(StorageError::Failed(
                    "cannot write to committed resource".to_string(),
                ));
            };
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
        self.retired.lock().collect();
        fs::rename(&empty, &self.config.path)?;
        let displaced = self.committed.swap(None);
        *mmap = MmapState::Empty;
        if let Some(temp) = rewrite_temp {
            let _ = fs::remove_file(temp);
        }
        Ok(displaced)
    }

    fn publish(&self, state: &mut MmapState) -> StorageResult<Option<Arc<MemoryMappedFile>>> {
        let MmapState::Pending {
            file, temp, claim, ..
        } = state
        else {
            unreachable!("commit unmapped the driver")
        };
        let map = match claim {
            BackingClaim::Local => map_committed(file, &self.config.path)?,
            BackingClaim::Leased => {
                platform::Platform::map_committed(file.try_clone()?, &self.config.path)?
            }
        };
        let arc = Arc::new(map);
        if let Some(path) = temp.take()
            && let Err((path, error)) = platform::Platform::publish_staged(path, &self.config.path)
        {
            *temp = Some(path);
            return Err(error);
        }
        *state = MmapState::Committed(Arc::clone(&arc));
        Ok(self.committed.swap(Some(arc)))
    }

    fn prepare(&self, state: &mut MmapState, len: Option<u64>) -> StorageResult<()> {
        if let (MmapState::Committed(map), Some(target)) = (&*state, len)
            && target > 0
            && target < map.len()
        {
            return Err(
                mmap_io::MmapIoError::InvalidMode("cannot shrink a committed snapshot").into(),
            );
        }
        platform::Platform::flush_active(state)?;
        self.park_pending(state, len)?;
        self.copy_shorter_generation(state, len)
    }

    fn park_pending(&self, state: &mut MmapState, len: Option<u64>) -> StorageResult<()> {
        match std::mem::replace(state, MmapState::Empty) {
            MmapState::Active(map, temp, claim) => {
                let pending_len = map.len();
                *state = MmapState::Pending {
                    file: map.unmap().expect("unique active map"),
                    temp,
                    len: pending_len,
                    claim,
                };
            }
            pending @ MmapState::Pending { .. } => *state = pending,
            MmapState::Empty if len == Some(0) => {}
            other => {
                *state = other;
                let file = File::open(&self.config.path)?;
                let pending_len = file.metadata()?.len();
                *state = MmapState::Pending {
                    file,
                    temp: None,
                    len: pending_len,
                    claim: BackingClaim::Local,
                };
            }
        }
        Ok(())
    }

    fn copy_shorter_generation(
        &self,
        state: &mut MmapState,
        len: Option<u64>,
    ) -> StorageResult<()> {
        let MmapState::Pending {
            file, len: current, ..
        } = state
        else {
            return Ok(());
        };
        let Some(target) = len.filter(|target| *target > 0 && *target < *current) else {
            return Ok(());
        };
        let parent = self
            .config
            .path
            .parent()
            .ok_or_else(|| StorageError::Failed("rewrite needs parent".into()))?;
        let mut output = tempfile::NamedTempFile::new_in(parent)?;
        let mut input = file.try_clone()?;
        let offset = input.stream_position()?;
        input.rewind()?;
        let copied = io::copy(&mut input.by_ref().take(target), &mut output);
        input.seek(io::SeekFrom::Start(offset))?;
        if copied? != target {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        let (file, temp) = output.into_parts();
        *state = MmapState::Pending {
            file,
            temp: Some(temp),
            len: target,
            claim: BackingClaim::Local,
        };
        Ok(())
    }

    fn map_writable(&self, state: &mut MmapState) -> StorageResult<()> {
        if let MmapState::Pending {
            file, temp, claim, ..
        } = state
        {
            let path = temp.as_deref().unwrap_or(&self.config.path);
            let map = match claim {
                BackingClaim::Local => map_writable(file, path)?,
                BackingClaim::Leased => {
                    MemoryMappedFile::from_file(file.try_clone()?, MmapMode::ReadWrite, path)?
                }
            };
            *state = MmapState::Active(map, temp.take(), *claim);
        }
        Ok(())
    }

    fn rewrite_temp(&self) -> StorageResult<tempfile::TempPath> {
        let parent = self.config.path.parent();
        let parent = parent.ok_or_else(|| StorageError::Failed("rewrite needs parent".into()))?;
        Ok(tempfile::NamedTempFile::new_in(parent)?.into_temp_path())
    }
}

pub(super) fn create_backing(path: &Path, len: u64) -> StorageResult<MemoryMappedFile> {
    BackingReservation::open(path)?.map(len)
}

pub(super) fn create_leased_backing(
    lease: FileLease<'_>,
    len: u64,
) -> StorageResult<MemoryMappedFile> {
    BackingReservation::leased(lease)?.map(len)
}

struct BackingReservation<'a> {
    file: File,
    temp: Option<tempfile::TempPath>,
    path: &'a Path,
    lease: Option<FileLease<'a>>,
}

impl<'a> BackingReservation<'a> {
    fn open(path: &'a Path) -> StorageResult<Self> {
        let (file, temp) = match File::options().read(true).write(true).open(path) {
            Ok(file) => (file, None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
                let parent = parent.unwrap_or_else(|| Path::new("."));
                let (file, temp) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
                (file, Some(temp))
            }
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            file,
            temp,
            path,
            lease: None,
        })
    }

    fn leased(lease: FileLease<'a>) -> StorageResult<Self> {
        if !lease.is_fresh() {
            return Err(StorageError::Failed(
                "allocation requires a fresh file lease".to_owned(),
            ));
        }
        Ok(Self {
            file: lease.file().try_clone()?,
            temp: None,
            path: lease.path(),
            lease: Some(lease),
        })
    }

    fn map(self, len: u64) -> StorageResult<MemoryMappedFile> {
        let Self {
            file,
            temp,
            path,
            lease,
        } = self;
        let initialize = || {
            if temp.is_none() && !crate::backend::file::matches_path(&file, path)? {
                return Err(io::Error::from(io::ErrorKind::NotFound).into());
            }
            if file.metadata()?.len() != 0 {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
            }
            let mapped: StorageResult<_> = (|| {
                file.allocate(len)?;
                MemoryMappedFile::from_file(file.try_clone()?, MmapMode::ReadWrite, path)
                    .map_err(Into::into)
            })();
            let map = match mapped {
                Ok(map) => map,
                Err(error) => {
                    if temp.is_none()
                        && let Err(rollback) = file.set_len(0)
                    {
                        tracing::error!(%error, %rollback, "failed to restore empty backing");
                        return Err(rollback.into());
                    }
                    return Err(error);
                }
            };
            if let Some(temp) = temp
                && let Err(error) = temp.persist_noclobber(path)
            {
                drop(map);
                drop(error.path);
                return Err(error.error.into());
            }
            Ok(map)
        };
        if lease.is_some() {
            initialize()
        } else {
            with_file_lock(&file, FileExt::try_lock(&file), initialize)
        }
    }
}

fn with_file_lock<T>(
    file: &File,
    lock: Result<(), fs4::TryLockError>,
    operation: impl FnOnce() -> StorageResult<T>,
) -> StorageResult<T> {
    lock.map_err(|error| match error {
        fs4::TryLockError::WouldBlock => StorageError::Io(io::ErrorKind::WouldBlock.into()),
        fs4::TryLockError::Error(error) => StorageError::Io(error),
    })?;
    let result = operation();
    if let Err(error) = FileExt::unlock(file) {
        tracing::error!(%error, "failed to release backing file lock");
    }
    result
}

pub(super) fn backing_len(path: &Path) -> StorageResult<u64> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    with_file_lock(&file, FileExt::try_lock_shared(&file), || {
        Ok(file.metadata()?.len())
    })
}

pub(super) fn map_writable(file: &File, path: &Path) -> StorageResult<MemoryMappedFile> {
    with_file_lock(file, FileExt::try_lock_shared(file), || {
        MemoryMappedFile::from_file(file.try_clone()?, MmapMode::ReadWrite, path)
            .map_err(Into::into)
    })
}

pub(super) fn map_published(file: &File, path: &Path) -> StorageResult<MemoryMappedFile> {
    platform::Platform::map_committed(file.try_clone()?, path)
}

pub(super) fn map_committed(file: &File, path: &Path) -> StorageResult<MemoryMappedFile> {
    with_file_lock(file, FileExt::try_lock_shared(file), || {
        platform::Platform::map_committed(file.try_clone()?, path)
    })
}

trait MmapPlatformOps {
    fn map_committed(file: File, path: &Path) -> StorageResult<MemoryMappedFile>;
    fn flush_active(state: &MmapState) -> StorageResult<()>;
    fn unmap_for_replace(driver: &MmapDriver, state: &mut MmapState) -> StorageResult<()>;
    fn schedule_release_flush(state: &MmapState, final_len: Option<u64>) -> StorageResult<()>;

    fn publish_staged(
        staged: tempfile::TempPath,
        dest: &Path,
    ) -> Result<(), (tempfile::TempPath, StorageError)>;
}

/// A rename leaves a live mapping on the old file, and the page cache carries
/// every write. A mapping needs no step around a replace or a drop.
#[cfg(not(windows))]
mod platform {
    use std::{fs::File, path::Path};

    use mmap_io::{MemoryMappedFile, MmapMode::ReadOnly};

    use super::{MmapDriver, MmapPlatformOps, MmapState, StorageError, StorageResult};

    pub(super) struct Platform;

    impl MmapPlatformOps for Platform {
        fn map_committed(file: File, path: &Path) -> StorageResult<MemoryMappedFile> {
            MemoryMappedFile::from_file(file, ReadOnly, path).map_err(Into::into)
        }

        /// Does nothing. The page cache carries the writes of a re-download.
        fn flush_active(_: &MmapState) -> StorageResult<()> {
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

        /// Replaces `dest` with the staged generation. A rename keeps an open
        /// handle on the previous file.
        fn publish_staged(
            staged: tempfile::TempPath,
            dest: &Path,
        ) -> Result<(), (tempfile::TempPath, StorageError)> {
            staged
                .persist(dest)
                .map_err(|error| (error.path, error.error.into()))
        }
    }
}

/// Windows can refuse replacement of a mapped destination. Committed snapshots
/// use private files so a reader never holds the canonical file mapped. The
/// driver flushes the active view and prepares the snapshot before replacement.
#[cfg(windows)]
mod platform {
    use std::{
        fs::{self, File},
        io,
        path::Path,
    };

    use mmap_io::{MemoryMappedFile, MmapMode::ReadOnly};

    use super::{MmapDriver, MmapPlatformOps, MmapState, StorageError, StorageResult};

    pub(super) struct Platform;

    impl MmapPlatformOps for Platform {
        fn map_committed(file: File, path: &Path) -> StorageResult<MemoryMappedFile> {
            let source = MemoryMappedFile::from_file(file, ReadOnly, path)?;
            let mut copy = tempfile::tempfile()?;
            io::copy(&mut source.reader(), &mut copy)?;
            MemoryMappedFile::from_file(copy, ReadOnly, path).map_err(Into::into)
        }

        /// Writes dirty pages before the driver drops the active view.
        fn flush_active(state: &MmapState) -> StorageResult<()> {
            if let MmapState::Active(map, _, _) = state {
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
            if let MmapState::Active(map, _, _) = state {
                match final_len.filter(|len| *len < map.len()) {
                    Some(len) => map.schedule_flush_range(0, len)?,
                    None => map.schedule_flush()?,
                }
            }
            Ok(())
        }

        /// Publishes the staged generation with `rename`. Tempfile `persist`
        /// uses `MoveFileEx` replace, which returns access denied while another
        /// handle still holds `dest`. `rename` retries with POSIX replace, so
        /// that handle keeps the previous file. The driver clears the temporary
        /// attribute on the staged file before the rename. If that clear fails,
        /// publication fails and the caller keeps the staged file for retry.
        fn publish_staged(
            mut staged: tempfile::TempPath,
            dest: &Path,
        ) -> Result<(), (tempfile::TempPath, StorageError)> {
            let published = match tempfile::TempPath::try_from_path(staged.to_path_buf()) {
                Ok(published) => published,
                Err(error) => return Err((staged, error.into())),
            };
            if let Err(mut error) = published.keep() {
                error.path.disable_cleanup(true);
                return Err((staged, error.error.into()));
            }
            staged.disable_cleanup(true);
            if let Err(error) = fs::rename(&staged, dest) {
                staged.disable_cleanup(false);
                return Err((staged, error.into()));
            }
            Ok(())
        }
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
    #[case::missing(false)]
    #[case::empty(true)]
    fn failed_backing_creation_leaves_no_committed_reservation(#[case] exists: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("failed-create.dat");
        if exists {
            fs::File::create(&path).unwrap();
        }

        assert!(super::create_backing(&path, 0).is_err());

        assert_eq!(path.exists(), exists);
        if exists {
            assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        }
        let (_, init) =
            MmapDriver::open(MmapOptions::for_path(path).initial_len(8).build()).unwrap();
        assert!(!init.is_committed);
        assert_eq!(init.final_len, None);
    }

    #[kithara::test]
    #[case::missing(false)]
    #[case::empty(true)]
    fn losing_backing_claim_keeps_the_winning_writer_path(#[case] exists: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("claimed-backing.dat");
        if exists {
            fs::File::create(&path).unwrap();
        }
        let loser = super::BackingReservation::open(&path).unwrap();
        let winner = super::BackingReservation::open(&path).unwrap();
        let winner = winner.map(8).unwrap();
        winner.update_region(0, b"payload!").unwrap();
        winner.flush().unwrap();

        assert!(loser.map(8).is_err());

        assert_eq!(fs::read(&path).unwrap(), b"payload!");
        assert_eq!(&*winner.as_slice(0, 8).unwrap(), b"payload!");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[kithara::test]
    fn losing_existing_empty_reservation_does_not_resize_winner() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("different-reservations.dat");
        fs::File::create(&path).unwrap();
        let loser = super::BackingReservation::open(&path).unwrap();
        let winner = super::BackingReservation::open(&path).unwrap();
        let winner = winner.map(8).unwrap();
        winner.update_region(0, b"payload!").unwrap();
        winner.flush().unwrap();

        assert!(loser.map(16).is_err());

        assert_eq!(fs::metadata(&path).unwrap().len(), 8);
        assert_eq!(winner.len(), 8);
        assert_eq!(&*winner.as_slice(0, 8).unwrap(), b"payload!");
        assert_eq!(fs::read(&path).unwrap(), b"payload!");
    }

    #[kithara::test]
    #[case::auto(crate::resource::OpenMode::Auto)]
    #[case::readwrite(crate::resource::OpenMode::ReadWrite)]
    fn failed_positive_allocation_map_is_not_adopted_as_committed(
        #[case] mode: crate::resource::OpenMode,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("failed-positive-map.dat");
        fs::File::create(&path).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        let claim =
            crate::backend::file::TmpClaim::try_from((file.try_clone().unwrap(), path.clone()))
                .unwrap();
        let lease = crate::FileLease::from(&claim);
        let read = MmapOptions::for_path(path.clone())
            .mode(crate::resource::OpenMode::ReadOnly)
            .build();
        assert!(matches!(
            MmapDriver::open(read),
            Err(crate::StorageError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock
        ));

        let error = super::BackingReservation::leased(lease)
            .unwrap()
            .map(8)
            .unwrap_err();

        assert!(matches!(
            error,
            crate::StorageError::Mmap(mmap_io::MmapIoError::Io(error))
                if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
        assert_eq!(file.metadata().unwrap().len(), 0);
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        drop(claim);
        drop(file);

        let (_, init) = MmapDriver::open(
            MmapOptions::for_path(path)
                .mode(mode)
                .initial_len(8)
                .build(),
        )
        .unwrap();
        assert!(!init.is_committed);
        assert_eq!(init.final_len, None);
    }

    #[kithara::test]
    #[case::auto(crate::resource::OpenMode::Auto)]
    #[case::readwrite(crate::resource::OpenMode::ReadWrite)]
    fn failed_first_write_of_a_zero_reservation_is_not_adopted_as_committed(
        #[case] mode: crate::resource::OpenMode,
    ) {
        use crate::{FileLease, Resource, ResourceRead, ResourceStatus, StorageError};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("failed-first-write.dat");
        fs::File::create(&path).unwrap();
        let file = fs::File::options().write(true).open(&path).unwrap();
        let claim =
            crate::backend::file::TmpClaim::try_from((file.try_clone().unwrap(), path.clone()))
                .unwrap();
        let lease = FileLease::from(&claim);
        let resource = Resource::open_with_lease(
            kithara_test_utils::cancel_token(),
            MmapOptions::for_path(path.clone())
                .mode(crate::resource::OpenMode::ReadWrite)
                .initial_len(0)
                .build(),
            lease,
            None,
        )
        .unwrap();
        assert_eq!(resource.status(), ResourceStatus::Active);
        assert_eq!(resource.len(), None);
        assert!(!resource.contains_range(0..1));
        assert_eq!(file.metadata().unwrap().len(), 0);

        let error = resource.write_at(0, b"payload!").unwrap_err();

        assert!(matches!(
            error,
            StorageError::Mmap(mmap_io::MmapIoError::Io(error))
                if error.kind() == std::io::ErrorKind::PermissionDenied
        ));
        assert!(!resource.contains_range(0..1));
        assert_eq!(file.metadata().unwrap().len(), 0);
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        drop(resource);
        drop(claim);
        drop(file);
        let (_, init) = MmapDriver::open(
            MmapOptions::for_path(path)
                .mode(mode)
                .initial_len(8)
                .build(),
        )
        .unwrap();
        assert!(!init.is_committed);
        assert_eq!(init.final_len, None);
    }

    #[kithara::test]
    #[case::missing(false)]
    #[case::replaced(true)]
    fn a_delayed_empty_reservation_does_not_resize_a_published_inode(#[case] replaced: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reservation.dat");
        let published = dir.path().join("published.dat");
        fs::File::create(&path).unwrap();
        let delayed = super::BackingReservation::open(&path).unwrap();
        fs::rename(&path, &published).unwrap();
        if replaced {
            fs::File::create(&path).unwrap();
        }

        assert!(delayed.map(8).is_err());

        assert_eq!(fs::metadata(&published).unwrap().len(), 0);
        if replaced {
            assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        } else {
            assert!(!path.exists());
        }
    }

    #[kithara::test]
    fn committed_readwrite_resource_recovers_after_failed_growth() {
        use crate::{Resource, ResourceRead, ResourceStatus, StorageError};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("committed-growth.dat");
        fs::write(&path, b"payload!").unwrap();
        let resource: crate::MmapResource = Resource::open(
            kithara_test_utils::cancel_token(),
            MmapOptions::for_path(path.clone())
                .mode(crate::resource::OpenMode::ReadWrite)
                .build(),
        )
        .unwrap();
        assert_eq!(
            resource.status(),
            ResourceStatus::Committed { final_len: Some(8) }
        );

        let failure = resource.write_at(u64::MAX - 1, &[1]);

        assert!(matches!(failure, Err(StorageError::Io(_))));
        assert_eq!(fs::read(&path).unwrap(), b"payload!");
        assert_eq!(
            resource.status(),
            ResourceStatus::Committed { final_len: Some(8) }
        );
        resource.write_at(0, b"updated!").unwrap();
        let mut bytes = [0; 8];
        assert_eq!(resource.read_at(0, &mut bytes).unwrap(), 8);
        assert_eq!(&bytes, b"updated!");
        let committed = resource.commit(Some(8)).unwrap();
        assert_eq!(committed.read_at(0, &mut bytes).unwrap(), 8);
        assert_eq!(&bytes, b"updated!");
        assert_eq!(fs::read(&path).unwrap(), b"updated!");
    }

    #[kithara::test]
    fn failed_backing_open_preserves_an_existing_generation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing-generation.dat");
        fs::write(&path, b"payload!").unwrap();
        let reader = mmap_io::MemoryMappedFile::open_ro(&path).unwrap();

        assert!(super::create_backing(&path, 4).is_err());

        assert_eq!(fs::read(&path).unwrap(), b"payload!");
        assert_eq!(&*reader.as_slice(0, 8).unwrap(), b"payload!");
    }

    #[kithara::test]
    #[case::active(false, false)]
    #[case::pending(true, false)]
    #[case::readwrite(false, true)]
    #[case::readwrite_pending(true, true)]
    fn shorter_commit_preserves_a_file_opened_before_reader_registration(
        #[case] pending: bool,
        #[case] readwrite: bool,
    ) {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opening-reader.dat");
        let mode = if readwrite {
            fs::write(&path, b"payload!").unwrap();
            crate::resource::OpenMode::ReadWrite
        } else {
            crate::resource::OpenMode::Auto
        };
        let (driver, _) = MmapDriver::open(
            MmapOptions::for_path(path.clone())
                .mode(mode)
                .initial_len(8)
                .build(),
        )
        .unwrap();
        driver.write_at(0, b"payload!", false).unwrap();
        if pending {
            driver.prepare(&mut driver.mmap.lock(), Some(8)).unwrap();
        }
        let mut opening_reader = fs::File::open(&path).unwrap();
        let captured_len = opening_reader.metadata().unwrap().len();

        driver.commit(Some(4)).unwrap();

        assert_eq!(opening_reader.metadata().unwrap().len(), captured_len);
        let mut previous = Vec::new();
        opening_reader.read_to_end(&mut previous).unwrap();
        assert_eq!(previous, b"payload!");
        assert_eq!(fs::read(&path).unwrap(), b"payl");
        assert_eq!(driver.committed_len(), Some(4));
    }

    #[kithara::test]
    fn writing_after_release_keeps_the_released_file_intact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("released-generation.dat");
        let (driver, _) =
            MmapDriver::open(MmapOptions::for_path(path.clone()).initial_len(8).build()).unwrap();
        driver.write_at(0, b"payload!", false).unwrap();
        driver.release_backing(None).unwrap();
        let opening_reader = fs::File::open(&path).unwrap();
        let captured_len = opening_reader.metadata().unwrap().len();

        driver.write_at(0, b"next", false).unwrap();

        assert_eq!(opening_reader.metadata().unwrap().len(), captured_len);
        assert_eq!(fs::read(&path).unwrap(), b"payload!");
        let mut bytes = [0; 4];
        driver.read_at(0, &mut bytes, 4).unwrap();
        assert_eq!(&bytes, b"next");
        driver.commit(Some(4)).unwrap();
        assert_eq!(opening_reader.metadata().unwrap().len(), captured_len);
        assert_eq!(fs::read(&path).unwrap(), b"next");
    }

    #[kithara::test]
    fn pending_write_retries_after_a_mapping_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending-write.dat");
        let (driver, _) =
            MmapDriver::open(MmapOptions::for_path(path.clone()).initial_len(8).build()).unwrap();
        driver.write_at(0, b"payload!", false).unwrap();
        driver.prepare(&mut driver.mmap.lock(), Some(8)).unwrap();
        let blocker = mmap_io::MemoryMappedFile::open_ro(&path).unwrap();
        assert!(driver.write_at(8, b"next", false).is_err());
        assert_eq!(driver.storage_len(), 8);
        assert_eq!(&*blocker.as_slice(0, 8).unwrap(), b"payload!");
        drop(blocker);

        driver.write_at(8, b"next", false).unwrap();

        assert_eq!(driver.storage_len(), 16);
        let mut bytes = [0; 12];
        driver.read_at(0, &mut bytes, 12).unwrap();
        assert_eq!(&bytes, b"payload!next");
    }

    #[kithara::test]
    fn failed_shorter_publication_preserves_the_opening_descriptor_and_retries() {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shrink-retry.dat");
        let previous_path = dir.path().join("previous.dat");
        let (driver, _) =
            MmapDriver::open(MmapOptions::for_path(path.clone()).initial_len(8).build()).unwrap();
        driver.write_at(0, b"payload!", false).unwrap();
        let mut opening_reader = fs::File::open(&path).unwrap();
        let captured_len = opening_reader.metadata().unwrap().len();

        driver.prepare(&mut driver.mmap.lock(), Some(4)).unwrap();
        assert_eq!(opening_reader.metadata().unwrap().len(), captured_len);
        assert_eq!(fs::read(&path).unwrap(), b"payload!");
        fs::rename(&path, &previous_path).unwrap();
        fs::create_dir(&path).unwrap();

        assert!(driver.commit(Some(4)).is_err());
        assert_eq!(opening_reader.metadata().unwrap().len(), captured_len);
        assert!(matches!(*driver.mmap.lock(), MmapState::Pending { .. }));
        assert_eq!(driver.committed_len(), None);

        fs::remove_dir(&path).unwrap();
        fs::rename(&previous_path, &path).unwrap();
        driver.commit(Some(4)).unwrap();

        assert_eq!(opening_reader.metadata().unwrap().len(), captured_len);
        let mut previous = Vec::new();
        opening_reader.read_to_end(&mut previous).unwrap();
        assert_eq!(previous, b"payload!");
        assert_eq!(fs::read(&path).unwrap(), b"payl");
        assert_eq!(driver.committed_len(), Some(4));
    }

    #[kithara::test(platform = not(windows))]
    fn shorter_commit_preserves_registered_readers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("canonical.dat");
        let (driver, _) =
            MmapDriver::open(MmapOptions::for_path(path.clone()).initial_len(8).build()).unwrap();
        driver.write_at(0, b"payload!", false).unwrap();
        driver.prepare(&mut driver.mmap.lock(), Some(8)).unwrap();
        assert_eq!(driver.storage_len(), 8);

        let (other, _) = MmapDriver::open(MmapOptions::for_path(path.clone()).build()).unwrap();
        let held = mmap_io::MemoryMappedFile::open_ro(&path).unwrap();

        driver.commit(Some(4)).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 4);
        assert_eq!(&*held.as_slice(0, 8).unwrap(), b"payload!");
        let mut other_bytes = [0; 8];
        assert_eq!(other.read_committed(0, &mut other_bytes).unwrap(), Some(8));
        assert_eq!(&other_bytes, b"payload!");
        assert_eq!(driver.storage_len(), 4);
        assert_eq!(driver.committed_len(), Some(4));

        drop(held);
        drop(other);
        assert_eq!(fs::read(&path).unwrap(), b"payl");
        assert_eq!(driver.committed_len(), Some(4));
    }

    #[kithara::test]
    fn pending_length_does_not_refresh_file_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pending.dat");
        let (driver, _) =
            MmapDriver::open(MmapOptions::for_path(path.clone()).initial_len(4).build()).unwrap();
        driver.write_at(0, b"data", false).unwrap();
        driver.prepare(&mut driver.mmap.lock(), Some(4)).unwrap();

        let cached = driver.storage_len();
        assert_eq!(cached, 4);

        let mut state = driver.mmap.lock();
        let MmapState::Pending { file, .. } = &mut *state else {
            panic!("prepared file must be pending");
        };
        file.set_len(0).unwrap();
        drop(state);

        assert_eq!(driver.storage_len(), cached);
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        assert!(0 < driver.storage_len());
        assert!(driver.read_at(0, &mut [0], driver.storage_len()).is_err());
    }

    #[kithara::test]
    fn failed_snapshot_preparation_preserves_file_and_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remap.dat");
        fs::write(&path, b"first").unwrap();
        let (driver, _) = MmapDriver::open(MmapOptions::for_path(path.clone()).build()).unwrap();
        let snapshot = driver.committed.load_full().unwrap();
        driver.reactivate().unwrap();
        driver.write_at(0, b"other", false).unwrap();
        let mut state = driver.mmap.lock();
        state.as_readable().unwrap().flush().unwrap();
        driver.prepare(&mut state, Some(5)).unwrap();
        let MmapState::Pending {
            file,
            temp: Some(temp),
            ..
        } = &mut *state
        else {
            panic!("rewrite must be pending");
        };
        // A read-only mapping must fail before the staging file is published.
        *file = fs::OpenOptions::new().write(true).open(temp).unwrap();
        drop(state);

        assert!(driver.commit(Some(5)).is_err());

        assert_eq!(fs::read(&path).unwrap(), b"first");
        let (reopened, _) = MmapDriver::open(MmapOptions::for_path(path.clone()).build()).unwrap();
        let mut reopened_bytes = [0; 5];
        assert_eq!(
            reopened.read_committed(0, &mut reopened_bytes).unwrap(),
            Some(5)
        );
        assert_eq!(&reopened_bytes, b"first");
        drop(reopened);
        let mut bytes = [0; 5];
        assert_eq!(driver.committed_len(), Some(5));
        assert_eq!(driver.read_committed(0, &mut bytes).unwrap(), Some(5));
        assert_eq!(&bytes, b"first");

        let mut state = driver.mmap.lock();
        let MmapState::Pending {
            file,
            temp: Some(temp),
            ..
        } = &mut *state
        else {
            panic!("failed preparation must retain staging for retry");
        };
        assert_eq!(fs::read(&*temp).unwrap(), b"other");
        *file = fs::File::open(&*temp).unwrap();
        drop(state);
        driver.commit(Some(5)).unwrap();
        assert_eq!(driver.read_committed(0, &mut bytes).unwrap(), Some(5));
        assert_eq!(&bytes, b"other");
        assert_eq!(fs::read(&path).unwrap(), b"other");
        snapshot.read_into(0, &mut bytes).unwrap();
        assert_eq!(&bytes, b"first");
    }
}
