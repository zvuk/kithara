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

/// Prepared fractional feedback delay with typed ports and unpacked history.
///
/// Output is the delayed signal. The ring stores `input + feedback * output`
/// in working precision. Delay and feedback are numeric controls. A block-sized
/// journal supplies tentative reads across wraps, even for blocks longer than
/// the ring. Refusal leaves the ring, cursor, controls and all planes unchanged.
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

    /// Clear the ring and cursor without allocating.
    pub fn reset(&mut self) {
        self.ring.fill(T::ZERO);
        self.cursor = 0;
    }

    /// Process a block with linear interpolation and `|feedback| < 1`.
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
        let maximum = capacity.to_f64().ok_or(StatefulError::Parameters)?;
        if !(1.0..=maximum).contains(&delay) || !feedback.is_finite() || feedback.abs() >= 1.0 {
            return Err(StatefulError::Parameters);
        }
        let whole = delay.floor().to_usize().ok_or(StatefulError::Parameters)?;
        let fraction = delay - delay.floor();
        if whole > capacity || (fraction > 0.0 && whole >= capacity) {
            return Err(StatefulError::Parameters);
        }
        let newer_gain = T::coefficient(1.0 - fraction)?;
        let older_gain = T::coefficient(fraction)?;
        let feedback = T::coefficient(feedback)?;
        if T::coefficient_value(feedback).abs() >= 1.0 {
            return Err(StatefulError::Parameters);
        }
        let unity = T::coefficient(1.0)?;
        for (((plane, ring), journal), output) in planes
            .iter()
            .zip(self.ring.chunks_exact(capacity))
            .zip(self.journal.chunks_exact_mut(self.block.get()))
            .zip(self.output.chunks_exact_mut(self.block.get()))
        {
            for (frame, (sample, slot)) in plane
                .get(range.clone())
                .expect("validated range")
                .iter()
                .zip(output)
                .enumerate()
            {
                let newer = read(ring, journal, self.cursor, frame, whole);
                let older = if fraction == 0.0 {
                    newer
                } else {
                    read(ring, journal, self.cursor, frame, whole + 1)
                };
                let y = T::dot(&[newer, older], &[newer_gain, older_gain])?;
                let next = T::dot(&[T::input(*sample)?, y], &[unity, feedback])?;
                *slot = T::output(y, store)?;
                *journal.get_mut(frame).expect("prepared journal") = next;
            }
        }
        for (((plane, ring), journal), output) in planes
            .iter_mut()
            .zip(self.ring.chunks_exact_mut(capacity))
            .zip(self.journal.chunks_exact(self.block.get()))
            .zip(self.output.chunks_exact(self.block.get()))
        {
            let mut cursor = self.cursor;
            for &value in journal.iter().take(range.len()) {
                *ring.get_mut(cursor).expect("bounded cursor") = value;
                cursor = advance(cursor, capacity);
            }
            plane
                .get_mut(range.clone())
                .expect("validated range")
                .copy_from_slice(output.get(..range.len()).expect("prepared output"));
        }
        for _ in 0..range.len() {
            self.cursor = advance(self.cursor, capacity);
        }
        Ok(())
    }

    /// Heap bytes prepared for the ring, tentative writes and output.
    #[must_use]
    pub fn storage_bytes(&self) -> usize {
        size_of_val(&*self.ring) + size_of_val(&*self.journal) + size_of_val(&*self.output)
    }
}

fn advance(cursor: usize, capacity: usize) -> usize {
    if cursor == capacity - 1 {
        0
    } else {
        cursor + 1
    }
}

fn read<H: Copy>(ring: &[H], journal: &[H], cursor: usize, frame: usize, delay: usize) -> H {
    if let Some(index) = frame.checked_sub(delay) {
        *journal.get(index).expect("earlier tentative write")
    } else {
        let behind = delay - frame;
        let index = if cursor >= behind {
            cursor - behind
        } else {
            ring.len() - (behind - cursor)
        };
        *ring.get(index).expect("validated delay")
    }
}
