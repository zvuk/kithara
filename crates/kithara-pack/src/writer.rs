use std::io::{Read, Write};

use tar::{Builder, EntryType, Header};

use crate::{Error, Limits, format::Index};

/// Deterministic USTAR writer for explicitly ordered regular resource files.
pub struct Writer<W: Write> {
    archive: Builder<W>,
    index: Index<()>,
    failed: bool,
}

impl<W: Write> Writer<W> {
    /// Write to caller-owned storage with explicit resource limits.
    #[must_use]
    pub fn new(output: W, limits: Limits) -> Self {
        Self {
            archive: Builder::new(output),
            index: Index::new(limits),
            failed: false,
        }
    }

    /// Append exactly `size` bytes, with fixed ownership, permissions and time.
    ///
    /// # Errors
    /// Invalid paths, duplicate entries, limits, short/long input and I/O errors
    /// invalidate the writer. Discard its unpublished output on failure.
    pub fn append<R: Read>(&mut self, name: &str, size: u64, mut input: R) -> Result<(), Error> {
        if self.failed {
            return Err(Error::Failed);
        }
        let result = self.append_checked(name, size, &mut input);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn append_checked<R: Read>(
        &mut self,
        name: &str,
        size: u64,
        input: &mut R,
    ) -> Result<(), Error> {
        self.index.insert(name.to_owned(), size, ())?;
        let mut header = Header::new_ustar();
        header.set_path(name)?;
        header.set_entry_type(EntryType::Regular);
        header.set_size(size);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_cksum();
        let mut bounded = input.take(size);
        self.archive.append(&header, &mut bounded)?;
        if bounded.limit() != 0 || input.read(&mut [0])? != 0 {
            return Err(Error::Invalid("input length differs"));
        }
        Ok(())
    }

    /// Finish the exact two zero end blocks and return the output owner.
    ///
    /// # Errors
    /// Refuses failed writers and propagates output errors.
    pub fn finish(self) -> Result<W, Error> {
        if self.failed {
            return Err(Error::Failed);
        }
        Ok(self.archive.into_inner()?)
    }
}
