use std::num::NonZeroUsize;

use fearless_simd::Simd;
use kithara_sample::{I24, Sample, SamplePolicy, U24};

use super::{
    gain::{BinaryGain, PcmError, Route, RouteMeta, Store, TypedPcm, Working},
    math, simd,
};
use crate::backend::route::{dispatch_simd, simd_native, simd_target};

#[doc(hidden)]
pub trait Kernel: TypedPcm {
    fn prepare(gain: Option<Self::Gain>, fan_in: usize, addend: bool) -> Result<(), PcmError>;
    fn scale_scalar<P: SamplePolicy<Self>>(
        samples: &mut [Sample<Self, P>],
        gain: Self::Gain,
        store: Store,
        write: bool,
    ) -> Result<usize, PcmError>;

    fn add_scalar<P: SamplePolicy<Self>>(
        input: &[Sample<Self, P>],
        acc: &mut [Sample<Self, P>],
        store: Store,
        write: bool,
    ) -> Result<usize, PcmError>;

    fn scale_add_scalar<P: SamplePolicy<Self>>(
        input: &[Sample<Self, P>],
        gain: Self::Gain,
        acc: &mut [Sample<Self, P>],
        store: Store,
        write: bool,
    ) -> Result<usize, PcmError>;

    fn downmix_scalar<P: SamplePolicy<Self>>(
        input: &[Sample<Self, P>],
        channels: NonZeroUsize,
        output: &mut [Sample<Self, P>],
        store: Store,
        write: bool,
    ) -> Result<usize, PcmError>;
    fn simd_scale_ready(gain: Self::Gain) -> bool;
    fn simd_add_ready() -> bool;
    fn simd_scale_add_ready() -> bool {
        Self::simd_add_ready() && matches!(simd_target(), "neon" | "avx2" | "avx512")
    }

    fn scale_simd<P: SamplePolicy<Self>>(
        samples: &mut [Sample<Self, P>],
        gain: Self::Gain,
        store: Store,
        write: bool,
    ) -> Result<usize, PcmError>;

    fn add_simd<P: SamplePolicy<Self>>(
        input: &[Sample<Self, P>],
        acc: &mut [Sample<Self, P>],
        store: Store,
        write: bool,
    ) -> Result<usize, PcmError>;

    fn scale_add_simd<P: SamplePolicy<Self>>(
        input: &[Sample<Self, P>],
        gain: Self::Gain,
        acc: &mut [Sample<Self, P>],
        store: Store,
        write: bool,
    ) -> Result<usize, PcmError>;
}

fn meta(form: Route, working: Working) -> RouteMeta {
    let target = if matches!(form, Route::Simd) {
        simd_target()
    } else {
        "none"
    };
    RouteMeta {
        form,
        working,
        target,
    }
}

fn select(requested: Route, ready_op: bool) -> Result<Route, PcmError> {
    let ready = ready_op && simd_native();
    match (requested, ready) {
        (Route::Scalar, _) => Ok(Route::Scalar),
        (Route::Simd, true) => Ok(Route::Simd),
        (Route::Simd, false) => Err(PcmError::SimdUnavailable),
        // Candidate routes require the existing benchmark promotion gate.
        (Route::Default, _) => Ok(Route::Scalar),
    }
}

fn two_pass<F>(mut pass: F) -> Result<usize, PcmError>
where
    F: FnMut(bool) -> Result<usize, PcmError>,
{
    pass(false)?;
    pass(true)
}

fn same_len(left: usize, right: usize) -> Result<(), PcmError> {
    if left == right {
        Ok(())
    } else {
        Err(PcmError::LengthMismatch { left, right })
    }
}

/// Scale with an explicit route and return its working precision and target.
/// # Errors
/// Rejects invalid gain, bounds, policy or an unavailable route before writes.
pub fn scale_kernel<T: Kernel, P: SamplePolicy<T>>(
    samples: &mut [Sample<T, P>],
    gain: T::Gain,
    store: Store,
    route: Route,
) -> Result<(usize, RouteMeta), PcmError> {
    math::policy::<T, P>()?;
    T::prepare(Some(gain), 1, false)?;
    let form = select(route, T::simd_scale_ready(gain))?;
    let count = two_pass(|write| match form {
        Route::Simd => T::scale_simd(samples, gain, store, write),
        _ => T::scale_scalar(samples, gain, store, write),
    })?;
    Ok((count, meta(form, T::WORKING)))
}

/// Add equal-length slices with an explicit route.
/// # Errors
/// Rejects unequal lengths, bounds, policy or an unavailable route before writes.
pub fn add_kernel<T: Kernel, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    acc: &mut [Sample<T, P>],
    store: Store,
    route: Route,
) -> Result<(usize, RouteMeta), PcmError> {
    math::policy::<T, P>()?;
    same_len(acc.len(), input.len())?;
    T::prepare(None, 2, false)?;
    let form = select(route, T::simd_add_ready())?;
    let count = two_pass(|write| match form {
        Route::Simd => T::add_simd(input, acc, store, write),
        _ => T::add_scalar(input, acc, store, write),
    })?;
    Ok((count, meta(form, T::WORKING)))
}

/// Scale-add equal-length slices with an explicit route.
/// # Errors
/// Rejects unequal lengths, gain, bounds, policy or an unavailable route before writes.
pub fn scale_add_kernel<T: Kernel, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    gain: T::Gain,
    acc: &mut [Sample<T, P>],
    store: Store,
    route: Route,
) -> Result<(usize, RouteMeta), PcmError> {
    math::policy::<T, P>()?;
    same_len(acc.len(), input.len())?;
    T::prepare(Some(gain), 1, true)?;
    let form = select(route, T::simd_scale_add_ready())?;
    let count = two_pass(|write| match form {
        Route::Simd => T::scale_add_simd(input, gain, acc, store, write),
        _ => T::scale_add_scalar(input, gain, acc, store, write),
    })?;
    Ok((count, meta(form, T::WORKING)))
}

/// Average complete frames with an explicit route.
/// # Errors
/// Rejects bounds, policy or an unavailable route before writes.
pub fn downmix_kernel<T: Kernel, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    channels: NonZeroUsize,
    output: &mut [Sample<T, P>],
    store: Store,
    route: Route,
) -> Result<(usize, RouteMeta), PcmError> {
    math::policy::<T, P>()?;
    T::prepare(None, channels.get(), false)?;
    if matches!(route, Route::Simd) {
        return Err(PcmError::SimdUnavailable);
    }
    let count = two_pass(|write| T::downmix_scalar(input, channels, output, store, write))?;
    Ok((count, meta(Route::Scalar, T::WORKING)))
}

macro_rules! scalar_lanes {
    ($scale:ident, $add:ident, $madd:ident, $downmix:ident) => {
        fn scale_scalar<P: SamplePolicy<Self>>(
            s: &mut [Sample<Self, P>],
            g: Self::Gain,
            st: Store,
            w: bool,
        ) -> Result<usize, PcmError> {
            math::$scale::<Self, P>(s, g, st, w)
        }
        fn add_scalar<P: SamplePolicy<Self>>(
            i: &[Sample<Self, P>],
            a: &mut [Sample<Self, P>],
            st: Store,
            w: bool,
        ) -> Result<usize, PcmError> {
            math::$add::<Self, P>(i, a, st, w)
        }
        fn scale_add_scalar<P: SamplePolicy<Self>>(
            i: &[Sample<Self, P>],
            g: Self::Gain,
            a: &mut [Sample<Self, P>],
            st: Store,
            w: bool,
        ) -> Result<usize, PcmError> {
            math::$madd::<Self, P>(i, g, a, st, w)
        }
        fn downmix_scalar<P: SamplePolicy<Self>>(
            i: &[Sample<Self, P>],
            c: NonZeroUsize,
            o: &mut [Sample<Self, P>],
            st: Store,
            w: bool,
        ) -> Result<usize, PcmError> {
            math::$downmix::<Self, P>(i, c, o, st, w)
        }
    };
}

macro_rules! float_kernel {
    ($ty:ty, $working:expr, $scale:path, $add:path, $madd:path) => {
        impl super::gain::sealed::Sealed for $ty {}
        impl TypedPcm for $ty {
            type Gain = $ty;
            const WORKING: Working = $working;
        }
        impl Kernel for $ty {
            fn prepare(gain: Option<Self::Gain>, _: usize, _: bool) -> Result<(), PcmError> {
                gain.map_or(Ok(()), |g| math::float_gain::<Self>(g).map(|_| ()))
            }
            scalar_lanes!(
                float_scale_pass,
                float_add_pass,
                float_scale_add_pass,
                float_downmix_pass
            );
            fn simd_scale_ready(_: Self::Gain) -> bool {
                true
            }
            fn simd_add_ready() -> bool {
                true
            }
            fn scale_simd<P: SamplePolicy<Self>>(
                s: &mut [Sample<Self, P>],
                g: Self::Gain,
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                dispatch_simd!($scale, s, g, st, w)
            }
            fn add_simd<P: SamplePolicy<Self>>(
                i: &[Sample<Self, P>],
                a: &mut [Sample<Self, P>],
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                dispatch_simd!($add, i, a, st, w)
            }
            fn scale_add_simd<P: SamplePolicy<Self>>(
                i: &[Sample<Self, P>],
                g: Self::Gain,
                a: &mut [Sample<Self, P>],
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                dispatch_simd!($madd, i, g, a, st, w)
            }
        }
    };
}

macro_rules! int_kernel {
    ($ty:ty, $ready:expr, $scale:path) => {
        impl super::gain::sealed::Sealed for $ty {}
        impl TypedPcm for $ty {
            type Gain = BinaryGain;
            const WORKING: Working = Working::I128;
        }
        impl Kernel for $ty {
            fn prepare(gain: Option<Self::Gain>, fan: usize, addend: bool) -> Result<(), PcmError> {
                math::prepare_int::<Self>(gain, fan, addend)
            }
            scalar_lanes!(
                int_scale_pass,
                int_add_pass,
                int_scale_add_pass,
                int_downmix_pass
            );
            fn simd_scale_ready(gain: Self::Gain) -> bool {
                $ready(gain)
            }
            fn simd_add_ready() -> bool {
                false
            }
            fn scale_simd<P: SamplePolicy<Self>>(
                s: &mut [Sample<Self, P>],
                g: Self::Gain,
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                dispatch_simd!($scale, s, g, st, w)
            }
            fn add_simd<P: SamplePolicy<Self>>(
                _: &[Sample<Self, P>],
                _: &mut [Sample<Self, P>],
                _: Store,
                _: bool,
            ) -> Result<usize, PcmError> {
                Err(PcmError::SimdUnavailable)
            }
            fn scale_add_simd<P: SamplePolicy<Self>>(
                _: &[Sample<Self, P>],
                _: Self::Gain,
                _: &mut [Sample<Self, P>],
                _: Store,
                _: bool,
            ) -> Result<usize, PcmError> {
                Err(PcmError::SimdUnavailable)
            }
        }
    };
}

fn no_int_simd(_: BinaryGain) -> bool {
    false
}
fn i16_simd(gain: BinaryGain) -> bool {
    i16::try_from(gain.mantissa()).is_ok() && simd_target() != "sse2"
}
fn i32_simd(gain: BinaryGain) -> bool {
    // `fearless_simd` implements NEON `i64` multiplication with scalar lanes.
    gain.simd_mantissa() && simd_target() != "neon"
}
fn any_int_simd(_: BinaryGain) -> bool {
    true
}

fn scale_none_simd<S: Simd, T: Kernel, P: SamplePolicy<T>>(
    _: S,
    _: &mut [Sample<T, P>],
    _: BinaryGain,
    _: Store,
    _: bool,
) -> Result<usize, PcmError> {
    Err(PcmError::SimdUnavailable)
}

float_kernel!(
    f32,
    Working::F32,
    simd::scale_f32,
    simd::add_f32,
    simd::scale_add_f32
);
float_kernel!(
    f64,
    Working::F64,
    simd::scale_f64,
    simd::add_f64,
    simd::scale_add_f64
);
int_kernel!(i16, i16_simd, simd::scale_i16);
int_kernel!(u16, any_int_simd, simd::scale_u16);
int_kernel!(i32, i32_simd, simd::scale_i32);
int_kernel!(u32, any_int_simd, simd::scale_u32);
int_kernel!(I24, i32_simd, simd::scale_i24);
int_kernel!(U24, any_int_simd, simd::scale_u24);
int_kernel!(i8, no_int_simd, scale_none_simd);
int_kernel!(u8, no_int_simd, scale_none_simd);
int_kernel!(i64, no_int_simd, scale_none_simd);
int_kernel!(u64, no_int_simd, scale_none_simd);
