use firewheel::node::ProcStore;
use kithara_command::Seq;
use kithara_effects::FxChoices;

use crate::bridge::{FxCellChange, FxRackSnapshot, FxSlotAddress};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BlockFxChange {
    pub(crate) change: FxCellChange,
    pub(crate) seq: Seq,
    pub(crate) revision: u64,
    pub(crate) offset: usize,
}

#[derive(Clone, Copy, Debug)]
struct ParamCell(Option<Seq>, f64, u64);

/// Revision, cell count, first cell and whether a selector leads the cells.
#[derive(Clone, Copy, Debug)]
struct SlotMeta(u64, usize, usize, bool);

/// Preallocated processor-store state carrying effective manual parameter values
/// for every session FX slot, rack and master, plus timed changes of the current block.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct FxSlotStore {
    before: Box<[ParamCell]>,
    current: Box<[ParamCell]>,
    slots: Box<[SlotMeta]>,
    /// Slots of the rack, which come first in `slots`; master slots follow.
    #[field(get, copy, vis = "pub(crate)")]
    rack_slots: usize,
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
        let mut slots: Vec<SlotMeta> = Vec::new();
        let mut cells: Vec<ParamCell> = Vec::new();
        let cell = |p: &crate::bridge::FxSlotParamSnapshot| ParamCell(p.authority(), p.value(), 1);
        for (_, s) in initial.slots() {
            let assignable = s.choices.is_some();
            slots.push(SlotMeta(1, s.cells().len(), cells.len(), assignable));
            cells.extend(s.cells().iter().map(cell));
        }
        let cap = root_capacity.saturating_mul(cells.len());
        let current = cells.into_boxed_slice();
        Self {
            before: current.clone(),
            current,
            slots: slots.into_boxed_slice(),
            rack_slots: initial.rack().len(),
            block_changes: Vec::with_capacity(cap),
            has_block_changes: false,
            before_revision: 1,
            revision: 1,
        }
    }

    pub(crate) fn before_param(
        &self,
        slot: FxSlotAddress,
        idx: usize,
    ) -> Option<(f64, Option<Seq>, u64)> {
        let s = [&self.current, &self.before][usize::from(self.has_block_changes)];
        let ParamCell(auth, val, rev) = s[self.flat_index(slot, idx)?];
        Some((val, auth, rev))
    }

    /// Clears block-local change flags in O(1) before transport processes due root batches.
    pub fn begin_block(&mut self) {
        (self.has_block_changes, self.before_revision) = (false, self.revision);
    }

    pub(crate) fn changes_at(&self, offset: usize) -> impl Iterator<Item = BlockFxChange> + '_ {
        let s = [&[][..], &self.block_changes][usize::from(self.has_block_changes)];
        s.iter().copied().filter(move |e| e.offset == offset)
    }

    pub(crate) fn converge(&mut self, settled: &FxRackSnapshot) {
        let rev = self.revision.saturating_add(1);
        (self.revision, self.before_revision, self.has_block_changes) = (rev, rev, false);
        self.block_changes.clear();
        for meta in &mut self.slots {
            meta.0 = rev;
        }
        for (address, slot) in settled.slots() {
            for (p_idx, p) in slot.cells().iter().enumerate() {
                if let Some(flat) = self.flat_index(address, p_idx) {
                    let cell = ParamCell(p.authority(), p.value(), rev);
                    (self.current[flat], self.before[flat]) = (cell, cell);
                }
            }
        }
    }

    fn flat_index(&self, slot: FxSlotAddress, index: usize) -> Option<usize> {
        let SlotMeta(_, len, start, _) = *self.meta(slot)?;
        (index < len).then(|| start.checked_add(index))?
    }

    /// The position of `slot` in `slots`, if its target holds it.
    fn slot_index(&self, slot: FxSlotAddress) -> Option<usize> {
        match slot {
            FxSlotAddress::Rack(index) => (index < self.rack_slots).then_some(index),
            FxSlotAddress::Master(index) => self
                .rack_slots
                .checked_add(index)
                .filter(|&at| at < self.slots.len()),
        }
    }

    /// Frames from `cur` to the next rack slot change in the block.
    /// Decks read only rack slots; master changes split their own nodes.
    pub(crate) fn frames_until_rack_change(&self, cur: usize, frames: usize) -> usize {
        if !self.has_block_changes {
            return frames.saturating_sub(cur);
        }
        let d = frames.saturating_sub(cur);
        let rack = |e: &&BlockFxChange| matches!(e.change.slot, FxSlotAddress::Rack(_));
        let bc = &self.block_changes;
        bc.iter()
            .filter(rack)
            .find(|e| e.offset > cur && e.offset < frames)
            .map_or(d, |e| e.offset - cur)
    }

    pub(crate) fn next_slot_change_offset(
        &self,
        slot: FxSlotAddress,
        cur: usize,
        frames: usize,
    ) -> usize {
        if !self.has_block_changes {
            return frames;
        }
        let hit = |e: &&BlockFxChange| e.change.slot == slot && e.offset > cur && e.offset < frames;
        let bc = &self.block_changes;
        bc.iter().find(hit).map_or(frames, |e| e.offset)
    }

    /// Records one applied change at `offset` in the current block without allocating.
    pub fn record_change(&mut self, offset: usize, seq: Seq, mut change: FxCellChange) {
        let (s, idx) = (change.slot, change.change.index);
        let Some(flat) = self.flat_index(s, idx) else {
            return;
        };
        if let Some(&SlotMeta(_, _, start, true)) = self.meta(s) {
            let ParamCell(_, selector, _) = self.current[start + FxChoices::SELECTOR];
            change.change.value = FxChoices::admit(selector, change.change);
        }
        if !self.has_block_changes {
            if self.block_changes.capacity() == 0 {
                return;
            }
            self.before.copy_from_slice(&self.current);
            self.block_changes.clear();
            self.has_block_changes = true;
        }
        let hit = |e: &BlockFxChange| (e.change.slot, e.change.change.index) == (s, idx);
        let rev_iter = self.block_changes.iter().enumerate().rev();
        let pos = rev_iter
            .take_while(|(_, e)| e.offset == offset)
            .find_map(|(i, e)| hit(e).then_some(i));
        if pos.is_none() && self.block_changes.len() >= self.block_changes.capacity() {
            return;
        }
        self.revision = self.revision.saturating_add(1);
        let revision = self.revision;
        if let Some(meta) = self.slot_index(s).and_then(|at| self.slots.get_mut(at)) {
            meta.0 = revision;
        }
        self.current[flat] = ParamCell(Some(seq), change.change.value, revision);
        let e = BlockFxChange {
            change,
            seq,
            revision,
            offset,
        };
        match pos {
            Some(i) => self.block_changes[i] = e,
            None => self.block_changes.push(e),
        }
    }

    pub(super) fn param_at(
        &self,
        slot: FxSlotAddress,
        index: usize,
        offset: usize,
    ) -> Option<(Option<Seq>, f64)> {
        let flat = self.flat_index(slot, index)?;
        if !self.has_block_changes {
            let ParamCell(seq, value, _) = self.current[flat];
            return Some((seq, value));
        }
        let found = self.block_changes.iter().rev().find(|e| {
            e.offset <= offset && (e.change.slot, e.change.change.index) == (slot, index)
        });
        let ParamCell(seq, value, _) = self.before[flat];
        Some(found.map_or((seq, value), |e| (Some(e.seq), e.change.change.value)))
    }

    delegate::delegate! {
        to self {
            #[expr($.map_or(0, |meta| meta.1))]
            #[call(meta)]
            pub(crate) fn param_count(&self, slot: FxSlotAddress) -> usize;
            #[expr($.map_or(0, |meta| meta.0))]
            #[call(meta)]
            pub(crate) fn slot_revision(&self, slot: FxSlotAddress) -> u64;
            #[expr($.map(|(_, value)| value))]
            #[call(param_at)]
            pub(crate) fn value_at(&self, slot: FxSlotAddress, index: usize, offset: usize) -> Option<f64>;
        }
    }

    fn meta(&self, slot: FxSlotAddress) -> Option<&SlotMeta> {
        self.slots.get(self.slot_index(slot)?)
    }
}

#[doc(hidden)]
pub fn install_fx_slots(
    s: &mut ProcStore,
    i: &FxRackSnapshot,
    c: usize,
) -> Result<(), &'static str> {
    let slot = FxSlotStoreSlot(Some(FxSlotStore::new(i, c)));
    s.insert(slot).map_err(|_| "FX slot store already exists")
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
