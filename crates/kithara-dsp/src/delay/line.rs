use std::{
    num::NonZeroUsize,
    ops::{Deref, Range},
};

use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use num_traits::ToPrimitive;

use super::DelayError;
use crate::backend;

/// Planar frame history with one write cursor shared by every channel.
///
/// Reads come before writes of the same frames. A delay of `d` frames reads
/// `d` frames back, so valid delays are `1..=capacity`. A span of `n` frames
/// needs `n <= d` so feedback loops match their delay. Fresh or reset lines
/// hold silence. [`new`](Self::new) allocates storage once; reads, writes,
/// and resets never allocate.
pub struct DelayLine {
    samples: SampleBuffer,
    channels: NonZeroUsize,
    capacity: NonZeroUsize,
    cursor: usize,
    valid: usize,
}

impl std::fmt::Debug for DelayLine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DelayLine")
            .field("channels", &self.channels)
            .field("capacity", &self.capacity)
            .field("cursor", &self.cursor)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tap {
    whole: usize,
    fraction: f32,
}

impl Tap {
    /// Oldest frame the tap touches: the whole delay, or one past it when a
    /// fraction reaches the older neighbour.
    fn reach(self) -> usize {
        if self.fraction == 0.0 {
            self.whole
        } else {
            self.whole.wrapping_add(1)
        }
    }

    #[must_use]
    pub const fn whole(self) -> usize {
        self.whole
    }
}

impl DelayLine {
    /// Holds `capacity` frames of each of `channels` planes, taken from
    /// `pools`.
    ///
    /// # Errors
    /// [`PoolError`] when `channels × capacity` samples overflow or do not
    /// fit the region.
    pub fn new<S>(
        channels: NonZeroUsize,
        capacity: NonZeroUsize,
        pools: &PoolRegion<S>,
    ) -> Result<Self, PoolError>
    where
        S: HasPool<f32>,
    {
        Ok(Self {
            samples: pools.get_with_len::<f32>(channels.get().saturating_mul(capacity.get()))?,
            channels,
            capacity,
            cursor: 0,
            valid: 0,
        })
    }

    fn behind(&self, delay: usize) -> usize {
        let capacity = self.capacity.get();
        wrap(
            self.cursor
                .wrapping_add(capacity.wrapping_mul(2))
                .wrapping_sub(delay),
            capacity,
        )
    }

    #[must_use]
    pub const fn capacity(&self) -> NonZeroUsize {
        self.capacity
    }

    #[must_use]
    pub const fn channels(&self) -> NonZeroUsize {
        self.channels
    }

    fn plane(&self, channel: usize) -> Result<&[f32], DelayError> {
        let capacity = self.capacity.get();
        let start = channel.checked_mul(capacity).ok_or(DelayError::Shape)?;
        self.samples
            .get(start..start.wrapping_add(capacity))
            .ok_or(DelayError::Shape)
    }

    /// Fills `output` with `channel` at `tap`, starting at the next write.
    ///
    /// A fractional tap is the chord between the two neighbouring frames,
    /// `newer + fraction · (older − newer)`.
    ///
    /// # Errors
    /// [`DelayError::OutOfRange`] if `tap` exceeds this line's capacity.
    /// [`DelayError::Shape`] if `channel` is out of range or `output` exceeds
    /// [`Tap::whole`]. Errors leave `output` untouched.
    pub fn read(&self, channel: usize, tap: Tap, output: &mut [f32]) -> Result<(), DelayError> {
        if tap.reach() > self.capacity.get() {
            return Err(DelayError::OutOfRange);
        }
        if output.len() > tap.whole {
            return Err(DelayError::Shape);
        }
        let plane = self.plane(channel)?;
        if tap.reach() > self.valid {
            read_unfilled(plane, self.valid, tap, output);
            return Ok(());
        }
        let start = self.behind(tap.whole);
        if tap.fraction == 0.0 {
            copy_wrapped(plane, start, output);
            return Ok(());
        }
        let older = self.behind(tap.whole.wrapping_add(1));
        backend::delay_read(plane, start, older, tap.fraction, output);
        Ok(())
    }

    /// Fills `output` with `channel` at per-frame modulated `delays`, starting
    /// at the next write. Frame `i` reads `newer + fraction · (older − newer)`
    /// at `delays[i]` frames behind its write slot. Every delay lies in
    /// `1.0..=`[`capacity`](Self::capacity), no older than `capacity`, with
    /// `floor(delays[i]) > i` so reading precedes writing.
    ///
    /// # Errors
    /// [`DelayError::OutOfRange`] for a non-finite delay or one outside
    /// `1..=capacity`. [`DelayError::Shape`] when `channel` is out of range,
    /// `delays.len() != output.len()`, or a frame reaches at or past its write slot.
    /// `output` is untouched on refusal.
    pub fn read_modulated(
        &self,
        channel: usize,
        delays: &[f64],
        output: &mut [f32],
    ) -> Result<(), DelayError> {
        if delays.len() != output.len() {
            return Err(DelayError::Shape);
        }
        let plane = self.plane(channel)?;
        validate_modulated_delays(delays, self.capacity.get())?;
        if !output.is_empty() {
            let written = plane.get(..self.valid).unwrap_or_default();
            backend::delay_read_modulated(written, plane.len(), self.cursor, delays, output);
        }
        Ok(())
    }

    /// Discards written history in constant time so later reads return silence.
    pub fn reset(&mut self) {
        self.cursor = 0;
        self.valid = 0;
    }

    /// A position `frames` behind the next write.
    ///
    /// # Errors
    /// [`DelayError::OutOfRange`] unless `frames` lies in
    /// `1..=`[`capacity`](Self::capacity); `NaN` and infinities lie outside.
    pub fn tap(&self, frames: f64) -> Result<Tap, DelayError> {
        let capacity = self.capacity.get().to_f64().unwrap_or(0.0);
        if !(1.0..=capacity).contains(&frames) {
            return Err(DelayError::OutOfRange);
        }
        let whole = frames.floor();
        Ok(Tap {
            whole: whole.to_usize().ok_or(DelayError::OutOfRange)?,
            fraction: (frames - whole).to_f32().ok_or(DelayError::OutOfRange)?,
        })
    }

    /// Appends `range` of every plane as the newest frames and advances the
    /// cursor. Longer ranges keep only the last `capacity` frames. Draining
    /// writes silent planes.
    ///
    /// # Errors
    /// [`DelayError::Shape`] when the plane count differs from the channel
    /// count or a plane does not cover `range`; nothing is written then.
    pub fn write<P: Deref<Target = [f32]>>(
        &mut self,
        planes: &[P],
        range: Range<usize>,
    ) -> Result<(), DelayError> {
        if planes.len() != self.channels.get()
            || planes
                .iter()
                .any(|plane| plane.get(range.clone()).is_none())
        {
            return Err(DelayError::Shape);
        }
        let capacity = self.capacity.get();
        let kept = range.len().min(capacity);
        let skipped = range.len().wrapping_sub(kept);
        let cursor = self.cursor;
        for (channel, plane) in planes.iter().enumerate() {
            let source = plane
                .get(range.start.wrapping_add(skipped)..range.end)
                .unwrap_or_default();
            let start = channel.wrapping_mul(capacity);
            if let Some(target) = self.samples.get_mut(start..start.wrapping_add(capacity)) {
                let (head, tail) = source.split_at(source.len().min(capacity.wrapping_sub(cursor)));
                if let Some(slot) = target.get_mut(cursor..cursor.wrapping_add(head.len())) {
                    slot.copy_from_slice(head);
                }
                if let Some(slot) = target.get_mut(..tail.len()) {
                    slot.copy_from_slice(tail);
                }
            }
        }
        self.cursor = wrap(cursor.wrapping_add(kept), capacity);
        self.valid = self.valid.saturating_add(kept).min(capacity);
        Ok(())
    }
}

fn validate_modulated_delays(delays: &[f64], capacity: usize) -> Result<(), DelayError> {
    let max_delay = capacity.to_f64().unwrap_or(0.0);
    for (offset, &delay) in delays.iter().enumerate() {
        if !(1.0..=max_delay).contains(&delay) {
            return Err(DelayError::OutOfRange);
        }
        let whole_f = delay.floor();
        let whole = whole_f.to_usize().ok_or(DelayError::OutOfRange)?;
        let fraction = (delay - whole_f).to_f32().ok_or(DelayError::OutOfRange)?;
        let reach = if fraction == 0.0 {
            whole
        } else {
            whole.wrapping_add(1)
        };
        if reach > capacity {
            return Err(DelayError::OutOfRange);
        }
        if whole <= offset {
            return Err(DelayError::Shape);
        }
    }
    Ok(())
}

fn wrap(slot: usize, capacity: usize) -> usize {
    slot.checked_rem(capacity).unwrap_or(0)
}

fn copy_wrapped(plane: &[f32], start: usize, output: &mut [f32]) {
    let head = plane.get(start..).unwrap_or_default();
    let (first, second) = output.split_at_mut(output.len().min(head.len()));
    first.copy_from_slice(head.get(..first.len()).unwrap_or_default());
    second.copy_from_slice(plane.get(..second.len()).unwrap_or_default());
}

/// Before the first wrap, the first written frame has silence as its older neighbour.
fn read_unfilled(plane: &[f32], valid: usize, tap: Tap, output: &mut [f32]) {
    let missing = tap.whole.saturating_sub(valid).min(output.len());
    let (silent, written) = output.split_at_mut(missing);
    silent.fill(0.0);
    if tap.fraction == 0.0 {
        copy_wrapped(plane, 0, written);
    } else if let Some((edge, rest)) = written.split_first_mut() {
        let newer = plane.first().copied().unwrap_or(0.0);
        *edge = tap.fraction.mul_add(0.0 - newer, newer);
        backend::delay_read(plane, 1, 0, tap.fraction, rest);
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use kithara_test_utils::{bufpool::pools, kithara};

    use super::DelayLine;

    #[kithara::test]
    fn reset_keeps_the_backing_samples_intact() {
        const HISTORY: [f32; 8] = [1.0; 8];
        let capacity = NonZeroUsize::new(HISTORY.len()).expect("eight frames");
        let mut line =
            DelayLine::new(NonZeroUsize::MIN, capacity, &pools()).expect("small line fits");
        line.write(&[&HISTORY[..]], 0..HISTORY.len())
            .expect("one plane");
        line.write(&[&HISTORY[..]], 0..1).expect("one frame");
        line.reset();
        assert_eq!((line.cursor, line.valid), (0, 0));
        assert_eq!(&line.samples[..], &HISTORY);
    }
}
