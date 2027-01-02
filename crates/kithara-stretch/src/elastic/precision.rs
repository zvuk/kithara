use std::fmt;

use kithara_signal::{I24, IntSample, Sample, SampleDomain, SamplePolicy, SampleRepr, U24};
use num_traits::ToPrimitive;

use super::ElasticError;

/// Static PCM representation identity at an elastic boundary.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub struct SampleFormat {
    domain: SampleDomain,
    bit_depth: u16,
}

impl SampleFormat {
    /// IEEE 754 single-precision float PCM.
    pub const F32: Self = Self::new(SampleDomain::Float, 32);
    /// IEEE 754 double-precision float PCM.
    pub const F64: Self = Self::new(SampleDomain::Float, 64);

    /// Constructs a sample format descriptor from domain and bit depth.
    #[must_use]
    pub const fn new(domain: SampleDomain, bit_depth: u16) -> Self {
        Self { domain, bit_depth }
    }

    /// Returns the format descriptor for a [`SampleRepr`].
    #[must_use]
    pub const fn of<T: SampleRepr>() -> Self {
        Self::new(T::DOMAIN, T::BIT_DEPTH)
    }

    /// Returns the bit width of this representation.
    #[must_use]
    pub const fn bit_depth(self) -> u16 {
        self.bit_depth
    }

    /// Returns the numeric domain of this representation.
    #[must_use]
    pub const fn domain(self) -> SampleDomain {
        self.domain
    }

    /// Returns whether converting from `self` to `target` loses precision.
    #[must_use]
    pub const fn is_narrowed_to(self, target: Self) -> bool {
        const F32_BITS: u16 = 32;
        const F32_SIGNIFICAND: u16 = 24;
        const F64_BITS: u16 = 64;
        const F64_SIGNIFICAND: u16 = 53;

        if self.bit_depth == target.bit_depth
            && matches!(
                (self.domain, target.domain),
                (SampleDomain::Float, SampleDomain::Float)
                    | (SampleDomain::SignedInt, SampleDomain::SignedInt)
                    | (SampleDomain::UnsignedInt, SampleDomain::UnsignedInt)
            )
        {
            return false;
        }
        match target.domain {
            SampleDomain::Float => match self.domain {
                SampleDomain::Float => self.bit_depth > target.bit_depth,
                SampleDomain::SignedInt | SampleDomain::UnsignedInt => {
                    let significand_bits = match target.bit_depth {
                        F32_BITS => F32_SIGNIFICAND,
                        F64_BITS => F64_SIGNIFICAND,
                        _ => 0,
                    };
                    self.bit_depth > significand_bits
                }
            },
            SampleDomain::SignedInt | SampleDomain::UnsignedInt => match self.domain {
                SampleDomain::Float => true,
                SampleDomain::SignedInt | SampleDomain::UnsignedInt => {
                    self.bit_depth > target.bit_depth
                }
            },
        }
    }
}

impl fmt::Display for SampleFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let prefix = match self.domain {
            SampleDomain::Float => "f",
            SampleDomain::SignedInt => "i",
            SampleDomain::UnsignedInt => "u",
        };
        write!(f, "{prefix}{}", self.bit_depth)
    }
}

/// Admission policy when the requested sample representation differs from a backend's native port.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum ElasticPrecisionPolicy {
    /// Reject any representation that the backend does not process natively.
    #[default]
    Exact,
    /// Permit explicit ingress and egress conversion at the backend's audio boundary.
    Adapt,
}

/// One explicit sample-representation crossing at an elastic boundary.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub struct ElasticConversion {
    from: SampleFormat,
    to: SampleFormat,
}

impl ElasticConversion {
    /// Constructs a directed conversion descriptor.
    #[must_use]
    pub const fn new(from: SampleFormat, to: SampleFormat) -> Self {
        Self { from, to }
    }

    /// Returns the source sample format.
    #[must_use]
    pub const fn from_format(self) -> SampleFormat {
        self.from
    }

    /// Returns whether this crossing narrows precision.
    #[must_use]
    pub const fn is_narrowing(self) -> bool {
        self.from.is_narrowed_to(self.to)
    }

    /// Returns the destination sample format.
    #[must_use]
    pub const fn to_format(self) -> SampleFormat {
        self.to
    }
}

/// Representation boundary disclosed by an elastic engine before activation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub struct ElasticBoundary {
    requested: SampleFormat,
    native_audio: SampleFormat,
    fixed_audio_port: bool,
    ingress: Option<ElasticConversion>,
    egress: Option<ElasticConversion>,
}

impl ElasticBoundary {
    /// Declares a generic engine that processes the requested format natively without a fixed port.
    #[must_use]
    pub const fn native(format: SampleFormat) -> Self {
        Self {
            requested: format,
            native_audio: format,
            fixed_audio_port: false,
            ingress: None,
            egress: None,
        }
    }

    /// Declares a fixed-port engine whose native audio format matches the requested format.
    #[must_use]
    pub const fn fixed_native(format: SampleFormat) -> Self {
        Self {
            requested: format,
            native_audio: format,
            fixed_audio_port: true,
            ingress: None,
            egress: None,
        }
    }

    /// Resolves admission for a fixed-port backend under `policy`.
    ///
    /// # Errors
    /// Returns [`ElasticError::UnsupportedSampleFormat`] when `policy` is
    /// [`ElasticPrecisionPolicy::Exact`] and `requested != native_audio`.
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
            ElasticPrecisionPolicy::Adapt => Ok(Self {
                requested,
                native_audio,
                fixed_audio_port: true,
                ingress: Some(ElasticConversion::new(requested, native_audio)),
                egress: Some(ElasticConversion::new(native_audio, requested)),
            }),
        }
    }

    /// Returns the number of explicit format crossings at this boundary.
    #[must_use]
    pub const fn conversion_count(self) -> usize {
        self.ingress.is_some() as usize + self.egress.is_some() as usize
    }

    /// Returns the egress conversion from native audio back to the requested format, if any.
    #[must_use]
    pub const fn egress(self) -> Option<ElasticConversion> {
        self.egress
    }

    /// Returns whether the underlying engine has a fixed native audio port.
    #[must_use]
    pub const fn fixed_audio_port(self) -> bool {
        self.fixed_audio_port
    }

    /// Returns the ingress conversion from requested format to native audio, if any.
    #[must_use]
    pub const fn ingress(self) -> Option<ElasticConversion> {
        self.ingress
    }

    /// Returns whether any boundary crossing narrows precision.
    #[must_use]
    pub const fn is_narrowing(self) -> bool {
        let ingress = match self.ingress {
            Some(crossing) => crossing.is_narrowing(),
            None => false,
        };
        let egress = match self.egress {
            Some(crossing) => crossing.is_narrowing(),
            None => false,
        };
        ingress || egress
    }

    /// Returns the native audio buffer format of the underlying engine.
    #[must_use]
    pub const fn native_audio(self) -> SampleFormat {
        self.native_audio
    }

    /// Returns the sample format requested by the caller.
    #[must_use]
    pub const fn requested(self) -> SampleFormat {
        self.requested
    }

    /// Returns whether adaptation converts samples across the boundary.
    #[must_use]
    pub const fn requires_conversion(self) -> bool {
        self.ingress.is_some() || self.egress.is_some()
    }
}

/// Sample element carried across an [`crate::ElasticEngine`] boundary.
pub trait ElasticSample: Copy + Send + Sync + 'static {
    /// Static format descriptor for this sample element.
    const FORMAT: SampleFormat;

    /// Converts an `f32` value from a single-precision port into this sample type.
    ///
    /// # Errors
    /// Returns [`ElasticError::SampleConversion`] when `value` is not finite or
    /// the target policy rejects the converted value.
    fn decode_f32(value: f32) -> Result<Self, ElasticError>;

    /// Converts this sample into an `f32` value for a single-precision audio port.
    fn encode_f32(self) -> f32;

    /// Returns physical silence for this sample type.
    ///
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

impl<P: SamplePolicy<f32> + Send + Sync + 'static> ElasticSample for Sample<f32, P> {
    const FORMAT: SampleFormat = SampleFormat::F32;

    #[inline]
    fn decode_f32(value: f32) -> Result<Self, ElasticError> {
        if !value.is_finite() {
            return Err(ElasticError::SampleConversion);
        }
        Self::sanitize(value).map_err(|_| ElasticError::SampleConversion)
    }

    #[inline]
    fn encode_f32(self) -> f32 {
        self.get()
    }

    #[inline]
    fn silence() -> Result<Self, ElasticError> {
        Self::silence().map_err(|_| ElasticError::SampleConversion)
    }
}

impl<P: SamplePolicy<f64> + Send + Sync + 'static> ElasticSample for Sample<f64, P> {
    const FORMAT: SampleFormat = SampleFormat::F64;

    #[inline]
    fn decode_f32(value: f32) -> Result<Self, ElasticError> {
        if !value.is_finite() {
            return Err(ElasticError::SampleConversion);
        }
        Self::sanitize(f64::from(value)).map_err(|_| ElasticError::SampleConversion)
    }

    #[inline]
    fn encode_f32(self) -> f32 {
        self.get()
            .clamp(f64::from(-f32::MAX), f64::from(f32::MAX))
            .to_f32()
            .unwrap_or(0.0)
    }

    #[inline]
    fn silence() -> Result<Self, ElasticError> {
        Self::silence().map_err(|_| ElasticError::SampleConversion)
    }
}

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
    let scaled = f64::from(value).clamp(-1.0, 1.0) * scale;
    let code = scaled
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
