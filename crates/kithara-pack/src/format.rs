use std::{collections::BTreeMap, io};

/// Resource limits, checked before an entry can be staged.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Maximum bytes in one entry.
    pub entry_bytes: u64,
    /// Maximum sum of all entry lengths.
    pub payload_bytes: u64,
    /// Maximum regular entries, including empty entries.
    pub entries: usize,
}

impl Limits {
    pub(crate) fn admit(self, count: usize, payload: u64, size: u64) -> Result<u64, Error> {
        let total = payload.checked_add(size).ok_or(Error::Limit)?;
        if count >= self.entries || size > self.entry_bytes || total > self.payload_bytes {
            return Err(Error::Limit);
        }
        Ok(total)
    }
}

/// Invalid framing, integrity or input/output failure.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Invalid or unsupported USTAR framing.
    #[error("invalid resource pack: {0}")]
    Invalid(&'static str),
    /// A caller-specified resource limit was exceeded.
    #[error("resource pack limit exceeded")]
    Limit,
    /// Completed transfer does not match the caller's pin.
    #[error("resource pack length or SHA-256 differs")]
    Integrity,
    /// A prior operation failed; the owner must discard this transfer.
    #[error("resource pack transfer already failed")]
    Failed,
    /// Archive I/O failed.
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub(crate) fn path(name: &str) -> Result<(), Error> {
    if name.is_empty()
        || name.len() > 255
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':'))
        || name.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(Error::Invalid("noncanonical relative path"));
    }
    Ok(())
}

pub(crate) struct Index<T> {
    entries: BTreeMap<String, T>,
    limits: Limits,
    payload: u64,
}

impl<T> Index<T> {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            limits,
            entries: BTreeMap::new(),
            payload: 0,
        }
    }

    pub(crate) fn insert(&mut self, name: String, size: u64, value: T) -> Result<(), Error> {
        path(&name)?;
        let payload = self.limits.admit(self.entries.len(), self.payload, size)?;
        if self.entries.contains_key(&name) {
            return Err(Error::Invalid("duplicate path"));
        }
        self.entries.insert(name, value);
        self.payload = payload;
        Ok(())
    }
}

impl<T> From<Index<T>> for BTreeMap<String, T> {
    fn from(index: Index<T>) -> Self {
        index.entries
    }
}
