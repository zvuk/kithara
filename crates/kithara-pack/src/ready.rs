use std::ops::Range;

use kithara_assets::{AssetReader, ReadSide};
use kithara_bufpool::HasPool;
use kithara_platform::sync::Arc;

use crate::{Directory, Error, LoadError};

/// A checked pack and its committed asset reader.
#[non_exhaustive]
pub struct ReadyPack<S> {
    pub(crate) directory: Arc<Directory>,
    pub(crate) reader: AssetReader<S>,
}

impl<S> ReadyPack<S> {
    /// Return metadata checked before this pack became available.
    #[must_use]
    pub fn directory(&self) -> &Directory {
        self.directory.as_ref()
    }
}

impl<S> ReadyPack<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Return a borrowed view of the named payload.
    #[must_use]
    pub fn entry(&self, name: &str) -> Option<PackEntry<'_, S>> {
        Some(PackEntry {
            reader: &self.reader,
            range: self.directory.range(name)?,
        })
    }
}

/// A borrowed payload view within a [`ReadyPack`].
#[non_exhaustive]
pub struct PackEntry<'pack, S> {
    reader: &'pack AssetReader<S>,
    range: Range<u64>,
}

impl<S> PackEntry<'_, S> {
    /// Return whether this payload contains no bytes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.range.start == self.range.end
    }

    /// Return the payload length in bytes, excluding framing and padding.
    #[must_use]
    pub const fn len(&self) -> u64 {
        self.range.end - self.range.start
    }
}

impl<S> PackEntry<'_, S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Read exactly `buf.len()` bytes from `offset` in this payload.
    ///
    /// # Errors
    /// Returns [`LoadError::Bounds`] for an invalid span or overflow,
    /// [`LoadError::Format`] with [`Error::Integrity`] if storage makes no progress,
    /// or [`LoadError::Storage`] for a read failure.
    pub fn read_at(&self, mut offset: u64, mut buf: &mut [u8]) -> Result<(), LoadError> {
        let len = self.len();
        let read_len = u64::try_from(buf.len()).map_err(|_| LoadError::Bounds)?;
        let relative_end = offset.checked_add(read_len).ok_or(LoadError::Bounds)?;
        if offset > len || relative_end > len {
            return Err(LoadError::Bounds);
        }
        offset = self
            .range
            .start
            .checked_add(offset)
            .ok_or(LoadError::Bounds)?;
        let absolute_end = offset.checked_add(read_len).ok_or(LoadError::Bounds)?;
        if absolute_end > self.range.end {
            return Err(LoadError::Bounds);
        }
        while !buf.is_empty() {
            let count = self.reader.read_at(offset, buf)?;
            if count == 0 {
                return Err(LoadError::Format(Error::Integrity));
            }
            let rest = buf
                .get_mut(count..)
                .ok_or(LoadError::Format(Error::Integrity))?;
            let count = u64::try_from(count).map_err(|_| LoadError::Bounds)?;
            offset = offset.checked_add(count).ok_or(LoadError::Bounds)?;
            buf = rest;
        }
        Ok(())
    }
}
