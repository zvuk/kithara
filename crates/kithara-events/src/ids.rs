#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SlotId(u64);

impl SlotId {
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }
}

/// Monotonic identifier for a track across the entire process.
///
/// Allocated from one global counter so [`Queue`](crate::queue) and FFI items
/// share an address space. `audioId` matches the queue ID exactly.
/// Stable across removals: removing a track and adding a
/// new one yields a fresh id.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    derive_more::From,
    derive_more::Display,
)]
#[display("{_0}")]
pub struct TrackId(pub u64);

impl From<TrackId> for u64 {
    fn from(id: TrackId) -> Self {
        id.0
    }
}

impl TrackId {
    /// Allocate the next monotonic id from the process-wide counter.
    ///
    /// Single allocation site. FFI reserves an ID at construction so `audioId`
    /// stays stable, and `Queue::insert` reuses it. Counter starts at `0` and
    /// never resets.
    #[must_use]
    pub fn allocate() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }

    /// Raw id value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}
