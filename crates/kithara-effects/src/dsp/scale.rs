use kithara_bufpool::{ByteBuffer, HasPool, PoolError, PoolRegion};
use kithara_dsp::filter::StatefulError;
use kithara_signal::SampleError;
use num_traits::ToPrimitive;

use crate::consts::{self, HISTORY_FRACTION_BITS};

/// Scale for level detectors. Integer histories contain 16 fractional bits.
pub(crate) fn full_scale<T: kithara_dsp::StatefulSample>() -> f64 {
    match T::DOMAIN {
        kithara_signal::SampleDomain::Float => 1.0,
        _ => f64::from(f64::RADIX).powi(i32::from(T::BIT_DEPTH) - 1 + HISTORY_FRACTION_BITS),
    }
}

/// Integer recurrences can retain a sub-code residual after rounding.
pub(crate) fn residual<T: kithara_dsp::StatefulSample>(level: f64, units: f64) -> f64 {
    match T::DOMAIN {
        kithara_signal::SampleDomain::Float => level,
        _ => (full_scale::<T>() * level).max(units),
    }
}

fn overflow() -> StatefulError {
    StatefulError::Sample(SampleError::ArithmeticOverflow)
}

/// Bridges unpacked working histories to unit-scaled `f64` nonlinear math.
pub(crate) trait WorkingHistory: Copy + Send + 'static {
    fn to_unit_f64(self, scale: f64) -> Option<f64>;
    fn from_unit_f64(value: f64, scale: f64) -> Result<Self, StatefulError>;
    fn sanitize_working(self) -> Self;
}

impl WorkingHistory for f64 {
    fn to_unit_f64(self, _: f64) -> Option<f64> {
        self.is_finite().then_some(self)
    }
    fn from_unit_f64(value: f64, _: f64) -> Result<Self, StatefulError> {
        if !value.is_finite() {
            return Err(overflow());
        }
        Ok(if value.is_subnormal() { 0.0 } else { value })
    }
    fn sanitize_working(self) -> Self {
        if self.is_finite() { self } else { 0.0 }
    }
}

impl WorkingHistory for i128 {
    fn to_unit_f64(self, scale: f64) -> Option<f64> {
        self.to_f64().map(|value| value / scale)
    }
    fn from_unit_f64(value: f64, scale: f64) -> Result<Self, StatefulError> {
        if !value.is_finite() {
            return Err(overflow());
        }
        let raw = (value * scale).round().to_i128().ok_or_else(overflow)?;
        if raw.unsigned_abs() > consts::WORKING_STATE_LIMIT {
            return Err(overflow());
        }
        Ok(raw)
    }
    fn sanitize_working(self) -> Self {
        self
    }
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
