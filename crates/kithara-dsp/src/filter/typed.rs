use std::{
    alloc::Layout,
    num::NonZeroUsize,
    ops::{DerefMut, Range},
};

use kithara_sample::{Sample, SamplePolicy, SampleRepr};

use super::Coefficients;
use crate::{
    pcm::Store,
    stateful::{StatefulError, StatefulSample, shape},
};

/// Prepared direct form I filter with typed planes and unpacked history.
///
/// Each plane has `[x1, x2, y1, y2]` history. Output packing does not enter the
/// recurrence. Construction allocates candidate history and output for the
/// maximum block. Processing commits them only after all planes pass.
/// Raw float filter APIs retain their existing accelerated routes.
pub struct TypedFilter<T: StatefulSample, P: SamplePolicy<T> = <T as SampleRepr>::DefaultPolicy> {
    coefficients: [T::History; 5],
    history: Box<[[T::History; 4]]>,
    candidate: Box<[[T::History; 4]]>,
    output: Box<[Sample<T, P>]>,
    block: NonZeroUsize,
}

impl<T: StatefulSample, P: SamplePolicy<T>> TypedFilter<T, P> {
    /// Prepare one biquad section per channel.
    /// # Errors
    /// Rejects size overflow, invalid policy, nonfinite coefficients or poles
    /// outside the unit circle after coefficient quantization.
    pub fn new(
        channels: NonZeroUsize,
        block: NonZeroUsize,
        coefficients: Coefficients<f64>,
    ) -> Result<Self, StatefulError> {
        let count = channels
            .get()
            .checked_mul(block.get())
            .ok_or(StatefulError::Shape)?;
        Layout::array::<[T::History; 4]>(channels.get()).map_err(|_| StatefulError::Shape)?;
        Layout::array::<Sample<T, P>>(count).map_err(|_| StatefulError::Shape)?;
        let coefficients = prepare::<T>(coefficients)?;
        let silence = Sample::silence()?;
        Ok(Self {
            coefficients,
            history: vec![[T::ZERO; 4]; channels.get()].into_boxed_slice(),
            candidate: vec![[T::ZERO; 4]; channels.get()].into_boxed_slice(),
            output: vec![silence; count].into_boxed_slice(),
            block,
        })
    }

    /// Prepare `y = (1 - a) * x + a * previous`, for `0 <= a < 1`.
    /// # Errors
    /// Rejects an invalid coefficient, policy or prepared size.
    pub fn one_pole(
        channels: NonZeroUsize,
        block: NonZeroUsize,
        a: f64,
    ) -> Result<Self, StatefulError> {
        if !(0.0..1.0).contains(&a) {
            return Err(StatefulError::Parameters);
        }
        let mut filter = Self::new(
            channels,
            block,
            Coefficients {
                b0: 0.0,
                b1: 0.0,
                b2: 0.0,
                a1: -a,
                a2: 0.0,
            },
        )?;
        filter.coefficients[0] = T::complement(filter.coefficients[3]);
        Ok(filter)
    }

    /// Prepare the first-order all-pass `y = -a*x + x1 + a*y1`.
    /// # Errors
    /// Rejects `|a| >= 1`, nonfinite coefficients, invalid policy or size.
    pub fn all_pass(
        channels: NonZeroUsize,
        block: NonZeroUsize,
        a: f64,
    ) -> Result<Self, StatefulError> {
        if !a.is_finite() || a.abs() >= 1.0 {
            return Err(StatefulError::Parameters);
        }
        Self::new(
            channels,
            block,
            Coefficients {
                b0: -a,
                b1: 1.0,
                b2: 0.0,
                a1: -a,
                a2: 0.0,
            },
        )
    }

    /// Replace coefficients without changing history. Refusal changes nothing.
    /// # Errors
    /// Rejects nonfinite, out-of-range or quantized unstable coefficients.
    pub fn retune(&mut self, coefficients: Coefficients<f64>) -> Result<(), StatefulError> {
        self.coefficients = prepare::<T>(coefficients)?;
        Ok(())
    }

    /// Clear history without changing coefficients or allocating.
    pub fn reset(&mut self) {
        self.history.fill([T::ZERO; 4]);
    }

    /// Process all planes atomically with bounded prepared storage.
    /// # Errors
    /// Rejects invalid shape, a block larger than prepared, arithmetic failure
    /// or output outside `store`. Refusal preserves every plane and history.
    pub fn process<B: DerefMut<Target = [Sample<T, P>]>>(
        &mut self,
        planes: &mut [B],
        range: Range<usize>,
        store: Store,
    ) -> Result<(), StatefulError> {
        shape(planes, &range, self.history.len(), self.block.get())?;
        self.candidate.copy_from_slice(&self.history);
        for ((plane, history), output) in planes
            .iter()
            .zip(&mut self.candidate)
            .zip(self.output.chunks_exact_mut(self.block.get()))
        {
            for (sample, slot) in plane
                .get(range.clone())
                .expect("validated range")
                .iter()
                .zip(output)
            {
                let x = T::input(*sample)?;
                let [x1, x2, y1, y2] = *history;
                let y = T::dot(&[x, x1, x2, y1, y2], &self.coefficients)?;
                *slot = T::output(y, store)?;
                *history = [x, x1, y, y1];
            }
        }
        for (plane, output) in planes
            .iter_mut()
            .zip(self.output.chunks_exact(self.block.get()))
        {
            plane
                .get_mut(range.clone())
                .expect("validated range")
                .copy_from_slice(output.get(..range.len()).expect("prepared output"));
        }
        self.history.copy_from_slice(&self.candidate);
        Ok(())
    }

    /// Copy unpacked history between equally shaped prepared filters.
    /// # Errors
    /// Rejects different channel counts before mutation.
    pub fn copy_state(&mut self, source: &Self) -> Result<(), StatefulError> {
        if self.history.len() != source.history.len() {
            return Err(StatefulError::Shape);
        }
        self.history.copy_from_slice(&source.history);
        Ok(())
    }

    /// Set unity-DC section history to constant unpacked input levels.
    /// # Errors
    /// Rejects different channel counts before mutation.
    pub fn settle_working(&mut self, levels: &[T::History]) -> Result<(), StatefulError> {
        if self.history.len() != levels.len() {
            return Err(StatefulError::Shape);
        }
        for (history, &level) in self.history.iter_mut().zip(levels) {
            *history = [level; 4];
        }
        Ok(())
    }

    /// Filter unpacked planes without a PCM store between compatible stages.
    /// # Errors
    /// Rejects invalid shapes or working arithmetic overflow.
    pub fn process_working<B: DerefMut<Target = [T::History]>>(
        &mut self,
        planes: &mut [B],
        range: Range<usize>,
    ) -> Result<(), StatefulError> {
        if planes.len() != self.history.len()
            || range.start > range.end
            || range.len() > self.block.get()
            || planes.iter().any(|p| p.get(range.clone()).is_none())
        {
            return Err(StatefulError::Shape);
        }
        // Preflight each recurrence before committing output or history.
        self.candidate.copy_from_slice(&self.history);
        for (plane, history) in planes.iter().zip(&mut self.candidate) {
            for &x in &plane[range.clone()] {
                let [x1, x2, y1, y2] = *history;
                let y = T::dot(&[x, x1, x2, y1, y2], &self.coefficients)?;
                *history = [x, x1, y, y1];
            }
        }
        for (plane, history) in planes.iter_mut().zip(&mut self.history) {
            for x in &mut plane[range.clone()] {
                let [x1, x2, y1, y2] = *history;
                let y = T::dot(&[*x, x1, x2, y1, y2], &self.coefficients)?;
                *history = [*x, x1, y, y1];
                *x = y;
            }
        }
        Ok(())
    }

    /// Heap bytes prepared for history, candidate history and output.
    #[must_use]
    pub fn storage_bytes(&self) -> usize {
        size_of_val(&*self.history) + size_of_val(&*self.candidate) + size_of_val(&*self.output)
    }
}

fn prepare<T: StatefulSample>(c: Coefficients<f64>) -> Result<[T::History; 5], StatefulError> {
    let values = [c.b0, c.b1, c.b2, -c.a1, -c.a2];
    let mut prepared = [T::ZERO; 5];
    for (slot, value) in prepared.iter_mut().zip(values) {
        *slot = T::coefficient(value)?;
    }
    if !T::stable_poles(prepared[3], prepared[4]) {
        return Err(StatefulError::Parameters);
    }
    Ok(prepared)
}
