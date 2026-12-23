#![forbid(unsafe_code)]

use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};

use lock::{TryLockError, try_lock};

use crate::{StorageError, StorageResult};

/// The exclusive, non-blocking lock a tmp claim is made of. On native `fs4`
/// supplies `flock` for every target and maps `EWOULDBLOCK`/`EAGAIN` to
/// `WouldBlock`, which the claim protocol reads as "a live writer holds it".
#[cfg(not(target_arch = "wasm32"))]
mod lock {
    use std::fs::File;

    use fs4::FileExt;
    pub(super) use fs4::TryLockError;

    pub(super) fn try_lock(file: &File) -> Result<(), TryLockError> {
        FileExt::try_lock(file)
    }

    pub(super) fn unlock(file: &File) -> std::io::Result<()> {
        FileExt::unlock(file)
    }
}

/// The exclusive, non-blocking lock a tmp claim is made of.
#[cfg(target_arch = "wasm32")]
mod lock {
    use std::fs::File;
    pub(super) use std::fs::TryLockError;

    pub(super) fn try_lock(file: &File) -> Result<(), TryLockError> {
        file.try_lock()
    }

    pub(super) fn unlock(file: &File) -> std::io::Result<()> {
        file.unlock()
    }
}

/// A verified exclusive claim on a tmp file.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, deref = false)]
pub(crate) struct TmpClaim {
    #[field(get, vis = "pub(crate)")]
    file: File,
    #[field(get(deref = Path), vis = "pub(crate)")]
    path: PathBuf,
}

impl TmpClaim {
    pub(crate) fn take(path: PathBuf) -> StorageResult<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        Self::try_from((file, path))
    }

    pub(crate) fn publish(self, canonical: PathBuf) -> StorageResult<PublishedClaim> {
        if !matches_path(&self.file, &self.path)? {
            return Err(StorageError::TmpClaimed(self.path));
        }
        fs::rename(&self.path, &canonical)?;
        Ok(PublishedClaim {
            file: self.file,
            path: canonical,
        })
    }
}

impl TryFrom<(File, PathBuf)> for TmpClaim {
    type Error = StorageError;

    fn try_from((file, path): (File, PathBuf)) -> StorageResult<Self> {
        match try_lock(&file) {
            Ok(()) => {
                if !matches_path(&file, &path)? {
                    return Err(StorageError::TmpClaimed(path));
                }
                file.set_len(0)?;
                Ok(Self { file, path })
            }
            Err(TryLockError::WouldBlock) => Err(StorageError::TmpClaimed(path)),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }
}

/// The same exclusive file claim after atomic publication.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, deref = false)]
pub(crate) struct PublishedClaim {
    file: File,
    #[field(get(deref = Path), vis = "pub(crate)")]
    path: PathBuf,
}

impl PublishedClaim {
    pub(crate) fn release(self) -> StorageResult<()> {
        lock::unlock(&self.file)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum LeaseOwner<'a> {
    Fresh(&'a TmpClaim),
    Published(&'a PublishedClaim),
}

/// A single-use lease borrowed from a verified exclusive file owner.
#[derive(Debug)]
pub struct FileLease<'a> {
    owner: LeaseOwner<'a>,
}

impl<'a> From<&'a TmpClaim> for FileLease<'a> {
    fn from(claim: &'a TmpClaim) -> Self {
        Self {
            owner: LeaseOwner::Fresh(claim),
        }
    }
}

impl<'a> From<&'a PublishedClaim> for FileLease<'a> {
    fn from(claim: &'a PublishedClaim) -> Self {
        Self {
            owner: LeaseOwner::Published(claim),
        }
    }
}

impl<'a> FileLease<'a> {
    pub(crate) fn file(&self) -> &'a File {
        match self.owner {
            LeaseOwner::Fresh(claim) => &claim.file,
            LeaseOwner::Published(claim) => &claim.file,
        }
    }

    pub(crate) fn path(&self) -> &'a Path {
        match self.owner {
            LeaseOwner::Fresh(claim) => &claim.path,
            LeaseOwner::Published(claim) => &claim.path,
        }
    }

    pub(crate) fn is_fresh(&self) -> bool {
        matches!(self.owner, LeaseOwner::Fresh(_))
    }
}

pub(crate) fn matches_path(file: &File, path: &Path) -> StorageResult<bool> {
    let current = match same_file::Handle::from_path(path) {
        Ok(handle) => handle,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let locked = same_file::Handle::from_file(file.try_clone()?)?;
    Ok(locked == current)
}
