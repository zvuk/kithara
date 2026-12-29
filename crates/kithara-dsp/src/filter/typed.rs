use std::{
    alloc::Layout,
    mem::swap,
    num::NonZeroUsize,
    ops::{DerefMut, Range},
};

use kithara_sample::{Sample, SamplePolicy, SampleRepr};

use super::Coefficients;
use crate::{
    pcm::Store,
    stateful::{StatefulError, StatefulSample, shape},
};

/// Direct form I filter. The recurrence keeps unpacked input and output history.
/// All planes commit together after validation.
#[non_exhaustive]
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
        Self::new(channels, block, first_order(a, -a, 1.0))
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
        let mut filter = Self::new(channels, block, first_order(a, 0.0, 0.0))?;
        filter.coefficients[0] = T::complement(filter.coefficients[3]);
        Ok(filter)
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
        for (((plane, &initial), candidate), output) in planes
            .iter()
            .zip(&self.history)
            .zip(&mut self.candidate)
            .zip(self.output.chunks_exact_mut(self.block.get()))
        {
            let mut history = initial;
            let input = plane.get(range.clone()).ok_or(StatefulError::Shape)?;
            for (sample, slot) in input.iter().zip(output) {
                let y = step::<T>(&mut history, &self.coefficients, T::input(*sample)?)?;
                *slot = T::output(y, store)?;
            }
            *candidate = history;
        }
        for (plane, output) in planes
            .iter_mut()
            .zip(self.output.chunks_exact(self.block.get()))
        {
            let dest = plane.get_mut(range.clone()).ok_or(StatefulError::Shape)?;
            dest.copy_from_slice(output.get(..range.len()).ok_or(StatefulError::Shape)?);
        }
        swap(&mut self.history, &mut self.candidate);
        Ok(())
    }

    /// Filter unpacked planes without a PCM store between compatible stages.
    /// # Errors
    /// Rejects invalid shapes, out-of-range history or working arithmetic overflow.
    pub fn process_working<B: DerefMut<Target = [T::History]>>(
        &mut self,
        planes: &mut [B],
        range: Range<usize>,
    ) -> Result<(), StatefulError> {
        shape(planes, &range, self.history.len(), self.block.get())?;
        for (plane, &initial) in planes.iter().zip(&self.history) {
            let mut history = initial;
            for &x in plane.get(range.clone()).ok_or(StatefulError::Shape)? {
                step::<T>(&mut history, &self.coefficients, T::checked_history(x)?)?;
            }
        }
        for (plane, history) in planes.iter_mut().zip(&mut self.history) {
            for x in plane.get_mut(range.clone()).ok_or(StatefulError::Shape)? {
                *x = step::<T>(history, &self.coefficients, *x)?;
            }
        }
        Ok(())
    }

    /// Clear history without changing coefficients or allocating.
    pub fn reset(&mut self) {
        self.history.fill([T::ZERO; 4]);
    }

    /// Replace coefficients without changing history. Refusal changes nothing.
    /// # Errors
    /// Rejects nonfinite, out-of-range or quantized unstable coefficients.
    pub fn retune(&mut self, coefficients: Coefficients<f64>) -> Result<(), StatefulError> {
        self.coefficients = prepare::<T>(coefficients)?;
        Ok(())
    }

    /// Set unity-DC section history to constant unpacked input levels.
    /// # Errors
    /// Rejects different channel counts or invalid working levels before commit.
    pub fn settle_working(&mut self, levels: &[T::History]) -> Result<(), StatefulError> {
        if self.history.len() != levels.len() {
            return Err(StatefulError::Shape);
        }
        for (history, &level) in self.candidate.iter_mut().zip(levels) {
            history.fill(T::checked_history(level)?);
        }
        swap(&mut self.history, &mut self.candidate);
        Ok(())
    }
}

impl<T: StatefulSample, P: SamplePolicy<T>> crate::PreparedStorage for TypedFilter<T, P> {
    fn storage_bytes(&self) -> usize {
        size_of_val(&*self.history)
            .saturating_add(size_of_val(&*self.candidate))
            .saturating_add(size_of_val(&*self.output))
    }
}

fn first_order(a: f64, b0: f64, b1: f64) -> Coefficients<f64> {
    Coefficients {
        b0,
        b1,
        b2: 0.0,
        a1: -a,
        a2: 0.0,
    }
}

fn step<T: StatefulSample>(
    history: &mut [T::History; 4],
    coefficients: &[T::History; 5],
    x: T::History,
) -> Result<T::History, StatefulError> {
    let [x1, x2, y1, y2] = *history;
    let y = T::dot(&[x, x1, x2, y1, y2], coefficients)?;
    *history = [x, x1, y, y1];
    Ok(y)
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
