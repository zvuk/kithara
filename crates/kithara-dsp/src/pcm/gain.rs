use kithara_sample::{I24, RawLayoutRepr, SampleError, SampleRepr, U24};

mod consts {
    pub(crate) const MAX_FRACTIONAL_BITS: u32 = 126;
}

/// Failure preparing or running a typed PCM arithmetic kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PcmError {
    #[error("typed PCM length mismatch: left {left}, right {right}")]
    LengthMismatch { left: usize, right: usize },
    #[error("invalid sample range policy: {0}")]
    Policy(SampleError),
    #[error("invalid sample at index {index}: {source}")]
    Sample {
        index: usize,
        #[source]
        source: SampleError,
    },
    #[error("invalid binary PCM gain")]
    InvalidGain,
    #[error("typed PCM preparation bound exceeds the accumulator")]
    BoundExceeded,
    #[error("requested SIMD PCM route is unavailable")]
    SimdUnavailable,
}

/// Destination write policy after working-precision accumulation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Store {
    Checked,
    Saturating,
}

/// Requested execution form for a typed PCM kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Route {
    Default,
    Scalar,
    Simd,
}

/// Working arithmetic selected for a typed PCM kernel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Working {
    F32,
    F64,
    I128,
}

/// Route metadata recorded for one typed PCM call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RouteMeta {
    form: Route,
    working: Working,
    target: &'static str,
}

impl RouteMeta {
    pub(crate) const fn new(form: Route, working: Working, target: &'static str) -> Self {
        Self { form, working, target }
    }

    /// Form that ran.
    #[must_use]
    pub const fn form(self) -> Route { self.form }

    /// Working arithmetic.
    #[must_use]
    pub const fn working(self) -> Working { self.working }

    /// SIMD target name, or `none` for scalar.
    #[must_use]
    pub const fn target(self) -> &'static str { self.target }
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
    pub fn new(mantissa: i64, fractional_bits: u32) -> Result<Self, PcmError> {
        if fractional_bits > consts::MAX_FRACTIONAL_BITS {
            return Err(PcmError::InvalidGain);
        }
        Ok(Self { mantissa, fractional_bits })
    }

    /// Exact unity gain.
    #[must_use]
    pub const fn unity() -> Self {
        Self { mantissa: 1, fractional_bits: 0 }
    }

    /// Signed mantissa.
    #[must_use]
    pub const fn mantissa(self) -> i64 { self.mantissa }

    /// Binary shift applied after the product.
    #[must_use]
    pub const fn fractional_bits(self) -> u32 { self.fractional_bits }

    /// Whether a widened `i16`/`i32` SIMD multiply can hold this mantissa.
    #[must_use]
    pub(crate) fn simd_mantissa(self) -> bool {
        i32::try_from(self.mantissa).is_ok()
    }
}

pub(crate) mod sealed {
    pub trait Sealed {}
}

/// Built-in PCM representation with an operation gain type.
pub trait TypedPcm: sealed::Sealed + SampleRepr + RawLayoutRepr {
    /// Native float gain or integer [`BinaryGain`].
    type Gain: Copy;
    /// Working arithmetic for this representation.
    const WORKING: Working;
}

macro_rules! float_pcm {
    ($ty:ty, $working:expr) => {
        impl sealed::Sealed for $ty {}
        impl TypedPcm for $ty {
            type Gain = $ty;
            const WORKING: Working = $working;
        }
    };
}

macro_rules! int_pcm {
    ($ty:ty) => {
        impl sealed::Sealed for $ty {}
        impl TypedPcm for $ty {
            type Gain = BinaryGain;
            const WORKING: Working = Working::I128;
        }
    };
}

float_pcm!(f32, Working::F32);
float_pcm!(f64, Working::F64);
int_pcm!(i8);
int_pcm!(u8);
int_pcm!(i16);
int_pcm!(u16);
int_pcm!(I24);
int_pcm!(U24);
int_pcm!(i32);
int_pcm!(u32);
int_pcm!(i64);
int_pcm!(u64);
