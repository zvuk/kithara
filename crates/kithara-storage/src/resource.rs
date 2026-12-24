#![forbid(unsafe_code)]

use std::ops::Range;

use rangemap::RangeSet;

/// Controls how [`MmapDriver`](crate::MmapDriver) opens the backing file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OpenMode {
    /// Auto-detect: existing files open as committed (read-only mmap),
    /// new files open as active (read-write mmap). Default behavior.
    #[default]
    Auto,
    /// Always read-write. Existing files are opened without truncation.
    /// Writes after commit transparently reopen the file as read-write.
    /// Use for files that are rewritten in place (for example index files).
    ReadWrite,
    /// Always read-only. Existing files are committed; missing files
    /// are treated as empty committed resources. Writes are rejected.
    ReadOnly,
}

/// Outcome of waiting for a byte range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    Ready,
    Eof,
    /// A seek or flush interrupted the wait. The caller must abort the current
    /// read and check for pending seeks.
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceStatus {
    Active,
    Committed {
        final_len: Option<u64>,
    },
    Failed(String),
    /// Resource's cancellation token has fired and the data
    /// lifecycle has not progressed past `Active` (no committed
    /// bytes, no recorded failure).
    ///
    /// `Committed { .. }` and `Failed(_)` retain priority over cancellation.
    /// Observers can still read bytes produced before cancellation.
    /// Treat `Cancelled` as superseding `Active` only when no other outcome exists.
    Cancelled,
}

pub(crate) fn range_covered_by(available: &RangeSet<u64>, range: &Range<u64>) -> bool {
    if range.is_empty() {
        return true;
    }
    !available.gaps(range).any(|_| true)
}
