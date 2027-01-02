use std::fmt;

use kithara_signal::{I24, IntSample, Sample, SampleDomain, SamplePolicy, SampleRepr, U24};
use num_traits::ToPrimitive;

use super::ElasticError;

/// Static PCM representation identity at an elastic boundary.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get, copy)]
#[non_exhaustive]
pub struct SampleFormat {
    domain: SampleDomain,
    bit_depth: u16,
}

impl SampleFormat {
    pub const F32: Self = Self::new(SampleDomain::Float, 32);
    pub const F64: Self = Self::new(SampleDomain::Float, 64);
    #[must_use]
    pub const fn new(domain: SampleDomain, bit_depth: u16) -> Self {
        Self { domain, bit_depth }
    }
    #[must_use]
    pub const fn of<T: SampleRepr>() -> Self {
        Self::new(T::DOMAIN, T::BIT_DEPTH)
    }

    /// Returns whether converting from `self` to `target` loses precision.
    #[must_use]
    pub const fn is_narrowed_to(self, target: Self) -> bool {
        const F32_BITS: u16 = 32;
        const F32_SIG: u16 = 24;
        const F64_BITS: u16 = 64;
        const F64_SIG: u16 = 53;

        match (self.domain, target.domain) {
            (SampleDomain::Float, SampleDomain::Float) => self.bit_depth > target.bit_depth,
            (SampleDomain::SignedInt | SampleDomain::UnsignedInt, SampleDomain::Float) => {
                let sig = match target.bit_depth {
                    F32_BITS => F32_SIG,
                    F64_BITS => F64_SIG,
                    _ => 0,
                };
                self.bit_depth > sig
            }
            (SampleDomain::Float, SampleDomain::SignedInt | SampleDomain::UnsignedInt) => true,
            (
                SampleDomain::SignedInt | SampleDomain::UnsignedInt,
                SampleDomain::SignedInt | SampleDomain::UnsignedInt,
            ) => self.bit_depth > target.bit_depth,
        }
    }
}

impl fmt::Display for SampleFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let p = match self.domain {
            SampleDomain::Float => "f",
            SampleDomain::SignedInt => "i",
            SampleDomain::UnsignedInt => "u",
        };
        write!(f, "{p}{}", self.bit_depth)
    }
}

/// Admission policy when requested PCM differs from a backend's native port.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum ElasticPrecisionPolicy {
    #[default]
    Exact,
    Adapt,
}

/// One explicit sample-representation crossing at an elastic boundary.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get, copy)]
#[non_exhaustive]
pub struct ElasticConversion {
    from_format: SampleFormat,
    to_format: SampleFormat,
}

impl ElasticConversion {
    #[must_use]
    pub const fn new(from_format: SampleFormat, to_format: SampleFormat) -> Self {
        Self {
            from_format,
            to_format,
        }
    }

    #[must_use]
    pub const fn is_narrowing(self) -> bool {
        self.from_format.is_narrowed_to(self.to_format)
    }
}

/// Representation boundary disclosed by an elastic engine before activation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(get, copy)]
#[non_exhaustive]
pub struct ElasticBoundary {
    requested: SampleFormat,
    native_audio: SampleFormat,
    fixed_audio_port: bool,
    ingress: Option<ElasticConversion>,
    egress: Option<ElasticConversion>,
}

impl ElasticBoundary {
    const fn parts(
        requested: SampleFormat,
        native_audio: SampleFormat,
        fixed_audio_port: bool,
        ingress: Option<ElasticConversion>,
        egress: Option<ElasticConversion>,
    ) -> Self {
        Self {
            requested,
            native_audio,
            fixed_audio_port,
            ingress,
            egress,
        }
    }

    #[must_use]
    pub const fn native(format: SampleFormat) -> Self {
        Self::parts(format, format, false, None, None)
    }

    #[must_use]
    pub const fn fixed_native(format: SampleFormat) -> Self {
        Self::parts(format, format, true, None, None)
    }

    /// Resolves admission for a fixed-port backend under `policy`.
    /// # Errors
    /// Returns [`ElasticError::UnsupportedSampleFormat`] in exact mode when formats differ.
    pub fn resolve(
        requested: SampleFormat,
        native_audio: SampleFormat,
        policy: ElasticPrecisionPolicy,
    ) -> Result<Self, ElasticError> {
        if requested == native_audio {
            return Ok(Self::fixed_native(native_audio));
        }
        match policy {
            ElasticPrecisionPolicy::Exact => Err(ElasticError::UnsupportedSampleFormat {
                requested,
                native: native_audio,
            }),
            ElasticPrecisionPolicy::Adapt => Ok(Self::parts(
                requested,
                native_audio,
                true,
                Some(ElasticConversion::new(requested, native_audio)),
                Some(ElasticConversion::new(native_audio, requested)),
            )),
        }
    }

    #[must_use]
    pub const fn conversion_count(self) -> usize {
        (if self.ingress.is_some() { 1 } else { 0 }) + (if self.egress.is_some() { 1 } else { 0 })
    }

    #[must_use]
    pub const fn is_narrowing(self) -> bool {
        matches!(self.ingress, Some(c) if c.is_narrowing())
            || matches!(self.egress, Some(c) if c.is_narrowing())
    }

    #[must_use]
    pub const fn requires_conversion(self) -> bool {
        self.ingress.is_some() || self.egress.is_some()
    }
}

/// Sample element carried across an [`crate::ElasticEngine`] boundary.
pub trait ElasticSample: Copy + Send + Sync + 'static {
    const FORMAT: SampleFormat;

    /// Converts an `f32` value from a single-precision port into this sample type.
    /// # Errors
    /// Returns [`ElasticError::SampleConversion`] if `value` is not finite or rejected.
    fn decode_f32(value: f32) -> Result<Self, ElasticError>;

    /// Converts this sample into an `f32` value for a single-precision audio port.
    fn encode_f32(self) -> f32;

    /// Returns physical silence for this sample type.
    /// # Errors
    /// Returns [`ElasticError::SampleConversion`] if the policy rejects silence.
    fn silence() -> Result<Self, ElasticError>;
}

impl ElasticSample for f32 {
    const FORMAT: SampleFormat = SampleFormat::F32;
    #[inline]
    fn decode_f32(value: f32) -> Result<Self, ElasticError> {
        Ok(value)
    }
    #[inline]
    fn encode_f32(self) -> f32 {
        self
    }
    #[inline]
    fn silence() -> Result<Self, ElasticError> {
        Ok(0.0)
    }
}

macro_rules! impl_float_elastic_sample {
    ($ty:ty, $fmt:expr, $decode:expr, $encode:expr) => {
        impl<P: SamplePolicy<$ty> + Send + Sync + 'static> ElasticSample for Sample<$ty, P> {
            const FORMAT: SampleFormat = $fmt;
            #[inline]
            fn decode_f32(value: f32) -> Result<Self, ElasticError> {
                if !value.is_finite() {
                    return Err(ElasticError::SampleConversion);
                }
                Self::sanitize($decode(value)).map_err(|_| ElasticError::SampleConversion)
            }
            #[inline]
            fn encode_f32(self) -> f32 {
                $encode(self.get())
            }
            #[inline]
            fn silence() -> Result<Self, ElasticError> {
                Self::silence().map_err(|_| ElasticError::SampleConversion)
            }
        }
    };
}

impl_float_elastic_sample!(f32, SampleFormat::F32, |v: f32| v, |v: f32| v);
impl_float_elastic_sample!(f64, SampleFormat::F64, f64::from, |v: f64| {
    v.clamp(f64::from(-f32::MAX), f64::from(f32::MAX))
        .to_f32()
        .unwrap_or(0.0)
});

fn int_to_f32<T: IntSample, P: SamplePolicy<T>>(sample: Sample<T, P>) -> f32 {
    const RADIX: f64 = 2.0;
    let storage = T::try_from_raw(sample.get()).unwrap_or(T::EQUILIBRIUM);
    let centered = T::to_i128(storage) - T::EQUILIBRIUM_I128;
    let scale = RADIX.powi(i32::from(T::BIT_DEPTH) - 1);
    (centered.to_f64().unwrap_or(0.0) / scale)
        .to_f32()
        .unwrap_or(0.0)
}

fn f32_to_int<T: IntSample, P: SamplePolicy<T>>(value: f32) -> Result<Sample<T, P>, ElasticError> {
    const RADIX: f64 = 2.0;
    if !value.is_finite() {
        return Err(ElasticError::SampleConversion);
    }
    let scale = RADIX.powi(i32::from(T::BIT_DEPTH) - 1);
    let code = (f64::from(value).clamp(-1.0, 1.0) * scale)
        .round()
        .to_i128()
        .ok_or(ElasticError::SampleConversion)?;
    let raw = (code + T::EQUILIBRIUM_I128).clamp(T::MIN_I128, T::MAX_I128);
    let storage = T::from_i128_checked(raw).map_err(|_| ElasticError::SampleConversion)?;
    Sample::sanitize(T::to_raw(storage)).map_err(|_| ElasticError::SampleConversion)
}

macro_rules! impl_int_elastic_sample {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl<P: SamplePolicy<$ty> + Send + Sync + 'static> ElasticSample for Sample<$ty, P> {
                const FORMAT: SampleFormat = SampleFormat::of::<$ty>();
                #[inline]
                fn decode_f32(value: f32) -> Result<Self, ElasticError> {
                    f32_to_int::<$ty, P>(value)
                }
                #[inline]
                fn encode_f32(self) -> f32 {
                    int_to_f32::<$ty, P>(self)
                }
                #[inline]
                fn silence() -> Result<Self, ElasticError> {
                    Self::silence().map_err(|_| ElasticError::SampleConversion)
                }
            }
        )+
    };
}

impl_int_elastic_sample!(i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);
