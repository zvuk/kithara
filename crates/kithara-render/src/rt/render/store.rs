use firewheel::node::ProcStore;
use kithara_command::Seq;

use crate::bridge::{FxRackSnapshot, FxSlotChange};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BlockFxChange {
    pub(crate) change: FxSlotChange,
    pub(crate) seq: Seq,
    pub(crate) revision: u64,
    pub(crate) offset: usize,
}

#[derive(Clone, Copy, Debug)]
struct ParamCell {
    authority: Option<Seq>,
    value: f64,
    revision: u64,
}

/// Preallocated processor-store state carrying effective manual parameter values
/// for every FX slot in the session rack, plus timed changes of the current block.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct FxSlotStore {
    before: Box<[ParamCell]>,
    current: Box<[ParamCell]>,
    slot_offsets: Box<[usize]>,
    slot_revisions: Box<[u64]>,
    block_changes: Vec<BlockFxChange>,
    #[field(get, copy, vis = "pub(crate)")]
    has_block_changes: bool,
    #[field(get, copy, vis = "pub(crate)")]
    before_revision: u64,
    #[field(get, copy, vis = "pub(crate)")]
    revision: u64,
}

#[derive(Debug)]
struct FxSlotStoreSlot(Option<FxSlotStore>);

impl FxSlotStore {
    #[must_use]
    pub(crate) fn new(initial: &FxRackSnapshot, root_capacity: usize) -> Self {
        let n_slots = initial.slots().len();
        let mut offsets = Vec::with_capacity(n_slots.saturating_add(1));
        offsets.push(0);
        let mut cells = Vec::new();
        for slot in initial.slots() {
            cells.extend(slot.params().iter().map(|p| ParamCell {
                authority: p.authority(),
                value: p.value(),
                revision: 1,
            }));
            offsets.push(cells.len());
        }
        let cap = root_capacity.saturating_mul(cells.len());
        let current = cells.into_boxed_slice();
        Self {
            before: current.clone(),
            current,
            slot_offsets: offsets.into_boxed_slice(),
            slot_revisions: vec![1_u64; n_slots].into_boxed_slice(),
            block_changes: Vec::with_capacity(cap),
            has_block_changes: false,
            before_revision: 1,
            revision: 1,
        }
    }

    pub(crate) fn before_param(&self, slot: usize, idx: usize) -> Option<(f64, Option<Seq>, u64)> {
        let flat = self.flat_index(slot, idx)?;
        let src = if self.has_block_changes {
            &self.before
        } else {
            &self.current
        };
        let cell = src[flat];
        Some((cell.value, cell.authority, cell.revision))
    }

    /// Clears block-local change flags in O(1) before transport processes due root batches.
    pub fn begin_block(&mut self) {
        self.has_block_changes = false;
        self.before_revision = self.revision;
    }

    pub(crate) fn changes_at(&self, offset: usize) -> impl Iterator<Item = BlockFxChange> + '_ {
        let on = self.has_block_changes;
        self.block_changes
            .iter()
            .copied()
            .filter(move |e| on && e.offset == offset)
    }

    pub(crate) fn converge(&mut self, settled: &FxRackSnapshot) {
        self.revision = self.revision.saturating_add(1);
        let rev = self.revision;
        self.before_revision = rev;
        self.has_block_changes = false;
        self.block_changes.clear();
        self.slot_revisions.fill(rev);
        for (s_idx, slot) in settled.slots().iter().enumerate() {
            for (p_idx, p) in slot.params().iter().enumerate() {
                if let Some(flat) = self.flat_index(s_idx, p_idx) {
                    let cell = ParamCell {
                        authority: p.authority(),
                        value: p.value(),
                        revision: rev,
                    };
                    self.current[flat] = cell;
                    self.before[flat] = cell;
                }
            }
        }
    }

    fn flat_index(&self, slot: usize, index: usize) -> Option<usize> {
        let start = *self.slot_offsets.get(slot)?;
        let end = *self.slot_offsets.get(slot.checked_add(1)?)?;
        let flat = start.checked_add(index)?;
        (flat < end).then_some(flat)
    }

    pub(crate) fn frames_until_change(&self, cursor: usize, frames: usize) -> usize {
        if !self.has_block_changes {
            return frames.saturating_sub(cursor);
        }
        self.block_changes
            .iter()
            .find(|e| e.offset > cursor && e.offset < frames)
            .map_or_else(|| frames.saturating_sub(cursor), |e| e.offset - cursor)
    }

    pub(crate) fn next_slot_change_offset(&self, slot: usize, cur: usize, frames: usize) -> usize {
        if !self.has_block_changes {
            return frames;
        }
        self.block_changes
            .iter()
            .find(|e| e.change.slot == slot && e.offset > cur && e.offset < frames)
            .map_or(frames, |e| e.offset)
    }

    pub(crate) fn param_count(&self, slot: usize) -> usize {
        self.slot_offsets
            .windows(2)
            .nth(slot)
            .map_or(0, |w| w[1].saturating_sub(w[0]))
    }

    /// Records one applied change at `offset` in the current block without allocating.
    pub fn record_change(&mut self, offset: usize, seq: Seq, change: FxSlotChange) {
        let Some(flat) = self.flat_index(change.slot, change.change.index) else {
            return;
        };
        if !self.has_block_changes {
            if self.block_changes.capacity() == 0 {
                return;
            }
            self.before.copy_from_slice(&self.current);
            self.block_changes.clear();
            self.has_block_changes = true;
        }
        let key = (change.slot, change.change.index);
        let pos = self
            .block_changes
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, e)| e.offset == offset)
            .find(|(_, e)| (e.change.slot, e.change.change.index) == key)
            .map(|(i, _)| i);
        if pos.is_none() && self.block_changes.len() >= self.block_changes.capacity() {
            return;
        }
        self.revision = self.revision.saturating_add(1);
        let rev = self.revision;
        if let Some(slot_rev) = self.slot_revisions.get_mut(change.slot) {
            *slot_rev = rev;
        }
        self.current[flat] = ParamCell {
            authority: Some(seq),
            value: change.change.value,
            revision: rev,
        };
        let entry = BlockFxChange {
            change,
            seq,
            revision: rev,
            offset,
        };
        if let Some(i) = pos {
            self.block_changes[i] = entry;
        } else {
            self.block_changes.push(entry);
        }
    }

    pub(crate) fn slot_count(&self) -> usize {
        self.slot_offsets.len().saturating_sub(1)
    }

    pub(crate) fn slot_revision(&self, slot: usize) -> u64 {
        self.slot_revisions.get(slot).copied().unwrap_or(0)
    }

    pub(crate) fn value_at(&self, slot: usize, index: usize, offset: usize) -> Option<f64> {
        let flat = self.flat_index(slot, index)?;
        if !self.has_block_changes {
            return Some(self.current[flat].value);
        }
        let val = self
            .block_changes
            .iter()
            .rev()
            .find(|e| e.offset <= offset && e.change.slot == slot && e.change.change.index == index)
            .map_or(self.before[flat].value, |e| e.change.change.value);
        Some(val)
    }
}

#[doc(hidden)]
pub fn install_fx_slots(
    s: &mut ProcStore,
    i: &FxRackSnapshot,
    c: usize,
) -> Result<(), &'static str> {
    s.insert(FxSlotStoreSlot(Some(FxSlotStore::new(i, c))))
        .map_err(|_| "FX slot store already exists")
}

#[doc(hidden)]
pub fn converge_fx_slots(store: &mut ProcStore, s: &FxRackSnapshot) -> Result<(), &'static str> {
    if let Some(slot) = store.try_get_mut::<FxSlotStoreSlot>() {
        let fx = slot.0.as_mut().ok_or("FX slot store is checked out")?;
        fx.converge(s);
    }
    Ok(())
}

#[doc(hidden)]
#[must_use]
pub fn take_fx_slots(store: &mut ProcStore) -> Option<FxSlotStore> {
    store.try_get_mut::<FxSlotStoreSlot>()?.0.take()
}

#[doc(hidden)]
pub fn put_fx_slots(store: &mut ProcStore, fx: FxSlotStore) {
    if let Some(slot) = store.try_get_mut::<FxSlotStoreSlot>() {
        slot.0 = Some(fx);
    }
}

#[doc(hidden)]
#[must_use]
pub fn read_fx_slots(store: &ProcStore) -> Option<&FxSlotStore> {
    store.try_get::<FxSlotStoreSlot>()?.0.as_ref()
}
