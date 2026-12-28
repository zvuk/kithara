use std::num::NonZeroUsize;

use kithara_bufpool::{ByteBuffer, HasPool, PoolError, PoolRegion};
use kithara_dsp::{StatefulSample, filter::StatefulError};
use kithara_signal::{SampleDomain, SampleError};
use num_traits::{FromPrimitive, ToPrimitive};

use crate::consts::{self, HISTORY_FRACTION_BITS};

/// Scale for level detectors. Integer histories contain 16 fractional bits.
pub(crate) fn full_scale<T: StatefulSample>() -> f64 {
    match T::DOMAIN {
        SampleDomain::Float => 1.0,
        _ => f64::from(f64::RADIX).powi(i32::from(T::BIT_DEPTH) - 1 + HISTORY_FRACTION_BITS),
    }
}

/// Integer recurrences can retain a sub-code residual after rounding.
pub(crate) fn residual<T: StatefulSample>(level: f64, units: f64) -> f64 {
    match T::DOMAIN {
        SampleDomain::Float => level,
        _ => (full_scale::<T>() * level).max(units),
    }
}

fn overflow() -> StatefulError {
    StatefulError::Sample(SampleError::ArithmeticOverflow)
}

pub(crate) fn to_unit_f64<T: StatefulSample>(sample: T::History, scale: f64) -> Option<f64>
where
    T::History: ToPrimitive,
{
    let v = sample.to_f64()?;
    match T::DOMAIN {
        SampleDomain::Float => v.is_finite().then_some(v),
        _ => Some(v / scale),
    }
}

pub(crate) fn from_unit_f64<T: StatefulSample>(
    value: f64,
    scale: f64,
) -> Result<T::History, StatefulError>
where
    T::History: FromPrimitive,
{
    if !value.is_finite() {
        return Err(overflow());
    }
    match T::DOMAIN {
        SampleDomain::Float => {
            let clean = if value.is_subnormal() { 0.0 } else { value };
            T::History::from_f64(clean).ok_or_else(overflow)
        }
        _ => {
            let raw = (value * scale).round().to_i128().ok_or_else(overflow)?;
            if raw.unsigned_abs() > consts::WORKING_STATE_LIMIT {
                return Err(overflow());
            }
            T::History::from_i128(raw).ok_or_else(overflow)
        }
    }
}

pub(crate) fn sanitize_working<T: StatefulSample>(sample: T::History) -> T::History
where
    T::History: ToPrimitive,
{
    if sample.to_f64().is_some_and(f64::is_finite) {
        sample
    } else {
        T::ZERO
    }
}

pub(crate) fn scale_progress(done: usize, old: NonZeroUsize, new: NonZeroUsize) -> usize {
    let (o, n) = (old.get(), new.get());
    if done == 0 || done >= o {
        return if done == 0 { 0 } else { n };
    }
    let widen = |v: usize| u128::try_from(v).expect("invariant: usize fits in u128");
    let length = widen(o);
    let scaled = (widen(done) * widen(n) + length / 2) / length;
    usize::try_from(scaled.max(1)).expect("invariant: progress fits the new length")
}

/// Safe pooled `f64` storage backed by a session byte buffer.
pub(crate) struct F64Buf {
    bytes: ByteBuffer,
    len: usize,
}

impl F64Buf {
    pub(crate) fn try_new<S: HasPool<u8>>(
        len: usize,
        pools: &PoolRegion<S>,
    ) -> Result<Self, PoolError> {
        let element_size = size_of::<f64>();
        let byte_len = len
            .checked_mul(element_size)
            .ok_or(PoolError::CapacityOverflow {
                elements: len,
                element_size,
            })?;
        let mut bytes = pools.get_with_len::<u8>(byte_len)?;
        bytes.fill(0);
        Ok(Self { bytes, len })
    }
    pub(crate) const fn len(&self) -> usize {
        self.len
    }
    pub(crate) fn get(&self, index: usize) -> f64 {
        let s = index * size_of::<f64>();
        let mut raw = [0_u8; size_of::<f64>()];
        raw.copy_from_slice(&self.bytes[s..s + size_of::<f64>()]);
        f64::from_ne_bytes(raw)
    }
    pub(crate) fn set(&mut self, index: usize, value: f64) {
        let s = index * size_of::<f64>();
        self.bytes[s..s + size_of::<f64>()].copy_from_slice(&value.to_ne_bytes());
    }
    pub(crate) fn fill_zero(&mut self) {
        self.bytes.fill(0);
    }
}

#[cfg(test)]
mod tests {
    use super::{NonZeroUsize, scale_progress};

    #[kithara_test_utils::kithara::test]
    fn progress_preserves_the_last_step_at_maximum_length() {
        let length = NonZeroUsize::MAX;
        let last = length.get() - 1;
        assert_eq!(scale_progress(last, length, length), last);
    }
}
