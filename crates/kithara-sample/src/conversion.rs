//! Exact PCM pairs and explicit destination quantization.

mod exact;
mod integer;

pub use integer::{pcm16_to_f32, quantize_pcm16, round_pcm16_scaled};

use crate::{Sample, SampleError, SamplePolicy, SampleRepr};

/// Truncate integer destination codes toward zero, then saturate.
#[derive(Copy, Clone, Debug, Default)]
pub struct Truncate;

/// Round float-to-integer ties away from zero and float ties to even.
#[derive(Copy, Clone, Debug, Default)]
pub struct RoundNearest;

/// Checked conversion with an explicit destination and quantization law.
///
/// Built-in pairs retain finite headroom until an integer destination needs saturation.
/// Destination range policies reject values outside their bounds.
pub trait ConvertFrom<S, Mode>: Sized {
    /// Convert a validated source without clipping to the destination policy.
    /// # Errors
    /// Returns [`SampleError`] if the destination representation or policy rejects the result.
    fn convert_from(source: S, mode: Mode) -> Result<Self, SampleError>;
}

impl<S: SampleRepr, P: SamplePolicy<S>> Sample<S, P> {
    /// Convert with an explicit quantization law and checked destination policy.
    /// # Errors
    /// Returns [`SampleError`] if the destination representation or policy rejects the result.
    #[inline]
    pub fn try_convert<D: ConvertFrom<Self, Mode>, Mode>(
        self,
        mode: Mode,
    ) -> Result<D, SampleError> {
        D::convert_from(self, mode)
    }
}

macro_rules! float_pair {
    ($src:ty, $dst:ty) => {
        impl<P: SamplePolicy<$src>, Q: SamplePolicy<$dst>>
            ConvertFrom<Sample<$src, P>, RoundNearest> for Sample<$dst, Q>
        {
            #[inline]
            fn convert_from(source: Sample<$src, P>, _: RoundNearest) -> Result<Self, SampleError> {
                let value = source.get();
                if f64::from(value.abs()) > f64::from(<$dst>::MAX) {
                    return Err(SampleError::OutOfRange);
                }
                Self::new(num_traits::cast(value).ok_or(SampleError::OutOfRange)?)
            }
        }
    };
}

float_pair!(f32, f32);
float_pair!(f32, f64);
float_pair!(f64, f32);
float_pair!(f64, f64);
