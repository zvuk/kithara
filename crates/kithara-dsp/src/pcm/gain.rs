use kithara_sample::{SampleError, SampleRepr};

use crate::consts::MAX_FRACTIONAL_BITS;

/// Failure preparing or running a typed PCM arithmetic kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PcmError {
    /// Two element-wise slices have different lengths.
    #[error("typed PCM length mismatch: left {left}, right {right}")]
    LengthMismatch { left: usize, right: usize },
    /// The range policy is invalid.
    #[error("invalid sample range policy: {0}")]
    Policy(SampleError),
    /// An output element failed its arithmetic or policy check.
    #[error("invalid sample at index {index}: {source}")]
    Sample {
        index: usize,
        #[source]
        source: SampleError,
    },
    /// The binary exponent exceeds the admitted range.
    #[error("invalid binary PCM gain")]
    InvalidGain,
    /// The complete expression cannot fit its working accumulator.
    #[error("typed PCM preparation bound exceeds the accumulator")]
    BoundExceeded,
    /// The operation or target has no real SIMD implementation.
    #[error("requested SIMD PCM route is unavailable")]
    SimdUnavailable,
}
/// Destination write policy after working-precision accumulation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Store {
    /// Reject output outside the representation or policy.
    Checked,
    /// Round, then clip to the representation and policy.
    Saturating,
}
/// Requested execution form for a typed PCM kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Route {
    /// Use the promoted entry form. Unmeasured kernels use scalar arithmetic.
    Default,
    /// Use the scalar control.
    Scalar,
    /// Require an available hardware SIMD candidate.
    Simd,
}
/// Working arithmetic selected for a typed PCM kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Working {
    /// Native `f32` arithmetic.
    F32,
    /// Native `f64` arithmetic.
    F64,
    /// Exact integer arithmetic bounded by `i128`.
    I128,
}
/// Route metadata recorded for one typed PCM call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RouteMeta {
    /// Execution form that ran.
    pub form: Route,
    /// Arithmetic used for the result.
    pub working: Working,
    /// Actual SIMD target, or `none` for scalar.
    pub target: &'static str,
}
/// Signed mantissa and binary shift. Gain equals `mantissa / 2^fractional_bits`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct BinaryGain {
    mantissa: i64,
    fractional_bits: u32,
}

impl BinaryGain {
    /// Admit a binary gain. Unity is `mantissa = 1`, `fractional_bits = 0`.
    /// # Errors
    /// Returns [`PcmError::InvalidGain`] when `fractional_bits` exceeds 126.
    pub fn try_new(mantissa: i64, fractional_bits: u32) -> Result<Self, PcmError> {
        if fractional_bits > MAX_FRACTIONAL_BITS {
            return Err(PcmError::InvalidGain);
        }
        let shift = mantissa.trailing_zeros().min(fractional_bits);
        let (mantissa, fractional_bits) = if mantissa == 0 {
            (0, 0)
        } else {
            (
                mantissa.wrapping_shr(shift),
                fractional_bits.wrapping_sub(shift),
            )
        };
        Ok(Self {
            mantissa,
            fractional_bits,
        })
    }
    /// Exact unity gain.
    #[must_use]
    pub const fn unity() -> Self {
        Self {
            mantissa: 1,
            fractional_bits: 0,
        }
    }
    /// Signed mantissa.
    #[must_use]
    pub const fn mantissa(self) -> i64 {
        self.mantissa
    }
    /// Binary shift applied after the product.
    #[must_use]
    pub const fn fractional_bits(self) -> u32 {
        self.fractional_bits
    }
    #[must_use]
    pub(crate) fn simd_mantissa(self) -> bool {
        i32::try_from(self.mantissa).is_ok()
    }
}
pub(crate) mod sealed {
    pub trait Sealed {}
}
/// Built-in PCM representation with an operation gain type.
pub trait TypedPcm: sealed::Sealed + SampleRepr {
    /// Native float gain or integer [`BinaryGain`].
    type Gain: Copy;
    /// Working arithmetic for this representation.
    const WORKING: Working;
}
