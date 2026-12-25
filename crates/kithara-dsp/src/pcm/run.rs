use std::num::NonZeroUsize;

use kithara_sample::{I24, Sample, SamplePolicy, U24};

use super::{
    gain::{BinaryGain, PcmError, Route, RouteMeta, Store, TypedPcm, Working},
    math, simd,
};
use crate::backend::route::{dispatch_simd, simd_target};

#[doc(hidden)]
pub trait Kernel: TypedPcm {
    fn prepare(gain: Option<Self::Gain>, fan_in: usize, addend: bool) -> Result<(), PcmError>;
    fn scale<P: SamplePolicy<Self>>(
        samples: &mut [Sample<Self, P>],
        gain: Self::Gain,
        store: Store,
        write: bool,
        route: Route,
    ) -> Result<usize, PcmError>;
    fn accumulate<P: SamplePolicy<Self>>(
        input: &[Sample<Self, P>],
        acc: &mut [Sample<Self, P>],
        gain: Option<Self::Gain>,
        store: Store,
        write: bool,
        route: Route,
    ) -> Result<usize, PcmError>;
    fn downmix_scalar<P: SamplePolicy<Self>>(
        input: &[Sample<Self, P>],
        channels: NonZeroUsize,
        output: &mut [Sample<Self, P>],
        store: Store,
        write: bool,
    ) -> Result<usize, PcmError>;
    fn simd_scale_ready(_: Self::Gain) -> bool {
        false
    }
    fn simd_add_ready(_: bool) -> bool {
        false
    }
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
    let ready = ready_op && simd_target() != "none";
    match (requested, ready) {
        (Route::Simd, true) => Ok(Route::Simd),
        (Route::Simd, false) => Err(PcmError::SimdUnavailable),
        (Route::Default | Route::Scalar, _) => Ok(Route::Scalar),
    }
}
fn two_pass<F>(mut pass: F) -> Result<usize, PcmError>
where
    F: FnMut(bool) -> Result<usize, PcmError>,
{
    pass(false)?;
    pass(true)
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
    let count = two_pass(|write| T::scale(samples, gain, store, write, form))?;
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
    accumulate(input, acc, None, store, route)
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
    accumulate(input, acc, Some(gain), store, route)
}
fn accumulate<T: Kernel, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    acc: &mut [Sample<T, P>],
    gain: Option<T::Gain>,
    store: Store,
    route: Route,
) -> Result<(usize, RouteMeta), PcmError> {
    math::policy::<T, P>()?;
    let (left, right) = (acc.len(), input.len());
    if left != right {
        return Err(PcmError::LengthMismatch { left, right });
    }
    T::prepare(gain, if gain.is_some() { 1 } else { 2 }, gain.is_some())?;
    let form = select(route, T::simd_add_ready(gain.is_some()))?;
    let count = two_pass(|write| T::accumulate(input, acc, gain, store, write, form))?;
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

macro_rules! kernel {
    ($ty:ty, $gain:ty, $working:ident, $prepare:ident, $scale:ident, $add:ident, $mix:ident
        $(, $ready:expr, $vector:path $(, $zip:path, $fused:ident)?)?) => {
        impl super::gain::sealed::Sealed for $ty {}
        impl TypedPcm for $ty {
            type Gain = $gain;
            const WORKING: Working = Working::$working;
        }
        impl Kernel for $ty {
            fn prepare(gain: Option<$gain>, fan: usize, addend: bool) -> Result<(), PcmError> {
                math::$prepare::<Self>(gain, fan, addend)
            }
            $(
                fn simd_scale_ready(gain: $gain) -> bool { ($ready)(gain) }
                $(
                    fn simd_add_ready(scaled: bool) -> bool {
                        !scaled || $fused()
                    }
                )?
            )?
            fn scale<P: SamplePolicy<Self>>(
                samples: &mut [Sample<Self, P>], gain: $gain, store: Store, write: bool, route: Route,
            ) -> Result<usize, PcmError> {
                match route {
                    $(Route::Simd => dispatch_simd!($vector, samples, gain, store, write),)?
                    _ => math::$scale(samples, gain, store, write),
                }
            }
            fn accumulate<P: SamplePolicy<Self>>(
                input: &[Sample<Self, P>], acc: &mut [Sample<Self, P>], gain: Option<$gain>,
                store: Store, write: bool, route: Route,
            ) -> Result<usize, PcmError> {
                match route {
                    $($(Route::Simd => dispatch_simd!($zip, input, acc, gain, store, write),)?)?
                    _ => math::$add(input, acc, gain, store, write),
                }
            }
            fn downmix_scalar<P: SamplePolicy<Self>>(
                input: &[Sample<Self, P>], channels: NonZeroUsize, out: &mut [Sample<Self, P>],
                store: Store, write: bool,
            ) -> Result<usize, PcmError> {
                math::$mix(input, channels, out, store, write)
            }
        }
    };
}

macro_rules! integer {
    ($ty:ty $(, $ready:expr, $vector:path)?) => {
        kernel!($ty, BinaryGain, I128, prepare_int, int_scale_pass, int_accumulate,
            int_downmix_pass $(, $ready, $vector)?);
    };
}
fn fused() -> bool {
    matches!(simd_target(), "neon" | "avx2" | "avx512")
}
fn i16_simd(gain: BinaryGain) -> bool {
    i16::try_from(gain.mantissa()).is_ok() && simd_target() != "sse2"
}
fn i32_simd(gain: BinaryGain) -> bool {
    gain.simd_mantissa() && simd_target() != "neon"
}

macro_rules! float {
    ($ty:ty, $working:ident, $scale:path, $zip:path) => {
        kernel!(
            $ty,
            $ty,
            $working,
            prepare_float,
            float_scale_pass,
            float_accumulate,
            float_downmix_pass,
            |_| true,
            $scale,
            $zip,
            fused
        );
    };
}
float!(f32, F32, simd::scale_f32, simd::zip_f32);
float!(f64, F64, simd::scale_f64, simd::zip_f64);
integer!(i16, i16_simd, simd::scale_i16);
integer!(u16, |_| true, simd::scale_u16);
integer!(i32, i32_simd, simd::scale_i32);
integer!(u32, |_| true, simd::scale_u32);
integer!(I24, i32_simd, simd::scale_i24);
integer!(U24, |_| true, simd::scale_u24);
integer!(i8);
integer!(u8);
integer!(i64);
integer!(u64);
