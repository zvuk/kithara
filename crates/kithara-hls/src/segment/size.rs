use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use bitflags::bitflags;

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct SizeFlags: u8 {
        const EXACT = 1 << 0;
    }
}

/// Per-segment byte lengths paired with a validity flag, replacing the bare
/// `AtomicU64` + the `> 0`-means-known convention. Route and read lengths are
/// stored separately so callers name the ownership boundary explicitly; commit
/// keeps them equal for the contiguous HLS byte map.
///
/// **R1 ordering:** mutators store `bytes` (`Release`) **strictly before** touching `flags`.
/// Readers load with `Acquire`, so observing the EXACT flag also observes that byte store.
#[derive(Debug)]
pub(crate) struct SegmentSize {
    read_bytes: AtomicU64,
    route_bytes: AtomicU64,
    flags: AtomicU8,
}

impl Default for SegmentSize {
    fn default() -> Self {
        Self {
            route_bytes: AtomicU64::new(0),
            read_bytes: AtomicU64::new(0),
            flags: AtomicU8::new(SizeFlags::empty().bits()),
        }
    }
}

impl SegmentSize {
    pub(crate) fn get(&self) -> u64 {
        self.route_bytes.load(Ordering::Acquire)
    }

    pub(crate) fn is_exact(&self) -> bool {
        SizeFlags::from_bits_truncate(self.flags.load(Ordering::Acquire)).contains(SizeFlags::EXACT)
    }

    pub(crate) fn placeholder(n: u64) -> Self {
        let size = Self::default();
        size.route_bytes.store(n, Ordering::Release);
        size
    }

    pub(crate) fn read_len(&self) -> u64 {
        if self.is_exact() {
            self.read_bytes.load(Ordering::Acquire)
        } else {
            self.get()
        }
    }

    /// Seed the size from an exact playlist/probe value.
    /// Stores `n` then sets EXACT iff `n > 0` - preserving the parity that a
    /// non-zero seed counts as "known" exactly as the old `size > 0` did.
    pub(crate) fn seed(n: u64) -> Self {
        let size = Self::default();
        size.route_bytes.store(n, Ordering::Release);
        size.read_bytes.store(n, Ordering::Release);
        if n > 0 {
            size.flags
                .fetch_or(SizeFlags::EXACT.bits(), Ordering::Release);
        }
        size
    }

    /// Store the committed/loaded byte length and mark it EXACT. Always called
    /// with a real `final_len`. Byte store (Release) strictly before the flag
    /// store (Release) - R1.
    pub(crate) fn set_exact(&self, n: u64) {
        self.route_bytes.store(n, Ordering::Release);
        self.read_bytes.store(n, Ordering::Release);
        self.flags.store(SizeFlags::EXACT.bits(), Ordering::Release);
    }

    pub(crate) fn set_exact_if_unknown(&self, n: u64) -> bool {
        if n == 0 || self.is_exact() {
            return false;
        }
        self.set_exact(n);
        true
    }
}
