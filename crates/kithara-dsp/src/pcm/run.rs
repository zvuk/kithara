use std::num::NonZeroUsize;

use fearless_simd::Simd;
use kithara_sample::{I24, Sample, SamplePolicy, U24};

use crate::backend::route::{dispatch_simd, simd_native, simd_target};

use super::{
    gain::{BinaryGain, PcmError, Route, RouteMeta, Store, TypedPcm, Working},
    math, simd,
};

mod consts {
    pub(crate) const ADD_FAN: usize = 2;
}

#[doc(hidden)]
pub trait Kernel: Prep + ScalarLanes + SimdLanes {}
impl<T: Prep + ScalarLanes + SimdLanes> Kernel for T {}

#[doc(hidden)]
pub trait Prep: TypedPcm {
    fn check_gain(gain: Self::Gain) -> Result<Self::Gain, PcmError>;
    fn prepare_scale(gain: Self::Gain) -> Result<(), PcmError>;
    fn prepare_add() -> Result<(), PcmError>;
    fn prepare_scale_add(gain: Self::Gain) -> Result<(), PcmError>;
    fn prepare_downmix(channels: NonZeroUsize) -> Result<(), PcmError>;
}

#[doc(hidden)]
pub trait ScalarLanes: TypedPcm {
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
}

#[doc(hidden)]
pub trait SimdLanes: TypedPcm {
    fn simd_scale_ready(gain: Self::Gain) -> bool;
    fn simd_add_ready() -> bool;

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
    RouteMeta::new(form, working, target)
}

fn select(requested: Route, ready_op: bool) -> Result<Route, PcmError> {
    let ready = ready_op && simd_native();
    match (requested, ready) {
        (Route::Scalar, _) => Ok(Route::Scalar),
        (Route::Simd, true) => Ok(Route::Simd),
        (Route::Simd, false) => Err(PcmError::SimdUnavailable),
        (Route::Default, true) => Ok(Route::Simd),
        (Route::Default, false) => Ok(Route::Scalar),
    }
}

fn two_pass<F>(
    store: Store,
    mut pass: F,
) -> Result<usize, PcmError>
where
    F: FnMut(bool) -> Result<usize, PcmError>,
{
    if matches!(store, Store::Checked) {
        pass(false)?;
    }
    pass(true)
}

fn same_len(left: usize, right: usize) -> Result<(), PcmError> {
    if left == right {
        Ok(())
    } else {
        Err(PcmError::LengthMismatch { left, right })
    }
}

pub(crate) fn scale_kernel<T: Kernel, P: SamplePolicy<T>>(
    samples: &mut [Sample<T, P>],
    gain: T::Gain,
    store: Store,
    route: Route,
) -> Result<(usize, RouteMeta), PcmError> {
    math::policy::<T, P>()?;
    let gain = T::check_gain(gain)?;
    T::prepare_scale(gain)?;
    let form = select(route, T::simd_scale_ready(gain))?;
    let count = two_pass(store, |write| match form {
        Route::Simd => T::scale_simd(samples, gain, store, write),
        _ => T::scale_scalar(samples, gain, store, write),
    })?;
    Ok((count, meta(form, T::WORKING)))
}

pub(crate) fn add_kernel<T: Kernel, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    acc: &mut [Sample<T, P>],
    store: Store,
    route: Route,
) -> Result<(usize, RouteMeta), PcmError> {
    math::policy::<T, P>()?;
    same_len(acc.len(), input.len())?;
    T::prepare_add()?;
    let form = select(route, T::simd_add_ready())?;
    let count = two_pass(store, |write| match form {
        Route::Simd => T::add_simd(input, acc, store, write),
        _ => T::add_scalar(input, acc, store, write),
    })?;
    Ok((count, meta(form, T::WORKING)))
}

pub(crate) fn scale_add_kernel<T: Kernel, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    gain: T::Gain,
    acc: &mut [Sample<T, P>],
    store: Store,
    route: Route,
) -> Result<(usize, RouteMeta), PcmError> {
    math::policy::<T, P>()?;
    same_len(acc.len(), input.len())?;
    let gain = T::check_gain(gain)?;
    T::prepare_scale_add(gain)?;
    let form = select(route, T::simd_add_ready())?;
    let count = two_pass(store, |write| match form {
        Route::Simd => T::scale_add_simd(input, gain, acc, store, write),
        _ => T::scale_add_scalar(input, gain, acc, store, write),
    })?;
    Ok((count, meta(form, T::WORKING)))
}

pub(crate) fn downmix_kernel<T: Kernel, P: SamplePolicy<T>>(
    input: &[Sample<T, P>],
    channels: NonZeroUsize,
    output: &mut [Sample<T, P>],
    store: Store,
    route: Route,
) -> Result<(usize, RouteMeta), PcmError> {
    math::policy::<T, P>()?;
    T::prepare_downmix(channels)?;
    if matches!(route, Route::Simd) {
        return Err(PcmError::SimdUnavailable);
    }
    let count = two_pass(store, |write| {
        T::downmix_scalar(input, channels, output, store, write)
    })?;
    Ok((count, meta(Route::Scalar, T::WORKING)))
}

macro_rules! float_kernel {
    ($ty:ty, $scale:path, $add:path, $madd:path) => {
        impl Prep for $ty {
            fn check_gain(g: Self::Gain) -> Result<Self::Gain, PcmError> {
                math::float_gain::<Self>(g)
            }
            fn prepare_scale(g: Self::Gain) -> Result<(), PcmError> {
                Self::check_gain(g).map(|_| ())
            }
            fn prepare_add() -> Result<(), PcmError> {
                Ok(())
            }
            fn prepare_scale_add(g: Self::Gain) -> Result<(), PcmError> {
                Self::check_gain(g).map(|_| ())
            }
            fn prepare_downmix(c: NonZeroUsize) -> Result<(), PcmError> {
                math::float_channel_scale::<Self>(c.get()).map(|_| ())
            }
        }
        impl ScalarLanes for $ty {
            fn scale_scalar<P: SamplePolicy<Self>>(
                s: &mut [Sample<Self, P>],
                g: Self::Gain,
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                math::float_scale_pass::<Self, P>(s, g, st, w)
            }
            fn add_scalar<P: SamplePolicy<Self>>(
                i: &[Sample<Self, P>],
                a: &mut [Sample<Self, P>],
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                math::float_add_pass::<Self, P>(i, a, st, w)
            }
            fn scale_add_scalar<P: SamplePolicy<Self>>(
                i: &[Sample<Self, P>],
                g: Self::Gain,
                a: &mut [Sample<Self, P>],
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                math::float_scale_add_pass::<Self, P>(i, g, a, st, w)
            }
            fn downmix_scalar<P: SamplePolicy<Self>>(
                i: &[Sample<Self, P>],
                c: NonZeroUsize,
                o: &mut [Sample<Self, P>],
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                math::float_downmix_pass::<Self, P>(i, c, o, st, w)
            }
        }
        impl SimdLanes for $ty {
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
        impl Prep for $ty {
            fn check_gain(g: Self::Gain) -> Result<Self::Gain, PcmError> {
                Ok(g)
            }
            fn prepare_scale(g: Self::Gain) -> Result<(), PcmError> {
                math::prepare_int::<Self>(Some(g), 1, false)
            }
            fn prepare_add() -> Result<(), PcmError> {
                math::prepare_int::<Self>(None, consts::ADD_FAN, false)
            }
            fn prepare_scale_add(g: Self::Gain) -> Result<(), PcmError> {
                math::prepare_int::<Self>(Some(g), 1, true)
            }
            fn prepare_downmix(c: NonZeroUsize) -> Result<(), PcmError> {
                math::prepare_int::<Self>(None, c.get(), false)
            }
        }
        impl ScalarLanes for $ty {
            fn scale_scalar<P: SamplePolicy<Self>>(
                s: &mut [Sample<Self, P>],
                g: Self::Gain,
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                math::int_scale_pass::<Self, P>(s, g, st, w)
            }
            fn add_scalar<P: SamplePolicy<Self>>(
                i: &[Sample<Self, P>],
                a: &mut [Sample<Self, P>],
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                math::int_add_pass::<Self, P>(i, a, st, w)
            }
            fn scale_add_scalar<P: SamplePolicy<Self>>(
                i: &[Sample<Self, P>],
                g: Self::Gain,
                a: &mut [Sample<Self, P>],
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                math::int_scale_add_pass::<Self, P>(i, g, a, st, w)
            }
            fn downmix_scalar<P: SamplePolicy<Self>>(
                i: &[Sample<Self, P>],
                c: NonZeroUsize,
                o: &mut [Sample<Self, P>],
                st: Store,
                w: bool,
            ) -> Result<usize, PcmError> {
                math::int_downmix_pass::<Self, P>(i, c, o, st, w)
            }
        }
        impl SimdLanes for $ty {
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

fn no_int_simd(_: BinaryGain) -> bool { false }
fn i16_simd(gain: BinaryGain) -> bool { gain.simd_mantissa() }
fn any_int_simd(_: BinaryGain) -> bool { true }

fn scale_none_simd<S: Simd, T: Kernel, P: SamplePolicy<T>>(
    _: S,
    _: &mut [Sample<T, P>],
    _: BinaryGain,
    _: Store,
    _: bool,
) -> Result<usize, PcmError> {
    Err(PcmError::SimdUnavailable)
}

float_kernel!(f32, simd::scale_f32, simd::add_f32, simd::scale_add_f32);
float_kernel!(f64, simd::scale_f64, simd::add_f64, simd::scale_add_f64);
int_kernel!(i16, i16_simd, simd::scale_i16);
int_kernel!(u16, i16_simd, simd::scale_u16);
int_kernel!(i32, i16_simd, simd::scale_i32);
int_kernel!(u32, any_int_simd, simd::scale_u32);
int_kernel!(I24, i16_simd, simd::scale_i24);
int_kernel!(U24, any_int_simd, simd::scale_u24);
int_kernel!(i8, no_int_simd, scale_none_simd);
int_kernel!(u8, no_int_simd, scale_none_simd);
int_kernel!(i64, no_int_simd, scale_none_simd);
int_kernel!(u64, no_int_simd, scale_none_simd);
