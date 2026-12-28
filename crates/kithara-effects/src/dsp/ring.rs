use std::{marker::PhantomData, num::NonZeroUsize};

use kithara_bufpool::{ByteBuffer, HasPool, PoolError, PoolRegion};
use kithara_dsp::{StatefulSample, filter::StatefulError};
use num_traits::{FromBytes, ToBytes, ToPrimitive};

/// Working history in the session byte pool. Reads precede the write at the same frame.
pub(crate) struct Ring<T: StatefulSample, const N: usize = { crate::consts::STEREO.get() }> {
    bytes: ByteBuffer,
    capacity: usize,
    cursor: usize,
    valid: usize,
    sample: PhantomData<fn() -> T>,
}

impl<T: StatefulSample, const N: usize> Ring<T, N>
where
    T::History: ToBytes + FromBytes<Bytes: Default>,
{
    pub(crate) fn try_new<S: HasPool<u8>>(
        capacity: NonZeroUsize,
        pools: &PoolRegion<S>,
    ) -> Result<Self, PoolError> {
        let capacity = capacity.get();
        let element_size = size_of::<[T::History; N]>();
        let len = capacity
            .checked_mul(element_size)
            .ok_or(PoolError::CapacityOverflow {
                elements: capacity,
                element_size,
            })?;
        Ok(Self {
            bytes: pools.get_with_len::<u8>(len)?,
            capacity,
            cursor: 0,
            valid: 0,
            sample: PhantomData,
        })
    }

    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    pub(crate) fn reset(&mut self) {
        self.valid = 0;
    }

    pub(crate) fn write(&mut self, frame: [T::History; N]) {
        let start = self.cursor * size_of::<[T::History; N]>();
        let samples = self.bytes[start..].chunks_exact_mut(size_of::<T::History>());
        for (dst, sample) in samples.zip(frame) {
            dst.copy_from_slice(sample.to_ne_bytes().as_ref());
        }
        self.cursor = (self.cursor + 1) % self.capacity;
        self.valid = (self.valid + 1).min(self.capacity);
    }

    pub(crate) fn behind(&self, distance: usize) -> [T::History; N] {
        if distance > self.valid {
            return [T::ZERO; N];
        }
        let index = (self.cursor + self.capacity - distance) % self.capacity;
        let width = size_of::<T::History>();
        std::array::from_fn(|channel| {
            let start = (index * N + channel) * width;
            let mut bytes = <T::History as FromBytes>::Bytes::default();
            bytes
                .as_mut()
                .copy_from_slice(&self.bytes[start..start + width]);
            T::History::from_ne_bytes(&bytes)
        })
    }
}

impl<T: StatefulSample> Ring<T>
where
    T::History: ToBytes + FromBytes<Bytes: Default>,
{
    pub(crate) fn read(&self, time: f64) -> Result<[T::History; 2], StatefulError> {
        let whole = time.to_usize().ok_or(StatefulError::Parameters)?;
        let current = self.behind(whole);
        if time.fract() == 0.0 {
            return Ok(current);
        }
        let older = self.behind(whole + 1);
        Ok([
            T::lerp(current[0], older[0], time.fract())?,
            T::lerp(current[1], older[1], time.fract())?,
        ])
    }
}
