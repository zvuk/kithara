use std::{
    alloc::{GlobalAlloc, Layout, System},
    cmp,
    sync::atomic::{AtomicIsize, Ordering},
};

use super::excluded::{self, Origin};

/// Live and peak heap byte counters for one observation scope.
///
/// Signed, because the counter only sees what this binary allocates: a target
/// that links `std` dynamically frees buffers through here that `std` itself
/// allocated before this allocator was installed, and were the balance
/// unsigned that free would underflow it and the next allocation would panic
/// on the overflowing add — a panic inside the global allocator, which the
/// runtime can only answer by aborting the process.
pub(super) struct Balance {
    live: AtomicIsize,
    peak: AtomicIsize,
}

impl Balance {
    pub(super) const fn new() -> Self {
        Self {
            live: AtomicIsize::new(0),
            peak: AtomicIsize::new(0),
        }
    }

    pub(super) fn charge(&self, bytes: usize) {
        let bytes = bytes as isize;
        let live = self
            .live
            .fetch_add(bytes, Ordering::Relaxed)
            .wrapping_add(bytes);
        self.peak.fetch_max(live, Ordering::Relaxed);
    }

    pub(super) fn live_bytes(&self) -> usize {
        above_zero(self.live.load(Ordering::Relaxed))
    }

    pub(super) fn peak_bytes(&self) -> usize {
        above_zero(self.peak.load(Ordering::Relaxed))
    }

    pub(super) fn release(&self, bytes: usize) {
        self.live.fetch_sub(bytes as isize, Ordering::Relaxed);
    }

    pub(super) fn reset_peak(&self) {
        self.peak
            .store(self.live.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    pub(super) fn resize(&self, old_size: usize, new_size: usize) {
        match new_size.cmp(&old_size) {
            cmp::Ordering::Greater => self.charge(new_size - old_size),
            cmp::Ordering::Less => self.release(old_size - new_size),
            cmp::Ordering::Equal => {}
        }
    }
}

/// Paired heap counters isolating the process bootstrap thread from workers.
pub(super) struct Counters {
    pub(super) process: Balance,
    pub(super) workers: Balance,
}

impl Counters {
    pub(super) const fn new() -> Self {
        Self {
            process: Balance::new(),
            workers: Balance::new(),
        }
    }

    pub(super) const fn active(&self, bootstrap: bool) -> &Balance {
        if bootstrap {
            &self.process
        } else {
            &self.workers
        }
    }

    pub(super) fn charge_all(&self, bytes: usize) {
        self.process.charge(bytes);
        self.workers.charge(bytes);
    }

    pub(super) fn release_all(&self, bytes: usize) {
        self.process.release(bytes);
        self.workers.release(bytes);
    }

    pub(super) fn resize_all(&self, old_size: usize, new_size: usize) {
        self.process.resize(old_size, new_size);
        self.workers.resize(old_size, new_size);
    }
}

static COUNTERS: Counters = Counters::new();

/// Live heap bytes this scope currently holds, and zero while the balance
/// stands below where it started.
#[must_use]
pub fn live_bytes() -> usize {
    COUNTERS
        .active(excluded::is_bootstrap_thread())
        .live_bytes()
}

/// Highest live heap since the last [`reset_peak`].
#[must_use]
pub fn peak_bytes() -> usize {
    COUNTERS
        .active(excluded::is_bootstrap_thread())
        .peak_bytes()
}

/// A balance as a count of bytes: what it holds, or nothing once it has fallen
/// past where the counter started.
fn above_zero(balance: isize) -> usize {
    balance.max(0).unsigned_abs()
}

/// Drop the recorded peak to what is live now.
pub fn reset_peak() {
    COUNTERS
        .active(excluded::is_bootstrap_thread())
        .reset_peak();
}

/// Bytes still live after `build` returns, and the peak it passed through.
///
/// The value stays alive across the measurement and is handed back, so a
/// caller measures what a subsystem *holds*, not what it touched and freed.
pub fn measure<T, Build: FnOnce() -> T>(build: Build) -> (T, Heap) {
    let before = live_bytes();
    reset_peak();
    let built = build();
    let heap = Heap {
        held: live_bytes().saturating_sub(before),
        peak: peak_bytes().saturating_sub(before),
    };
    (built, heap)
}

/// What one measured construction cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Heap {
    /// Bytes still held when the construction returned.
    pub held: usize,
    /// Highest live heap reached while it ran.
    pub peak: usize,
}

impl Heap {
    const BYTES_PER_KIB: usize = 1024;

    /// Render as whole kilobytes, for a one-line-per-subsystem report.
    #[must_use]
    pub const fn kib(&self) -> (usize, usize) {
        (
            self.held / Self::BYTES_PER_KIB,
            self.peak / Self::BYTES_PER_KIB,
        )
    }
}

/// The system allocator, counting live and peak bytes.
pub struct Counting;

// SAFETY: every method forwards to `System` with the layout it was given and
// returns exactly what `System` returned; the counters only observe.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded verbatim to the system allocator.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(ptr, layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarded verbatim to the system allocator.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(ptr, layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        match excluded::take_origin(ptr) {
            Origin::Excluded => {}
            Origin::Bootstrap => COUNTERS.process.release(layout.size()),
            Origin::Worker => COUNTERS.release_all(layout.size()),
        }
        // SAFETY: forwarded verbatim to the system allocator.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let origin = excluded::take_origin(ptr);
        // SAFETY: forwarded verbatim to the system allocator.
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        if moved.is_null() {
            match origin {
                Origin::Excluded if !excluded::insert_excluded(ptr) => {
                    COUNTERS.charge_all(layout.size());
                }
                Origin::Bootstrap if !excluded::insert_bootstrap(ptr) => {
                    COUNTERS.workers.charge(layout.size());
                }
                Origin::Excluded | Origin::Bootstrap | Origin::Worker => {}
            }
            return moved;
        }
        match origin {
            Origin::Excluded => {
                if !excluded::insert_excluded(moved) {
                    COUNTERS.charge_all(new_size);
                }
            }
            Origin::Bootstrap => {
                COUNTERS.process.resize(layout.size(), new_size);
                if !excluded::insert_bootstrap(moved) {
                    COUNTERS.workers.charge(new_size);
                }
            }
            Origin::Worker => COUNTERS.resize_all(layout.size(), new_size),
        }
        moved
    }
}

/// Record a live allocation as excluded, bootstrap-only, or worker-visible.
fn record_alloc(ptr: *mut u8, bytes: usize) {
    match excluded::current_origin() {
        Origin::Excluded => {
            if !excluded::insert_excluded(ptr) {
                COUNTERS.charge_all(bytes);
            }
        }
        Origin::Bootstrap => {
            COUNTERS.process.charge(bytes);
            if !excluded::insert_bootstrap(ptr) {
                COUNTERS.workers.charge(bytes);
            }
        }
        Origin::Worker => COUNTERS.charge_all(bytes),
    }
}
