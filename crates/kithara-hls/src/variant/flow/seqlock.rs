use std::{
    hint::spin_loop,
    sync::atomic::{AtomicU32, AtomicU64, Ordering, fence},
};

/// Shared generation-tagged `{segment, anchor}` atomics for anchor cells.
pub(super) struct AnchorSlot {
    pub(super) segment: AtomicU32,
    pub(super) active: AtomicU64,
    pub(super) anchor: AtomicU64,
    next_gen: AtomicU64,
}

impl AnchorSlot {
    pub(super) const fn new() -> Self {
        Self {
            segment: AtomicU32::new(0),
            active: AtomicU64::new(0),
            anchor: AtomicU64::new(0),
            next_gen: AtomicU64::new(0),
        }
    }

    pub(super) fn clear(&self) {
        self.active.store(0, Ordering::Release);
    }

    pub(super) fn clear_if_generation(&self, generation: u64) -> bool {
        self.active
            .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Wraps around 2^64 generations, treated as practically unreachable; 0 stays reserved to mean
    /// absent.
    pub(super) fn next_gen(&self) -> u64 {
        let generation = self
            .next_gen
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        if generation == 0 {
            self.next_gen
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1)
        } else {
            generation
        }
    }
}

/// Single-writer seqlock version counter: even = stable, odd = write in progress. The
/// body writers serialize through the layout metadata lock; readers retry torn snapshots.
struct SeqVersion {
    version: AtomicU32,
}

impl SeqVersion {
    const fn new() -> Self {
        Self {
            version: AtomicU32::new(0),
        }
    }

    fn begin(&self) {
        self.version.fetch_add(1, Ordering::AcqRel);
    }

    fn end(&self) {
        self.version.fetch_add(1, Ordering::Release);
    }

    /// Pins the relaxed body loads with an acquire fence before the version recheck, since `AArch64`
    /// load-load reordering could otherwise accept a torn snapshot from a concurrent writer.
    fn read<T>(&self, f: impl Fn() -> T) -> T {
        loop {
            let start = self.version.load(Ordering::Acquire);
            if start & 1 == 0 {
                let out = f();
                fence(Ordering::Acquire);
                if self.version.load(Ordering::Acquire) == start {
                    return out;
                }
            }
            spin_loop();
        }
    }
}

/// A generation-tagged seqlock cell holding `{segment, anchor}` plus a
/// present/absent generation. The body (`segment`/`anchor`) is written only by
/// serialized layout metadata path; `active` is the present generation
/// (0 = `None`), which off-RT consumers may CAS to 0. Reads are lock-free and
/// allocation-free on both produce-core and off-RT threads.
pub(in crate::variant) struct SeqAnchorCell {
    slot: AnchorSlot,
    seq: SeqVersion,
}

#[derive(Clone, Copy)]
pub(in crate::variant) struct AnchorEntry {
    pub(in crate::variant) segment: u32,
    pub(in crate::variant) anchor: u64,
    pub(in crate::variant) generation: u64,
}

impl SeqAnchorCell {
    pub(in crate::variant) const fn new() -> Self {
        Self {
            slot: AnchorSlot::new(),
            seq: SeqVersion::new(),
        }
    }

    /// Coherent iff `active` still equals the snapshotted `generation` after the read; generations
    /// are monotonic, so there is no ABA.
    pub(in crate::variant) fn load(&self) -> Option<AnchorEntry> {
        loop {
            let generation = self.slot.active.load(Ordering::Acquire);
            if generation == 0 {
                return None;
            }
            let (segment, anchor) = self.seq.read(|| {
                (
                    self.slot.segment.load(Ordering::Relaxed),
                    self.slot.anchor.load(Ordering::Relaxed),
                )
            });
            if self.slot.active.load(Ordering::Acquire) == generation {
                return Some(AnchorEntry {
                    segment,
                    anchor,
                    generation,
                });
            }
            spin_loop();
        }
    }

    /// Rebase under the same writer serialization as SET, preserving concurrent clears.
    fn rebase(&self, entry: AnchorEntry) {
        if self.slot.active.load(Ordering::Acquire) != entry.generation {
            return;
        }
        let generation = self.slot.next_gen();
        self.seq.begin();
        self.slot.segment.store(entry.segment, Ordering::Relaxed);
        self.slot.anchor.store(entry.anchor, Ordering::Relaxed);
        let _ = self.slot.active.compare_exchange(
            entry.generation,
            generation,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        self.seq.end();
    }

    /// Serialized base publish. Hides the demand (`active = 0`) for the
    /// duration of the body write so a racing off-RT reader never pairs a fresh
    /// generation with a half-written body.
    pub(in crate::variant) fn set(&self, segment: u32, anchor: u64) {
        let generation = self.slot.next_gen();
        self.slot.active.store(0, Ordering::Release);
        self.seq.begin();
        self.slot.segment.store(segment, Ordering::Relaxed);
        self.slot.anchor.store(anchor, Ordering::Relaxed);
        self.seq.end();
        self.slot.active.store(generation, Ordering::Release);
    }

    delegate::delegate! {
        to self.slot {
            pub(in crate::variant) fn clear(&self);
            fn clear_if_generation(&self, generation: u64) -> bool;
        }
    }
}

/// Lock-free, allocation-free seek-alias snapshot. Layout metadata publication
/// serializes base writes to [`SeqAnchorCell`]; `exact_anchor` is
/// resolved off-RT and tagged with the base generation it belongs to, so a
/// stale resolver can never attach an exact anchor to a newer alias base.
pub(in crate::variant) struct AtomicSeekAlias {
    /// Resolved exact anchor (`u64::MAX` = none).
    exact_anchor: AtomicU64,
    /// Base generation `exact_anchor` belongs to (0 = none).
    exact_gen: AtomicU64,
    base: SeqAnchorCell,
}

#[derive(Clone, Copy)]
pub(in crate::variant) struct AliasSnapshot {
    pub(in crate::variant) exact_anchor: Option<u64>,
    pub(in crate::variant) segment: u32,
    pub(in crate::variant) anchor: u64,
    pub(in crate::variant) generation: u64,
}

impl AliasSnapshot {
    pub(in crate::variant) fn covers_position(self, pos: u64) -> bool {
        pos == self.anchor || self.exact_anchor == Some(pos)
    }
}

impl AtomicSeekAlias {
    const NONE_ANCHOR: u64 = u64::MAX;

    pub(in crate::variant) const fn new() -> Self {
        Self {
            base: SeqAnchorCell::new(),
            exact_anchor: AtomicU64::new(Self::NONE_ANCHOR),
            exact_gen: AtomicU64::new(0),
        }
    }

    pub(in crate::variant) fn clear(&self) {
        self.base.clear();
        self.exact_gen.store(0, Ordering::Release);
        self.exact_anchor
            .store(Self::NONE_ANCHOR, Ordering::Relaxed);
    }

    pub(in crate::variant) fn clear_if_generation(&self, generation: u64) -> bool {
        if !self.base.clear_if_generation(generation) {
            return false;
        }
        let _ = self
            .exact_gen
            .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Acquire);
        true
    }

    /// Accepts `exact_anchor` only when its tag matches the live base generation; a stale
    /// resolver's mismatching tag is ignored.
    pub(in crate::variant) fn load(&self) -> Option<AliasSnapshot> {
        let base = self.base.load()?;
        let exact_anchor = if self.exact_gen.load(Ordering::Acquire) == base.generation {
            match self.exact_anchor.load(Ordering::Relaxed) {
                Self::NONE_ANCHOR => None,
                value => Some(value),
            }
        } else {
            None
        };
        Some(AliasSnapshot {
            exact_anchor,
            generation: base.generation,
            segment: base.segment,
            anchor: base.anchor,
        })
    }

    pub(in crate::variant) fn rebase(&self, alias: AliasSnapshot) {
        self.base.rebase(AnchorEntry {
            segment: alias.segment,
            anchor: alias.anchor,
            generation: alias.generation,
        });
    }

    /// Off-RT: attach a resolved exact anchor to the matching base demand. A
    /// no-op if the base no longer matches; the generation tag makes a stale
    /// store harmless (the reader rejects a mismatching tag).
    pub(in crate::variant) fn resolve(&self, segment: u32, anchor: u64, exact_anchor: u64) {
        let Some(base) = self.base.load() else {
            return;
        };
        if base.segment != segment || base.anchor != anchor {
            return;
        }
        self.exact_anchor.store(exact_anchor, Ordering::Relaxed);
        self.exact_gen.store(base.generation, Ordering::Release);
    }

    /// Publish under layout metadata serialization; clears any prior exact
    /// anchor before the new generation goes live.
    pub(in crate::variant) fn set(&self, anchor: u64, segment: u32) {
        self.exact_gen.store(0, Ordering::Release);
        self.exact_anchor
            .store(Self::NONE_ANCHOR, Ordering::Relaxed);
        self.base.set(segment, anchor);
    }
}

/// `Option<u64>` packed into a single atomic, `u64::MAX` reserved for `None`
/// (a `2^64 - 1` byte offset is unreachable). Multi-writer-safe and
/// allocation-free on both read and clear.
pub(in crate::variant) struct AtomicOptU64 {
    value: AtomicU64,
}

impl AtomicOptU64 {
    /// Reserved `None` marker (see the struct doc above).
    const NONE_VALUE: u64 = u64::MAX;

    pub(in crate::variant) fn clear_if(&self, expected: u64) -> bool {
        self.value
            .compare_exchange(
                expected,
                Self::NONE_VALUE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    pub(in crate::variant) fn load(&self) -> Option<u64> {
        match self.value.load(Ordering::Acquire) {
            Self::NONE_VALUE => None,
            value => Some(value),
        }
    }

    pub(in crate::variant) const fn none() -> Self {
        Self {
            value: AtomicU64::new(Self::NONE_VALUE),
        }
    }

    pub(in crate::variant) fn store(&self, value: Option<u64>) {
        self.value
            .store(value.unwrap_or(Self::NONE_VALUE), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn alias_rebase_preserves_clears_and_rejects_stale_generations() {
        let alias = AtomicSeekAlias::new();
        alias.set(100, 2);
        alias.resolve(2, 100, 900);
        let mut previous = alias.load().expect("alias");
        previous.anchor = 132;
        previous.segment = 3;
        alias.rebase(previous);
        let current = alias.load().expect("rebased alias");
        assert_eq!(
            (current.segment, current.anchor, current.exact_anchor),
            (3, 132, None)
        );
        assert_ne!(current.generation, previous.generation);
        assert!(!alias.clear_if_generation(previous.generation));
        alias.clear();
        alias.rebase(current);
        assert!(alias.load().is_none());
        alias.set(700, 7);
        alias.rebase(current);
        let current = alias.load().expect("new seek survives stale rebase");
        assert_eq!((current.segment, current.anchor), (7, 700));
    }

    #[kithara::test]
    fn next_gen_is_monotonic_from_zero() {
        let slot = AnchorSlot::new();
        assert_eq!(slot.next_gen(), 1);
        assert_eq!(slot.next_gen(), 2);
        assert_eq!(slot.next_gen(), 3);
    }

    #[kithara::test]
    fn next_gen_skips_zero_on_wrap() {
        let slot = AnchorSlot::new();
        slot.next_gen.store(u64::MAX, Ordering::Relaxed);
        assert_eq!(slot.next_gen(), 1);
        assert_eq!(slot.next_gen(), 2);
    }
}
