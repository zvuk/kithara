use kithara_dsp::{StatefulSample, filter::StatefulError};
use num_traits::ToPrimitive;

/// Working history. Reads precede the write at the same frame.
pub(crate) struct Ring<T: StatefulSample, const N: usize = 2> {
    ring: Box<[[T::History; N]]>,
    cursor: usize,
    valid: usize,
}

impl<T: StatefulSample, const N: usize> Ring<T, N> {
    pub(crate) fn new(capacity: usize) -> Result<Self, StatefulError> {
        if capacity == 0 {
            return Err(StatefulError::Shape);
        }
        let mut ring = Vec::new();
        ring.try_reserve_exact(capacity).map_err(|_| StatefulError::Shape)?;
        ring.resize(capacity, [T::ZERO; N]);
        Ok(Self {
            ring: ring.into_boxed_slice(),
            cursor: 0,
            valid: 0,
        })
    }

    pub(crate) fn capacity(&self) -> usize {
        self.ring.len()
    }

    pub(crate) fn write(&mut self, frame: [T::History; N]) {
        self.ring[self.cursor] = frame;
        self.cursor = (self.cursor + 1) % self.ring.len();
        self.valid = (self.valid + 1).min(self.ring.len());
    }

    pub(crate) fn reset(&mut self) {
        self.valid = 0;
    }

    pub(crate) fn behind(&self, distance: usize) -> [T::History; N] {
        if distance > self.valid {
            [T::ZERO; N]
        } else {
            self.ring[(self.cursor + self.ring.len() - distance) % self.ring.len()]
        }
    }
}

impl<T: StatefulSample> Ring<T> {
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
