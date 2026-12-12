use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::{Cell, UnsafeCell},
    hint::spin_loop,
    io, ptr, slice,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{Builder, JoinHandle},
};

static BOOTSTRAP_CLAIMED: AtomicBool = AtomicBool::new(false);
static BOOTSTRAP_REGISTRY: ExcludedRegistry = ExcludedRegistry::new();
static REGISTRY: ExcludedRegistry = ExcludedRegistry::new();

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ThreadRole {
    #[default]
    Unassigned,
    Bootstrap,
    Worker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Origin {
    Excluded,
    Bootstrap,
    Worker,
}

#[derive(Default)]
struct ThreadState {
    excluded: Cell<bool>,
    role: Cell<ThreadRole>,
}

impl ThreadState {
    fn is_bootstrap(&self) -> bool {
        match self.role.get() {
            ThreadRole::Unassigned => {
                let assigned = if BOOTSTRAP_CLAIMED
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    ThreadRole::Bootstrap
                } else {
                    ThreadRole::Worker
                };
                self.role.set(assigned);
                assigned == ThreadRole::Bootstrap
            }
            ThreadRole::Bootstrap => true,
            ThreadRole::Worker => false,
        }
    }

    fn origin(&self) -> Origin {
        if self.excluded.get() {
            Origin::Excluded
        } else if self.is_bootstrap() {
            Origin::Bootstrap
        } else {
            Origin::Worker
        }
    }
}

thread_local! {
    static THREAD_STATE: ThreadState = ThreadState::default();
}

/// Excludes this thread's allocations from heap accounting until dropped, restoring the previous state.
#[doc(hidden)]
#[must_use = "the thread stays excluded only while this guard is alive"]
#[non_exhaustive]
#[derive(Debug)]
pub struct ThreadExclusion {
    previous: bool,
}

impl Drop for ThreadExclusion {
    fn drop(&mut self) {
        let previous = self.previous;
        let _ = THREAD_STATE.try_with(|state| state.excluded.set(previous));
    }
}

/// Excludes this thread's allocations from [`Counting`](super::Counting) until dropped, restoring the previous state.
///
/// Exclusion is recorded per allocation at allocation time: blocks allocated while
/// excluded stay uncounted if reallocated or freed on a counted thread, and blocks
/// allocated on a counted thread stay counted if reallocated or freed on an excluded
/// thread.
#[doc(hidden)]
pub fn exclude_current_thread() -> ThreadExclusion {
    let previous = THREAD_STATE
        .try_with(|state| state.excluded.replace(true))
        .unwrap_or(false);
    ThreadExclusion { previous }
}

/// Spawns a harness thread whose allocations are excluded from [`Counting`](super::Counting),
/// waiting until thread startup completes and exclusion is active.
///
/// # Errors
///
/// Returns any OS thread-creation error from [`Builder::spawn`].
#[doc(hidden)]
pub fn spawn_excluded<F>(name: &str, f: F) -> io::Result<JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    let _exclusion = exclude_current_thread();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
    let handle = Builder::new().name(name.to_owned()).spawn(move || {
        let _exclusion = exclude_current_thread();
        let _ = ready_tx.send(());
        drop(ready_tx);
        f();
    })?;
    let _ = ready_rx.recv();
    Ok(handle)
}

pub(super) fn current_origin() -> Origin {
    THREAD_STATE
        .try_with(ThreadState::origin)
        .unwrap_or(Origin::Worker)
}

pub(super) fn is_bootstrap_thread() -> bool {
    THREAD_STATE
        .try_with(ThreadState::is_bootstrap)
        .unwrap_or(false)
}

pub(super) fn insert_bootstrap(ptr: *mut u8) -> bool {
    BOOTSTRAP_REGISTRY.insert(ptr.addr())
}

pub(super) fn insert_excluded(ptr: *mut u8) -> bool {
    REGISTRY.insert(ptr.addr())
}

pub(super) fn take_origin(ptr: *mut u8) -> Origin {
    let addr = ptr.addr();
    if REGISTRY.take(addr) {
        return Origin::Excluded;
    }
    if BOOTSTRAP_REGISTRY.take(addr) {
        return Origin::Bootstrap;
    }
    Origin::Worker
}

struct ExcludedRegistry {
    locked: AtomicBool,
    live: AtomicUsize,
    set: UnsafeCell<ExcludedSet>,
}

// SAFETY: `ExcludedRegistry` serializes all mutable access to `set` through `locked`.
unsafe impl Sync for ExcludedRegistry {}

impl ExcludedRegistry {
    const fn new() -> Self {
        Self {
            locked: AtomicBool::new(false),
            live: AtomicUsize::new(0),
            set: UnsafeCell::new(ExcludedSet::new()),
        }
    }

    fn insert(&self, addr: usize) -> bool {
        self.with_lock(|set| set.insert(addr))
    }

    fn take(&self, addr: usize) -> bool {
        if self.live.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.with_lock(|set| set.remove(addr))
    }

    fn with_lock<R, F: FnOnce(&mut ExcludedSet) -> R>(&self, f: F) -> R {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }
        // SAFETY: `self.locked` guarantees exclusive mutable access to `self.set`,
        // and `ExcludedSet` calls `System` directly without re-entering `Counting`.
        let set = unsafe { &mut *self.set.get() };
        let result = f(set);
        self.live.store(set.len, Ordering::Release);
        self.locked.store(false, Ordering::Release);
        result
    }
}

pub(super) struct ExcludedSet {
    pub(super) heap_ptr: *mut usize,
    pub(super) cap: usize,
    pub(super) len: usize,
    inline: [usize; Self::INLINE_CAP],
}

impl ExcludedSet {
    const ALIGN_SHIFT: u32 = 3;
    pub(super) const EMPTY: usize = 0;
    const GROWTH_FACTOR: usize = 2;
    pub(super) const INLINE_CAP: usize = 256;
    const MAX_LOAD_FACTOR_DENOM: usize = 2;
    const MIX_MUL: usize = 0x045d_9f3b;
    const MIX_SHIFT: u32 = 16;

    pub(super) const fn new() -> Self {
        Self {
            heap_ptr: ptr::null_mut(),
            cap: Self::INLINE_CAP,
            len: 0,
            inline: [Self::EMPTY; Self::INLINE_CAP],
        }
    }

    fn grow(&mut self) {
        let Some(new_cap) = self.cap.checked_mul(Self::GROWTH_FACTOR) else {
            return;
        };
        let Ok(new_layout) = Layout::array::<usize>(new_cap) else {
            return;
        };
        // SAFETY: `new_layout` is non-zero sized and zeroing sets every slot to `Self::EMPTY`.
        let raw = unsafe { System.alloc_zeroed(new_layout) };
        if raw.is_null() {
            return;
        }
        let new_ptr = raw.cast::<usize>();
        let new_mask = new_cap - 1;
        // SAFETY: `new_ptr` was just allocated for `new_cap` slots and is exclusively owned.
        let new_slots = unsafe { slice::from_raw_parts_mut(new_ptr, new_cap) };
        for &entry in self.slots() {
            if entry != Self::EMPTY {
                let mut idx = Self::hash_slot(entry, new_mask);
                while new_slots[idx] != Self::EMPTY {
                    idx = (idx + 1) & new_mask;
                }
                new_slots[idx] = entry;
            }
        }
        if self.heap_ptr.is_null() {
            self.inline.fill(Self::EMPTY);
        } else {
            self.release_heap();
        }
        self.heap_ptr = new_ptr;
        self.cap = new_cap;
    }

    pub(super) const fn hash_slot(addr: usize, mask: usize) -> usize {
        let mut mixed = addr.wrapping_shr(Self::ALIGN_SHIFT);
        mixed ^= mixed.wrapping_shr(Self::MIX_SHIFT);
        mixed = mixed.wrapping_mul(Self::MIX_MUL);
        mixed ^= mixed.wrapping_shr(Self::MIX_SHIFT);
        mixed & mask
    }

    pub(super) fn insert(&mut self, addr: usize) -> bool {
        if addr == Self::EMPTY {
            return false;
        }
        if (self.len + 1).saturating_mul(Self::MAX_LOAD_FACTOR_DENOM) > self.cap {
            self.grow();
        }
        if self.len + 1 >= self.cap {
            return false;
        }
        let mask = self.cap - 1;
        let slots = self.slots_mut();
        let mut idx = Self::hash_slot(addr, mask);
        loop {
            let entry = slots[idx];
            if entry == Self::EMPTY {
                slots[idx] = addr;
                self.len += 1;
                return true;
            }
            if entry == addr {
                return true;
            }
            idx = (idx + 1) & mask;
        }
    }

    fn release_heap(&mut self) {
        if let Ok(old_layout) = Layout::array::<usize>(self.cap) {
            // SAFETY: `self.heap_ptr` was allocated via `System.alloc_zeroed` with `old_layout`.
            unsafe { System.dealloc(self.heap_ptr.cast::<u8>(), old_layout) };
        }
        self.heap_ptr = ptr::null_mut();
        self.cap = Self::INLINE_CAP;
    }

    pub(super) fn remove(&mut self, addr: usize) -> bool {
        if addr == Self::EMPTY || self.len == 0 {
            return false;
        }
        let mask = self.cap - 1;
        let slots = self.slots_mut();
        let mut idx = Self::hash_slot(addr, mask);
        loop {
            let entry = slots[idx];
            if entry == Self::EMPTY {
                return false;
            }
            if entry == addr {
                break;
            }
            idx = (idx + 1) & mask;
        }

        let mut hole = idx;
        let mut cursor = (hole + 1) & mask;
        loop {
            let next = slots[cursor];
            if next == Self::EMPTY {
                slots[hole] = Self::EMPTY;
                break;
            }
            let ideal = Self::hash_slot(next, mask);
            if (hole.wrapping_sub(ideal) & mask) < (cursor.wrapping_sub(ideal) & mask) {
                slots[hole] = next;
                hole = cursor;
            }
            cursor = (cursor + 1) & mask;
        }

        self.len -= 1;
        if self.len == 0 && !self.heap_ptr.is_null() {
            self.release_heap();
        }
        true
    }

    const fn slots(&self) -> &[usize] {
        if self.heap_ptr.is_null() {
            &self.inline
        } else {
            // SAFETY: `heap_ptr` points to `self.cap` `usize` slots allocated via `System`.
            unsafe { slice::from_raw_parts(self.heap_ptr, self.cap) }
        }
    }

    const fn slots_mut(&mut self) -> &mut [usize] {
        if self.heap_ptr.is_null() {
            &mut self.inline
        } else {
            // SAFETY: `heap_ptr` points to `self.cap` `usize` slots with exclusive access.
            unsafe { slice::from_raw_parts_mut(self.heap_ptr, self.cap) }
        }
    }
}
