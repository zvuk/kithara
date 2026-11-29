use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicIsize, Ordering},
};

use super::excluded;

/// Live and peak heap byte counters maintained by [`Counting`].
///
/// Signed, because the counter only sees what this binary allocates: a target
/// that links `std` dynamically frees buffers through here that `std` itself
/// allocated before this allocator was installed, and were the balance
/// unsigned that free would underflow it and the next allocation would panic
/// on the overflowing add — a panic inside the global allocator, which the
/// runtime can only answer by aborting the process.
struct Counters {
    live: AtomicIsize,
    peak: AtomicIsize,
}

impl Counters {
    const fn new() -> Self {
        Self {
            live: AtomicIsize::new(0),
            peak: AtomicIsize::new(0),
        }
    }
}

static COUNTERS: Counters = Counters::new();

/// Live heap bytes this process currently holds, and zero while the balance
/// stands below where it started.
#[must_use]
pub fn live_bytes() -> usize {
    excluded::enter_measured_thread();
    above_zero(COUNTERS.live.load(Ordering::Relaxed))
}

/// Highest live heap since the last [`reset_peak`].
#[must_use]
pub fn peak_bytes() -> usize {
    excluded::enter_measured_thread();
    above_zero(COUNTERS.peak.load(Ordering::Relaxed))
}

/// A balance as a count of bytes: what it holds, or nothing once it has fallen
/// past where the counter started.
fn above_zero(balance: isize) -> usize {
    balance.max(0).unsigned_abs()
}

/// Drop the recorded peak to what is live now.
pub fn reset_peak() {
    excluded::enter_measured_thread();
    COUNTERS
        .peak
        .store(COUNTERS.live.load(Ordering::Relaxed), Ordering::Relaxed);
}

/// Bytes still live after `build` returns, and the peak it passed through.
///
/// The value stays alive across the measurement and is handed back, so a
/// caller measures what a subsystem *holds*, not what it touched and freed.
pub fn measure<T, Build: FnOnce() -> T>(build: Build) -> (T, Heap) {
    excluded::enter_measured_thread();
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
    pub fn kib(&self) -> (usize, usize) {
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
        if !excluded::take(ptr) {
            release(layout.size());
        }
        // SAFETY: forwarded verbatim to the system allocator.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let was_excluded = excluded::take(ptr);
        // SAFETY: forwarded verbatim to the system allocator.
        let moved = unsafe { System.realloc(ptr, layout, new_size) };
        if moved.is_null() {
            if was_excluded && !excluded::insert(ptr) {
                charge(layout.size());
            }
            return moved;
        }
        if was_excluded {
            if !excluded::insert(moved) {
                charge(new_size);
            }
        } else if let Some(grown) = new_size.checked_sub(layout.size()) {
            charge(grown);
        } else {
            release(layout.size() - new_size);
        }
        moved
    }
}

/// Record a live allocation as excluded or charge it to the process counters.
fn record_alloc(ptr: *mut u8, bytes: usize) {
    if excluded::is_active() && excluded::insert(ptr) {
        return;
    }
    charge(bytes);
}

/// Add `bytes` to the live total and raise the peak when that is a new high.
fn charge(bytes: usize) {
    let bytes = bytes as isize;
    let live = COUNTERS
        .live
        .fetch_add(bytes, Ordering::Relaxed)
        .wrapping_add(bytes);
    COUNTERS.peak.fetch_max(live, Ordering::Relaxed);
}

/// Take `bytes` off the live total.
fn release(bytes: usize) {
    COUNTERS.live.fetch_sub(bytes as isize, Ordering::Relaxed);
}
