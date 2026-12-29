use std::{
    alloc::Layout,
    num::NonZeroUsize,
    ops::{DerefMut, Range},
};

use kithara_sample::{Sample, SamplePolicy, SampleRepr};
use num_traits::ToPrimitive;

use crate::{
    pcm::Store,
    stateful::{StatefulError, StatefulSample, shape},
};

/// Fractional delay. The ring stores unpacked input plus feedback times output.
/// A block journal preserves tentative writes across wraps until all planes pass.
#[non_exhaustive]
pub struct TypedDelay<T: StatefulSample, P: SamplePolicy<T> = <T as SampleRepr>::DefaultPolicy> {
    ring: Box<[T::History]>,
    journal: Box<[T::History]>,
    output: Box<[Sample<T, P>]>,
    channels: NonZeroUsize,
    capacity: NonZeroUsize,
    block: NonZeroUsize,
    cursor: usize,
}

impl<T: StatefulSample, P: SamplePolicy<T>> TypedDelay<T, P> {
    /// Allocate a silent ring and scratch for the maximum admitted block.
    /// # Errors
    /// Rejects size overflow or a policy that cannot represent silence.
    pub fn new(
        channels: NonZeroUsize,
        capacity: NonZeroUsize,
        block: NonZeroUsize,
    ) -> Result<Self, StatefulError> {
        let samples = channels
            .get()
            .checked_mul(capacity.get())
            .ok_or(StatefulError::Shape)?;
        let scratch = channels
            .get()
            .checked_mul(block.get())
            .ok_or(StatefulError::Shape)?;
        Layout::array::<T::History>(samples).map_err(|_| StatefulError::Shape)?;
        Layout::array::<T::History>(scratch).map_err(|_| StatefulError::Shape)?;
        Layout::array::<Sample<T, P>>(scratch).map_err(|_| StatefulError::Shape)?;
        let silence = Sample::silence()?;
        Ok(Self {
            ring: vec![T::ZERO; samples].into_boxed_slice(),
            journal: vec![T::ZERO; scratch].into_boxed_slice(),
            output: vec![silence; scratch].into_boxed_slice(),
            channels,
            capacity,
            block,
            cursor: 0,
        })
    }

    /// Process a block with linear interpolation and `|feedback| < 1`.
    /// With zero feedback, whole-frame taps copy samples without arithmetic.
    /// # Errors
    /// Rejects invalid shape, delay outside `1..=capacity`, invalid feedback,
    /// arithmetic failure or output outside `store`. Refusal changes nothing.
    pub fn process<B: DerefMut<Target = [Sample<T, P>]>>(
        &mut self,
        planes: &mut [B],
        range: Range<usize>,
        delay: f64,
        feedback: f64,
        store: Store,
    ) -> Result<(), StatefulError> {
        shape(planes, &range, self.channels.get(), self.block.get())?;
        let capacity = self.capacity.get();
        let (whole, fraction) = delay_taps(delay, capacity, feedback)?;
        let older_gain = T::coefficient(fraction)?;
        let gains = [T::complement(older_gain), older_gain];
        let has_feedback = feedback != 0.0;
        let feedback = T::coefficient(feedback)?;
        if T::coefficient_value(feedback).abs() >= 1.0 {
            return Err(StatefulError::Parameters);
        }
        let unity = T::coefficient(1.0)?;
        planes
            .iter()
            .zip(self.ring.chunks_exact(capacity))
            .zip(self.journal.chunks_exact_mut(self.block.get()))
            .zip(self.output.chunks_exact_mut(self.block.get()))
            .try_for_each(|(((plane, ring), journal), output)| {
                let input = plane.get(range.clone()).ok_or(StatefulError::Shape)?;
                for (frame, (sample, slot)) in input.iter().zip(output).enumerate() {
                    let newer = read(ring, journal, self.cursor, frame, whole)?;
                    let y = if fraction == 0.0 {
                        newer
                    } else {
                        let older = read(ring, journal, self.cursor, frame, whole.wrapping_add(1))?;
                        T::dot(&[newer, older], &gains)?
                    };
                    let x = T::input(*sample)?;
                    let next = if has_feedback {
                        T::dot(&[x, y], &[unity, feedback])?
                    } else {
                        x
                    };
                    *slot = T::output(y, store)?;
                    *journal.get_mut(frame).ok_or(StatefulError::Shape)? = next;
                }
                Ok::<_, StatefulError>(())
            })?;
        for (((plane, ring), journal), output) in planes
            .iter_mut()
            .zip(self.ring.chunks_exact_mut(capacity))
            .zip(self.journal.chunks_exact(self.block.get()))
            .zip(self.output.chunks_exact(self.block.get()))
        {
            let mut cursor = self.cursor;
            for &value in journal.iter().take(range.len()) {
                *ring.get_mut(cursor).ok_or(StatefulError::Shape)? = value;
                cursor = cursor.wrapping_add(1);
                if cursor == capacity {
                    cursor = 0;
                }
            }
            let dest = plane.get_mut(range.clone()).ok_or(StatefulError::Shape)?;
            dest.copy_from_slice(output.get(..range.len()).ok_or(StatefulError::Shape)?);
        }
        self.cursor = self.cursor.wrapping_add(range.len()) % self.capacity;
        Ok(())
    }

    /// Clear the ring and cursor without allocating.
    pub fn reset(&mut self) {
        self.ring.fill(T::ZERO);
        self.cursor = 0;
    }
}

impl<T: StatefulSample, P: SamplePolicy<T>> crate::PreparedStorage for TypedDelay<T, P> {
    fn storage_bytes(&self) -> usize {
        size_of_val(&*self.ring)
            .saturating_add(size_of_val(&*self.journal))
            .saturating_add(size_of_val(&*self.output))
    }
}

fn delay_taps(delay: f64, capacity: usize, feedback: f64) -> Result<(usize, f64), StatefulError> {
    if !feedback.is_finite() || feedback.abs() >= 1.0 {
        return Err(StatefulError::Parameters);
    }
    let whole = delay.to_usize().ok_or(StatefulError::Parameters)?;
    let fraction = delay.fract();
    if whole == 0 || whole > capacity || (whole == capacity && fraction > 0.0) {
        return Err(StatefulError::Parameters);
    }
    Ok((whole, fraction))
}

fn read<H: Copy>(
    ring: &[H],
    journal: &[H],
    cursor: usize,
    frame: usize,
    delay: usize,
) -> Result<H, StatefulError> {
    frame
        .checked_sub(delay)
        .map_or_else(
            || {
                let behind = delay.wrapping_sub(frame);
                let index = cursor
                    .checked_sub(behind)
                    .unwrap_or_else(|| ring.len().wrapping_sub(behind.wrapping_sub(cursor)));
                ring.get(index)
            },
            |index| journal.get(index),
        )
        .copied()
        .ok_or(StatefulError::Shape)
}
