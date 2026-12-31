use std::num::NonZeroU32;

use kithara_sync::Tempo;
use num_traits::ToPrimitive;

use super::event::{Binding, CycleReject, DestinationId};
use crate::consts::{
    CYCLE_MARGIN_FRAMES, CYCLE_MAX_LEAD_FRAMES, CYCLE_RELEASE_RECORDS, CYCLES, DESTINATIONS,
    EVENTS, OUTSTANDING, RELEASES,
};

/// The declared bounds every cycle admission is proven against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CycleLimits {
    sample_rate: u32,
    max_block_frames: u32,
}

impl CycleLimits {
    /// Greatest lead a destination can declare, in frames.
    pub const MAX_LEAD: u32 = CYCLE_MAX_LEAD_FRAMES;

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

    /// Greatest records one cycle writes for one destination in one block,
    /// its release records included.
    ///
    /// # Errors
    /// Returns [`CycleReject::Overflow`] when `period` is not finite and
    /// positive, when the sample rate is zero, or when the bound is not a `u32`.
    pub fn per_block(self, period: f64, events: usize) -> Result<u32, CycleReject> {
        self.occurrences(period, events, self.max_block_frames + CYCLE_MARGIN_FRAMES)?
            .checked_add(CYCLE_RELEASE_RECORDS)
            .ok_or(CycleReject::Overflow)
    }

    /// Greatest occurrences of one cycle that wait for their dispatch frame.
    ///
    /// # Errors
    /// Returns the faults of [`Self::per_block`].
    pub fn outstanding(self, period: f64, events: usize) -> Result<u32, CycleReject> {
        let window = CYCLE_MAX_LEAD_FRAMES + CYCLE_MARGIN_FRAMES + self.max_block_frames;
        self.occurrences(period, events, window)
    }

    /// Occurrences of one cycle inside a window of `window` frames, at the
    /// greatest tempo a tempo step reaches. The window counts one whole
    /// period past its last complete one.
    fn occurrences(self, period: f64, events: usize, window: u32) -> Result<u32, CycleReject> {
        let rate = NonZeroU32::new(self.sample_rate).ok_or(CycleReject::Overflow)?;
        if !(period.is_finite() && period > 0.0) {
            return Err(CycleReject::Overflow);
        }
        let beats = f64::from(window) * Tempo::MAX.beats_per_second() / f64::from(rate.get());
        let events = u32::try_from(events).map_err(|_| CycleReject::Overflow)?;
        let bound = ((beats / period).ceil() + 1.0) * f64::from(events);
        if bound.is_finite() && bound <= f64::from(u32::MAX) {
            bound.to_u32().ok_or(CycleReject::Overflow)
        } else {
            Err(CycleReject::Overflow)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    destination: DestinationId,
    lead: u32,
    events: u32,
    cycles: u8,
}

/// The capacity rejection of a destination that holds more than it may.
fn excess(held: &Held) -> Option<CycleReject> {
    let releases = u32::from(held.cycles);
    let events =
        (held.events > bound(EVENTS)).then(|| over("destination events", held.events, EVENTS));
    events.or_else(|| {
        (releases > bound(RELEASES)).then(|| over("destination releases", releases, RELEASES))
    })
}

/// Output storage that the active cycles reserved. A destination keeps one
/// lead from its first binding to its last release.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Reservation {
    cycles: u8,
    held: [Option<Held>; DESTINATIONS],
}

fn bound(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn over(resource: &'static str, required: u32, available: usize) -> CycleReject {
    CycleReject::Capacity {
        resource,
        required,
        available: u32::try_from(available).unwrap_or(u32::MAX),
    }
}

impl Reservation {
    /// Reserves the storage of one cycle, or refuses it and stays unchanged.
    /// The bindings name distinct destinations: `validate_bindings` proves it.
    ///
    /// # Errors
    /// Returns [`CycleReject::LeadChanged`] when a destination is bound with
    /// another lead, and [`CycleReject::Capacity`] when a declared bound is
    /// exceeded. The checks run in this order: outstanding occurrences,
    /// cycles, destinations, destination events, destination releases.
    pub(crate) fn reserve(
        &mut self,
        limits: CycleLimits,
        period: f64,
        events: usize,
        bindings: &[Binding],
    ) -> Result<(), CycleReject> {
        let per_block = limits.per_block(period, events)?;
        let outstanding = limits.outstanding(period, events)?;
        if outstanding > bound(OUTSTANDING) {
            return Err(over("outstanding occurrences", outstanding, OUTSTANDING));
        }
        let mut next = *self;
        next.cycles = next.cycles.saturating_add(1);
        let mut fresh: Vec<Held> = Vec::new();
        for binding in bindings {
            let (destination, lead) = (binding.destination, binding.lead);
            match next.held(destination) {
                Some(held) if held.lead != lead => {
                    return Err(CycleReject::LeadChanged(destination));
                }
                Some(held) => {
                    held.events = held.events.saturating_add(per_block);
                    held.cycles = held.cycles.saturating_add(1);
                }
                None => fresh.push(Held {
                    destination,
                    lead,
                    events: per_block,
                    cycles: 1,
                }),
            }
        }
        let cycles = u32::from(next.cycles);
        if cycles > bound(CYCLES) {
            return Err(over("cycles", cycles, CYCLES));
        }
        let destinations = next
            .held
            .iter()
            .flatten()
            .count()
            .saturating_add(fresh.len());
        let available = u32::try_from(destinations).unwrap_or(u32::MAX);
        if available > bound(DESTINATIONS) {
            return Err(over("destinations", available, DESTINATIONS));
        }
        if let Some(excess) = next.held.iter().flatten().find_map(excess) {
            return Err(excess);
        }
        for held in fresh {
            let free = next
                .held
                .iter_mut()
                .find(|held| held.is_none())
                .ok_or(CycleReject::Overflow)?;
            *free = Some(held);
        }
        *self = next;
        Ok(())
    }

    /// Holds the storage of a replacement snapshot next to the active one
    /// for `bindings`, or refuses with [`CycleReject::Capacity`] and stays
    /// unchanged.
    pub(crate) fn grow(
        &mut self,
        limits: CycleLimits,
        period: f64,
        events: usize,
        bindings: &[Binding],
    ) -> Result<(), CycleReject> {
        let per_block = limits.per_block(period, events)?;
        for binding in bindings {
            let total = self
                .position(binding.destination)
                .and_then(|index| self.held[index])
                .map_or(per_block, |held| held.events.saturating_add(per_block));
            if total > bound(EVENTS) {
                return Err(over("destination events", total, EVENTS));
            }
        }
        self.slide(i64::from(per_block), bindings);
        Ok(())
    }

    /// Drops the storage of the `events` events of one snapshot for `bindings`.
    pub(crate) fn shrink(
        &mut self,
        limits: CycleLimits,
        period: f64,
        events: usize,
        bindings: &[Binding],
    ) {
        if let Ok(per_block) = limits.per_block(period, events) {
            self.slide(-i64::from(per_block), bindings);
        }
    }

    fn slide(&mut self, delta: i64, bindings: &[Binding]) {
        bindings
            .iter()
            .filter_map(|binding| self.held(binding.destination))
            .for_each(|held| held.events = held.events.saturating_add_signed(delta));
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
        self.slide(-i64::from(per_block), bindings);
        self.cycles = self.cycles.saturating_sub(1);
        bindings
            .iter()
            .filter_map(|binding| self.held(binding.destination))
            .for_each(|held| held.cycles = held.cycles.saturating_sub(1));
        self.held
            .iter_mut()
            .filter(|held| held.is_some_and(|held| held.cycles == 0))
            .for_each(|held| *held = None);
    }

    fn held(&mut self, destination: DestinationId) -> Option<&mut Held> {
        let index = self.position(destination)?;
        self.held[index].as_mut()
    }

    fn position(&self, destination: DestinationId) -> Option<usize> {
        self.held
            .iter()
            .position(|held| held.is_some_and(|held| held.destination == destination))
    }
}
