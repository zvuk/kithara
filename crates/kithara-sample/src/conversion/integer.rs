use core::num::NonZeroU128;

use num_traits::cast;

use crate::{
    ConvertFrom, I24, IntSample, RoundNearest, Sample, SampleError, SamplePolicy, SampleRepr,
    Truncate, U24,
};

trait IntegerRounding {
    fn integer(code: i128, divisor: i128) -> i128;
    fn float(code: f64) -> f64;
}

impl RoundNearest {
    /// Round a signed code ratio to the nearest integer, with ties away from zero.
    /// Retain the full `i128` numerator until this final rounding step.
    #[must_use]
    #[inline]
    pub fn ratio(code: i128, divisor: NonZeroU128) -> i128 {
        let divisor = divisor.get();
        let magnitude = code.unsigned_abs();
        let quotient = magnitude / divisor;
        let remainder = magnitude % divisor;
        let rounded = quotient + u128::from(remainder >= divisor - remainder);
        if rounded == 1_u128 << 127 {
            // Only the negative endpoint can have this magnitude.
            return i128::MIN;
        }
        let rounded = i128::try_from(rounded).expect("rounded magnitude is below 2^127");
        if code < 0 { -rounded } else { rounded }
    }
}

impl IntegerRounding for Truncate {
    #[inline]
    fn integer(code: i128, divisor: i128) -> i128 {
        code / divisor
    }

    #[inline]
    fn float(code: f64) -> f64 {
        code.trunc()
    }
}

impl IntegerRounding for RoundNearest {
    #[inline]
    fn integer(code: i128, divisor: i128) -> i128 {
        let divisor = NonZeroU128::new(divisor.unsigned_abs())
            .expect("conversion divisor is a positive power of two");
        Self::ratio(code, divisor)
    }

    #[inline]
    fn float(code: f64) -> f64 {
        code.round()
    }
}

#[inline]
fn centered<S: IntSample, P: SamplePolicy<S>>(source: Sample<S, P>) -> i128 {
    S::to_i128(source.into_storage()) - S::EQUILIBRIUM_I128
}

#[inline]
fn finish<D: IntSample, Q: SamplePolicy<D>>(code: i128) -> Result<Sample<D, Q>, SampleError> {
    Q::validate()?;
    let raw = (code + D::EQUILIBRIUM_I128).clamp(D::MIN_I128, D::MAX_I128);
    let storage = D::from_i128_checked(raw)?;
    Q::check(storage)?;
    Ok(Sample::from_validated(storage))
}

#[inline]
fn integer<S, D, P, Q, Mode>(source: Sample<S, P>) -> Result<Sample<D, Q>, SampleError>
where
    S: IntSample,
    D: IntSample,
    P: SamplePolicy<S>,
    Q: SamplePolicy<D>,
    Mode: IntegerRounding,
{
    let code = centered(source);
    let code = if D::BIT_DEPTH >= S::BIT_DEPTH {
        code * (1_i128 << (D::BIT_DEPTH - S::BIT_DEPTH))
    } else {
        Mode::integer(code, 1_i128 << (S::BIT_DEPTH - D::BIT_DEPTH))
    };
    finish(code)
}

#[inline]
fn float<D: IntSample, Q: SamplePolicy<D>, Mode: IntegerRounding>(
    value: f64,
) -> Result<Sample<D, Q>, SampleError> {
    let scale = 2.0_f64.powi(i32::from(D::BIT_DEPTH) - 1);
    let code = cast(Mode::float((value * scale).clamp(-scale, scale)))
        .ok_or(SampleError::ArithmeticOverflow)?;
    finish(code)
}

macro_rules! integer_pair {
    ($src:ty, $dst:ty, $mode:ty) => {
        impl<P: SamplePolicy<$src>, Q: SamplePolicy<$dst>> ConvertFrom<Sample<$src, P>, $mode>
            for Sample<$dst, Q>
        {
            #[inline]
            fn convert_from(source: Sample<$src, P>, _: $mode) -> Result<Self, SampleError> {
                integer::<$src, $dst, P, Q, $mode>(source)
            }
        }
    };
}

macro_rules! integer_destination {
    ($dst:ty; $($src:ty),+) => {
        $(integer_pair!($src, $dst, Truncate);
        integer_pair!($src, $dst, RoundNearest);)+
    };
}

macro_rules! integer_matrix {
    ($($dst:ty),+) => {
        $(integer_destination!($dst; i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);)+
    };
}

integer_matrix!(i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);

macro_rules! float_to_integer {
    ($src:ty, $dst:ty, $mode:ty) => {
        impl<P: SamplePolicy<$src>, Q: SamplePolicy<$dst>> ConvertFrom<Sample<$src, P>, $mode>
            for Sample<$dst, Q>
        {
            #[inline]
            fn convert_from(source: Sample<$src, P>, _: $mode) -> Result<Self, SampleError> {
                float::<$dst, Q, $mode>(f64::from(source.get()))
            }
        }
    };
}

macro_rules! float_to_integers {
    ($($dst:ty),+) => {
        $(float_to_integer!(f32, $dst, Truncate);
        float_to_integer!(f32, $dst, RoundNearest);
        float_to_integer!(f64, $dst, Truncate);
        float_to_integer!(f64, $dst, RoundNearest);)+
    };
}

float_to_integers!(i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);

macro_rules! integer_to_float {
    ($src:ty, $dst:ty) => {
        impl<P: SamplePolicy<$src>, Q: SamplePolicy<$dst>>
            ConvertFrom<Sample<$src, P>, RoundNearest> for Sample<$dst, Q>
        {
            #[inline]
            fn convert_from(source: Sample<$src, P>, _: RoundNearest) -> Result<Self, SampleError> {
                let base: $dst = 2.0;
                let code: $dst = cast(centered(source)).ok_or(SampleError::ArithmeticOverflow)?;
                Self::new(code * base.powi(1 - i32::from(<$src as SampleRepr>::BIT_DEPTH)))
            }
        }
    };
}

macro_rules! integer_to_floats {
    ($($src:ty),+) => {
        $(integer_to_float!($src, f32);
        integer_to_float!($src, f64);)+
    };
}

integer_to_floats!(i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);

/// Decode one signed PCM16 code to its exact normalized amplitude.
#[must_use]
#[inline]
pub fn pcm16_to_f32(value: i16) -> f32 {
    f32::from(value) * (1.0 / 32768.0)
}

/// Convert raw f32 to PCM16 with half-away rounding and saturation.
/// NaN maps to zero. Infinities map to their respective rail.
#[must_use]
#[inline]
pub fn quantize_pcm16(value: f32) -> i16 {
    round_pcm16_scaled(f64::from(value) * 32768.0)
}

/// Round PCM16 LSB units with half-away ties and saturation.
/// NaN maps to zero. Infinities map to their respective rail.
#[must_use]
#[inline]
pub fn round_pcm16_scaled(scaled: f64) -> i16 {
    cast(RoundNearest::float(scaled).clamp(f64::from(i16::MIN), f64::from(i16::MAX))).unwrap_or(0)
}
