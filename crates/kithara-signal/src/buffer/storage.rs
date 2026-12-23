use std::ops::{DerefMut, Range};

use kithara_bufpool::{PoolError, PooledVec, SampleBuffer};
use kithara_sample::{Sample, SamplePolicy, SampleRepr};

use crate::SignalError;

mod sealed {
    pub trait Sealed {}
    impl Sealed for kithara_bufpool::SampleBuffer {}

    impl<T: kithara_sample::SampleRepr, P, const N: usize> Sealed
        for kithara_bufpool::PooledVec<kithara_sample::Sample<T, P>, N>
    {
    }
}

/// Pool storage used by channel-major signal buffers.
pub trait PlaneStorage: sealed::Sealed + DerefMut<Target = [Self::Element]> {
    /// Stored scalar with its validity invariant.
    type Element: Copy;

    /// Keep a front trim as an active range instead of moving samples.
    const ACTIVE_RANGE: bool;

    /// Get allocated element capacity.
    fn capacity(&self) -> usize;

    /// Initialize frames exposed within a retained stride.
    fn expose(
        &mut self,
        channels: usize,
        stride: usize,
        range: Range<usize>,
        silence: Self::Element,
    );

    /// Reserve and initialize storage under the pool budget.
    /// # Errors
    /// Returns an error if capacity cannot grow.
    fn grow(&mut self, len: usize, silence: Self::Element) -> Result<(), PoolError>;

    /// Get checked physical silence.
    /// # Errors
    /// Returns an error if the policy rejects silence.
    fn silence() -> Result<Self::Element, SignalError>;
}

impl PlaneStorage for SampleBuffer {
    type Element = f32;
    const ACTIVE_RANGE: bool = false;

    fn capacity(&self) -> usize {
        self.capacity()
    }

    fn expose(&mut self, _: usize, _: usize, _: Range<usize>, _: f32) {}

    fn grow(&mut self, len: usize, _: f32) -> Result<(), PoolError> {
        self.ensure_len(len)
    }

    fn silence() -> Result<f32, SignalError> {
        Ok(0.0)
    }
}

impl<T: SampleRepr, P: SamplePolicy<T>, const N: usize> PlaneStorage
    for PooledVec<Sample<T, P>, N>
{
    type Element = Sample<T, P>;
    const ACTIVE_RANGE: bool = true;

    fn capacity(&self) -> usize {
        self.capacity()
    }

    fn expose(
        &mut self,
        channels: usize,
        stride: usize,
        range: Range<usize>,
        silence: Self::Element,
    ) {
        for channel in 0..channels {
            self[channel * stride + range.start..channel * stride + range.end].fill(silence);
        }
    }

    fn grow(&mut self, len: usize, silence: Self::Element) -> Result<(), PoolError> {
        let additional = len.saturating_sub(self.len());
        self.try_reserve(additional)?;
        self.try_extend(std::iter::repeat_n(silence, additional))
    }

    fn silence() -> Result<Self::Element, SignalError> {
        Sample::silence().map_err(SignalError::Sample)
    }
}
