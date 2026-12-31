use std::num::NonZeroU32;

use num_traits::ToPrimitive;

use super::{
    consts::{
        DESTINATION_EVENTS, DESTINATION_RELEASES, MAX_DESTINATIONS, MAX_LEAD_FRAMES,
        OUTSTANDING_EVENTS,
    },
    event::{Binding, CycleReject, DestinationId},
};

/// Greatest tempo a session tempo step can reach, in beats per second.
const MAX_TEMPO_BEATS_PER_SECOND: f64 = 1000.0 / 60.0;

/// Frames that the outstanding bound counts after the block and the lead.
const MARGIN_FRAMES: u32 = 2;

/// Release records that the per-block bound adds to the occurrences.
const RELEASE_RECORDS: u32 = 2;

/// Whole cycles that every window counts on top of its fraction.
const GUARD_CYCLES: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CycleLimits {
    sample_rate: u32,
    max_block_frames: u32,
}

impl CycleLimits {
    /// Session limits for a stream of `max_block_frames` frames at `sample_rate`.
    #[must_use]
    pub const fn new(sample_rate: u32, max_block_frames: u32) -> Self {
        Self {
            sample_rate,
            max_block_frames,
        }
    }

    /// The session sample rate in hertz.
    #[must_use]
    pub const fn sample_rate(self) -> u32 {
        self.sample_rate
    }

    /// The greatest block size of the stream in frames.
    #[must_use]
    pub const fn max_block_frames(self) -> u32 {
        self.max_block_frames
    }

    /// The greatest lead a destination can declare, in frames.
    #[must_use]
    pub const fn max_lead(self) -> u32 {
        MAX_LEAD_FRAMES
    }

    /// Greatest records one cycle writes for one destination in one block, its two release
    /// records included.
    ///
    /// # Errors
    ///
    /// Returns [`CycleReject::Overflow`] when `period` is not finite and positive, when
    /// `sample_rate` is zero, or when the bound is not a finite `u32`.
    pub fn per_block(self, period: f64, events: usize) -> Result<u32, CycleReject> {
        let window = self
            .max_block_frames
            .checked_add(RELEASE_RECORDS)
            .ok_or(CycleReject::Overflow)?;
        self.occurrences(period, events, window)?
            .checked_add(RELEASE_RECORDS)
            .ok_or(CycleReject::Overflow)
    }

    /// Greatest occurrences of one cycle that wait for their dispatch frame.
    ///
    /// # Errors
    ///
    /// Returns [`CycleReject::Overflow`] when `period` is not finite and positive, when
    /// `sample_rate` is zero, or when the bound is not a finite `u32`.
    pub fn outstanding(self, period: f64, events: usize) -> Result<u32, CycleReject> {
        let window = self
            .max_block_frames
            .checked_add(MAX_LEAD_FRAMES)
            .and_then(|frames| frames.checked_add(MARGIN_FRAMES))
            .ok_or(CycleReject::Overflow)?;
        self.occurrences(period, events, window)
    }

    fn occurrences(self, period: f64, events: usize, window: u32) -> Result<u32, CycleReject> {
        let rate = NonZeroU32::new(self.sample_rate).ok_or(CycleReject::Overflow)?;
        if !(period.is_finite() && period > 0.0) {
            return Err(CycleReject::Overflow);
        }
        let beats = f64::from(window) * MAX_TEMPO_BEATS_PER_SECOND / f64::from(rate.get());
        let cycles = (beats / period).ceil() + f64::from(GUARD_CYCLES);
        finite_u32(cycles * to_finite_f64(events)?)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Reservation {
    slots: [Option<Slot>; MAX_DESTINATIONS],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slot {
    destination: DestinationId,
    events: u32,
    cycles: u8,
}

impl Reservation {
    /// Reserves the storage of one cycle, or refuses it and stays unchanged.
    ///
    /// # Errors
    ///
    /// Returns [`CycleReject::Overflow`] when a bound does not fit a finite `u32`.
    /// Returns [`CycleReject::Capacity`] when a declared bound is exceeded. The `resource` names
    /// the first bound that fails: `outstanding occurrences`, `destinations`,
    /// `destination events`, or `destination releases`. `required` and `available` are `u32` counts.
    pub(crate) fn reserve(
        &mut self,
        limits: CycleLimits,
        period: f64,
        events: usize,
        bindings: &[Binding],
    ) -> Result<(), CycleReject> {
        let per_block = limits.per_block(period, events)?;
        let outstanding = limits.outstanding(period, events)?;
        let bound = distinct_destinations(bindings);
        let plan = self.plan(&bound, per_block, outstanding)?;
        for (destination, index) in bound.into_iter().zip(plan) {
            self.commit(destination, index, per_block);
        }
        Ok(())
    }

    /// Releases the storage of one cycle. An unknown destination changes nothing.
    pub(crate) fn release(
        &mut self,
        limits: CycleLimits,
        period: f64,
        events: usize,
        bindings: &[Binding],
    ) {
        let Ok(per_block) = limits.per_block(period, events) else {
            return;
        };
        for destination in distinct_destinations(bindings) {
            self.subtract(destination, per_block);
        }
    }

    /// Whether no cycle holds storage.
    #[must_use]
    pub(crate) const fn is_empty(self) -> bool {
        let mut index = 0;
        while index < self.slots.len() {
            if self.slots[index].is_some() {
                return false;
            }
            index += 1;
        }
        true
    }

    /// Checks every declared bound and returns the slot of each distinct destination of `bound`.
    fn plan(
        &self,
        bound: &[DestinationId],
        per_block: u32,
        outstanding: u32,
    ) -> Result<Vec<usize>, CycleReject> {
        let declared = usize_cap(OUTSTANDING_EVENTS);
        if outstanding > declared {
            return Err(over_capacity(
                "outstanding occurrences",
                outstanding,
                declared,
            ));
        }
        let indices: Vec<usize> = bound
            .iter()
            .map(|destination| self.position(*destination).unwrap_or(MAX_DESTINATIONS))
            .collect();
        let new = indices
            .iter()
            .filter(|index| **index == MAX_DESTINATIONS)
            .count();
        let used = MAX_DESTINATIONS - self.slots.iter().filter(|slot| slot.is_none()).count();
        let declared = usize_cap(MAX_DESTINATIONS);
        let destinations = count_u32(used.saturating_add(new))?;
        if destinations > declared {
            return Err(over_capacity("destinations", destinations, declared));
        }
        let declared = usize_cap(DESTINATION_EVENTS);
        let events = self.worst_events(per_block, &indices);
        if events > declared {
            return Err(over_capacity("destination events", events, declared));
        }
        let declared = usize_cap(DESTINATION_RELEASES);
        let releases = self.worst_cycles(&indices);
        if releases > declared {
            return Err(over_capacity("destination releases", releases, declared));
        }
        Ok(indices)
    }

    /// Each new destination takes the records of this one cycle, and each
    /// destination that is already bound takes them on top of its reservation.
    fn worst_events(&self, per_block: u32, indices: &[usize]) -> u32 {
        let mut worst = per_block;
        for (index, slot) in self.slots.iter().enumerate() {
            let Some(slot) = slot else {
                continue;
            };
            if indices.contains(&index) {
                worst = worst.max(slot.events.saturating_add(per_block));
            } else {
                worst = worst.max(slot.events);
            }
        }
        worst
    }

    fn worst_cycles(&self, indices: &[usize]) -> u32 {
        let mut worst = 1;
        for (index, slot) in self.slots.iter().enumerate() {
            let Some(slot) = slot else {
                continue;
            };
            let cycles = if indices.contains(&index) {
                slot.cycles.saturating_add(1)
            } else {
                slot.cycles
            };
            worst = worst.max(u32::from(cycles));
        }
        worst
    }

    fn subtract(&mut self, destination: DestinationId, events: u32) {
        let Some(index) = self.position(destination) else {
            return;
        };
        let Some(slot) = self.slots[index].as_mut() else {
            return;
        };
        slot.events = slot.events.saturating_sub(events);
        slot.cycles = slot.cycles.saturating_sub(1);
        if slot.events == 0 || slot.cycles == 0 {
            self.slots[index] = None;
        }
    }

    fn commit(&mut self, destination: DestinationId, index: usize, events: u32) {
        let index = if index < MAX_DESTINATIONS {
            index
        } else {
            let Some(free) = self.slots.iter().position(Option::is_none) else {
                return;
            };
            free
        };
        let slot = self.slots[index].get_or_insert(Slot {
            destination,
            events: 0,
            cycles: 0,
        });
        slot.events = slot.events.saturating_add(events);
        slot.cycles = slot.cycles.saturating_add(1);
    }

    fn position(&self, destination: DestinationId) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| slot.is_some_and(|held| held.destination == destination))
    }
}

fn distinct_destinations(bindings: &[Binding]) -> Vec<DestinationId> {
    let mut distinct: Vec<DestinationId> = Vec::new();
    for binding in bindings {
        if !distinct.contains(&binding.destination) {
            distinct.push(binding.destination);
        }
    }
    distinct
}

fn count_u32(count: usize) -> Result<u32, CycleReject> {
    u32::try_from(count).map_err(|_| CycleReject::Overflow)
}

fn usize_cap(cap: usize) -> u32 {
    u32::try_from(cap).map_or(u32::MAX, |value| value)
}

const fn over_capacity(resource: &'static str, required: u32, available: u32) -> CycleReject {
    CycleReject::Capacity {
        resource,
        required,
        available,
    }
}

fn to_finite_f64(value: usize) -> Result<f64, CycleReject> {
    let converted = value.to_f64().ok_or(CycleReject::Overflow)?;
    if converted.is_finite() {
        Ok(converted)
    } else {
        Err(CycleReject::Overflow)
    }
}

fn finite_u32(value: f64) -> Result<u32, CycleReject> {
    if !(value.is_finite() && value >= 0.0) {
        return Err(CycleReject::Overflow);
    }
    if value > f64::from(u32::MAX) {
        return Err(CycleReject::Overflow);
    }
    value.to_u32().ok_or(CycleReject::Overflow)
}
