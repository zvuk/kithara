use std::{
    fs::File,
    io::{self, Read, Take},
    path::Path,
};

use kithara_platform::fs::open_read_only;

use crate::StorageResult;

/// A regular file bounded to its length at open.
#[derive(Debug)]
#[non_exhaustive]
pub struct SnapshotReader {
    input: Take<File>,
    length: u64,
}

impl SnapshotReader {
    /// Return `None` for a nonregular source.
    ///
    /// # Errors
    /// Returns the open or metadata error.
    pub fn open(path: &Path) -> StorageResult<Option<Self>> {
        if !path.metadata()?.is_file() {
            return Ok(None);
        }
        let file = open_read_only(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Ok(None);
        }
        let length = metadata.len();
        Ok(Some(Self {
            input: file.take(length),
            length,
        }))
    }

    /// Return the original byte count.
    #[must_use]
    pub const fn byte_length(&self) -> u64 {
        self.length
    }

    /// Check for an incomplete read, truncation or growth before publication.
    ///
    /// # Errors
    /// Returns the read or metadata error.
    pub fn finish(self) -> StorageResult<bool> {
        if self.input.limit() != 0 {
            return Ok(false);
        }
        let mut file = self.input.into_inner();
        Ok(file.read(&mut [0])? == 0 && file.metadata()?.len() == self.length)
    }
}

impl Read for SnapshotReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.input.read(buf)
    }
}
