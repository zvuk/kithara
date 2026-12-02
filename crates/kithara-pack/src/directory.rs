use std::{collections::BTreeMap, ops::Range};

/// Staged file metadata; its archive is trusted only after decoder completion.
#[derive(Debug)]
pub struct Entry {
    /// Payload bounds in decoded archive coordinates, excluding framing.
    pub range: Range<u64>,
    /// Canonical relative resource name.
    pub path: String,
}

/// Trusted identity of decoded archive bytes, supplied by the release owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackPin {
    /// Full SHA-256 of the uncompressed USTAR representation.
    pub sha256: [u8; 32],
    /// Exact decoded archive length, including headers and end blocks.
    pub byte_length: u64,
}

/// Immutable entry ranges made available only after complete pack verification.
#[derive(Debug)]
pub struct Directory {
    entries: BTreeMap<String, Range<u64>>,
    pin: PackPin,
}

impl Directory {
    pub(crate) fn new(entries: BTreeMap<String, Range<u64>>, pin: PackPin) -> Self {
        Self { entries, pin }
    }

    /// Enumerate canonical names and their verified payload ranges.
    pub fn entries(&self) -> impl Iterator<Item = (&str, Range<u64>)> {
        self.entries
            .iter()
            .map(|(name, range)| (name.as_str(), range.clone()))
    }

    /// Identity checked before this directory became available.
    #[must_use]
    pub fn pin(&self) -> PackPin {
        self.pin
    }

    /// Exact payload bounds for a canonical name, excluding framing and padding.
    #[must_use]
    pub fn range(&self, name: &str) -> Option<Range<u64>> {
        self.entries.get(name).cloned()
    }
}
