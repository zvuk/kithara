use std::{
    hint::spin_loop,
    sync::atomic::{AtomicU32, Ordering, fence},
};

use super::seqlock::{AnchorEntry, AnchorSlot};

/// Generation-tagged multi-writer seqlock for an optional `{segment, anchor}` demand.
/// Core seeks and off-core preparation serialize writes by CAS-acquiring an even version.
/// Short writes include the active generation, preventing lost updates between writers.
/// RT reads never spin: an odd or changed version returns `None` until the existing re-poll.
pub(in crate::variant) struct CasAnchorCell {
    slot: AnchorSlot,
    /// Seqlock version: even = stable, odd = a writer owns the body. Acquired
    /// with a CAS so two concurrent writers cannot both hold it.
    version: AtomicU32,
}

impl CasAnchorCell {
    pub(in crate::variant) const fn new() -> Self {
        Self {
            slot: AnchorSlot::new(),
            version: AtomicU32::new(0),
        }
    }

    /// Bails early under a writer's demand gate instead of spinning, then validates a fenced,
    /// version-sandwiched snapshot: an unchanged version and matching generation reject torn reads
    /// or entries a concurrent `clear` retired.
    pub(in crate::variant) fn load(&self) -> Option<AnchorEntry> {
        let start = self.version.load(Ordering::Acquire);
        if start & 1 != 0 {
            return None;
        }
        let generation = self.slot.active.load(Ordering::Acquire);
        if generation == 0 {
            return None;
        }
        let segment = self.slot.segment.load(Ordering::Relaxed);
        let anchor = self.slot.anchor.load(Ordering::Relaxed);
        fence(Ordering::Acquire);
        if self.version.load(Ordering::Acquire) != start {
            return None;
        }
        if self.slot.active.load(Ordering::Acquire) != generation {
            return None;
        }
        Some(AnchorEntry {
            segment,
            anchor,
            generation,
        })
    }

    /// Multi-writer publish. Acquires the version with a CAS (even -> odd); a
    /// racing writer retries. `active` and the body are written under the lock,
    /// so two writers' publishes serialize and never lost-update each other.
    ///
    /// Stores `active` as 0 before writing `segment`/`anchor`, hiding the entry from `load` until
    /// the write completes, so a stale `take_if(old)` cannot observe a torn update.
    pub(in crate::variant) fn set(&self, segment: u32, anchor: u64) {
        let held = loop {
            let cur = self.version.load(Ordering::Acquire);
            if cur & 1 == 0
                && self
                    .version
                    .compare_exchange_weak(
                        cur,
                        cur.wrapping_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
            {
                break cur.wrapping_add(1);
            }
            spin_loop();
        };
        let generation = self.slot.next_gen();
        self.slot.active.store(0, Ordering::Release);
        self.slot.segment.store(segment, Ordering::Relaxed);
        self.slot.anchor.store(anchor, Ordering::Relaxed);
        self.slot.active.store(generation, Ordering::Release);
        self.version.store(held.wrapping_add(1), Ordering::Release);
    }

    delegate::delegate! {
        to self.slot {
            pub(in crate::variant) fn clear(&self);
            pub(in crate::variant) fn clear_if_generation(&self, generation: u64) -> bool;
        }
    }
}
