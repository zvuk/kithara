use std::{
    alloc::Layout,
    num::NonZeroUsize,
    ops::{DerefMut, Range},
};

use kithara_sample::{Sample, SamplePolicy, SampleRepr};
use num_traits::ToPrimitive;

use super::line::write_wrapped;
use crate::{
    pcm::Store,
    stateful::{StatefulError, StatefulSample, shape},
};

/// Fractional delay. The ring stores unpacked input plus feedback times output.
/// A circular journal holds at most one ring of writes until all planes pass.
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
        Layout::array::<Sample<T, P>>(scratch).map_err(|_| StatefulError::Shape)?;
        let silence = Sample::silence()?;
        Ok(Self {
            ring: vec![T::ZERO; samples].into_boxed_slice(),
            journal: vec![T::ZERO; samples.min(scratch)].into_boxed_slice(),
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
        let span = capacity.min(self.block.get());
        let kernel = DelayKernel::<T>::prepare(delay, capacity, feedback)?;
        for (((plane, ring), journal), output) in planes
            .iter()
            .zip(self.ring.chunks_exact(capacity))
            .zip(self.journal.chunks_exact_mut(span))
            .zip(self.output.chunks_exact_mut(self.block.get()))
        {
            let input = plane.get(range.clone()).ok_or(StatefulError::Shape)?;
            let frames = input.iter().zip(output).enumerate();
            for ((frame, (sample, slot)), position) in frames.zip((0..span).cycle()) {
                let tap = |lag: usize| {
                    if frame < lag {
                        read(ring, self.cursor, lag.wrapping_sub(frame))
                    } else {
                        read(journal, position, lag)
                    }
                };
                let (y, next) = kernel.step(*sample, tap)?;
                *slot = T::output(y, store)?;
                *journal.get_mut(position).ok_or(StatefulError::Shape)? = next;
            }
        }
        self.commit(planes, range, span)
    }

    fn commit<B: DerefMut<Target = [Sample<T, P>]>>(
        &mut self,
        planes: &mut [B],
        range: Range<usize>,
        span: usize,
    ) -> Result<(), StatefulError> {
        for (((plane, ring), journal), output) in planes
            .iter_mut()
            .zip(self.ring.chunks_exact_mut(self.capacity.get()))
            .zip(self.journal.chunks_exact(span))
            .zip(self.output.chunks_exact(self.block.get()))
        {
            let (writes, _) = journal.split_at(range.len().min(span));
            write_wrapped(ring, self.cursor, writes);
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

struct DelayKernel<T: StatefulSample> {
    whole: usize,
    interpolation: Option<[T::History; 2]>,
    feedback: Option<[T::History; 2]>,
}

impl<T: StatefulSample> DelayKernel<T> {
    fn prepare(delay: f64, capacity: usize, feedback: f64) -> Result<Self, StatefulError> {
        let (whole, fraction) = delay_taps(delay, capacity, feedback)?;
        let older = T::coefficient(fraction)?;
        let gains = [T::complement(older), older];
        let gain = T::coefficient(feedback)?;
        if T::coefficient_value(gain).abs() >= 1.0 {
            return Err(StatefulError::Parameters);
        }
        let unity = T::coefficient(1.0)?;
        Ok(Self {
            whole,
            interpolation: (fraction != 0.0).then_some(gains),
            feedback: (feedback != 0.0).then_some([unity, gain]),
        })
    }

    #[inline]
    fn step<P, F>(
        &self,
        sample: Sample<T, P>,
        tap: F,
    ) -> Result<(T::History, T::History), StatefulError>
    where
        P: SamplePolicy<T>,
        F: Fn(usize) -> Result<T::History, StatefulError>,
    {
        let newer = tap(self.whole)?;
        let y = if let Some(gains) = &self.interpolation {
            T::dot(&[newer, tap(self.whole.wrapping_add(1))?], gains)?
        } else {
            newer
        };
        let x = T::input(sample)?;
        let next = if let Some(gains) = &self.feedback {
            T::dot(&[x, y], gains)?
        } else {
            x
        };
        Ok((y, next))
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

fn read<H: Copy>(ring: &[H], cursor: usize, lag: usize) -> Result<H, StatefulError> {
    let index = cursor
        .checked_sub(lag)
        .unwrap_or_else(|| ring.len().wrapping_sub(lag.wrapping_sub(cursor)));
    ring.get(index).copied().ok_or(StatefulError::Shape)
}
