use std::ops::{Add, Mul, Sub};

use fearless_simd::prelude::*;
use kithara_sample::{
    FloatSample, I24, IntSample, RawLayoutRepr, Sample, SampleError, SamplePolicy, SampleRepr,
    SampleSlice, SliceError, U24,
};

use super::{
    gain::{BinaryGain, PcmError, Store},
    math,
};

mod consts {
    pub(crate) const U16_BIAS: i64 = 32_768;
    pub(crate) const U24_BIAS: i64 = 8_388_608;
    pub(crate) const U32_BIAS: i64 = 2_147_483_648;
}

#[derive(Clone, Copy)]
struct ScaleOut {
    gain: BinaryGain,
    store: Store,
    write: bool,
    wide: bool,
}

fn at(index: usize, source: SampleError) -> PcmError {
    PcmError::Sample { index, source }
}

fn raw_view<'a, T: RawLayoutRepr, P: SamplePolicy<T>>(
    samples: &'a [Sample<T, P>],
) -> Result<&'a [T::Raw], PcmError> {
    SampleSlice::try_from_samples(samples)
        .map(SampleSlice::as_raw)
        .map_err(|err| match err {
            SliceError::InvalidPolicy { source } => PcmError::Policy(source),
            SliceError::InvalidElement { index, source } => PcmError::Sample { index, source },
            SliceError::LengthMismatch { dst, src } => PcmError::LengthMismatch {
                left: dst,
                right: src,
            },
        })
}

fn put<T: SampleRepr, P: SamplePolicy<T>>(
    samples: &mut [Sample<T, P>],
    index: usize,
    next: Sample<T, P>,
    write: bool,
) {
    if write {
        if let Some(slot) = samples.get_mut(index) {
            *slot = next;
        }
    }
}

fn tail_start(len: usize, lanes: usize) -> usize {
    len.wrapping_sub(len.wrapping_rem(lanes.max(1)))
}

fn commit_float<T: FloatSample, P: SamplePolicy<T>>(
    samples: &mut [Sample<T, P>],
    start: usize,
    lanes: &[T],
    store: Store,
    write: bool,
) -> Result<(), PcmError> {
    for (offset, lane) in lanes.iter().enumerate() {
        let index = start.saturating_add(offset);
        let next = math::finish_float::<T, P>(*lane, store).map_err(|e| at(index, e))?;
        put(samples, index, next, write);
    }
    Ok(())
}

macro_rules! float_scale {
    ($name:ident, $ty:ty, $vec:ident) => {
        pub(crate) fn $name<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            samples: &mut [Sample<$ty, P>],
            gain: $ty,
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            let raw = raw_view::<$ty, P>(samples)?;
            let lanes = S::$vec::LEN;
            let splat = S::$vec::splat(simd, gain);
            let mut index = 0;
            for chunk in raw.chunks_exact(lanes) {
                let values = S::$vec::from_slice(simd, chunk).mul(splat);
                commit_float(samples, index, values.as_slice(), store, write)?;
                index = index.saturating_add(lanes);
            }
            if let Some(tail) = samples.get_mut(tail_start(raw.len(), lanes)..) {
                math::float_scale_pass::<$ty, P>(tail, gain, store, write)?;
            }
            Ok(samples.len())
        }
    };
}

macro_rules! float_zip {
    ($add:ident, $madd:ident, $zip:ident, $ty:ty, $vec:ident) => {
        fn $zip<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            input: &[Sample<$ty, P>],
            acc: &mut [Sample<$ty, P>],
            gain: Option<$ty>,
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            let src = raw_view::<$ty, P>(input)?;
            let dst = raw_view::<$ty, P>(acc)?;
            let lanes = S::$vec::LEN;
            let splat = gain.map(|g| S::$vec::splat(simd, g));
            let n = src.len().min(dst.len());
            let mut index = 0;
            for (x, a) in src.chunks_exact(lanes).zip(dst.chunks_exact(lanes)) {
                let xv = S::$vec::from_slice(simd, x);
                let av = S::$vec::from_slice(simd, a);
                let values = match splat {
                    Some(g) => xv.mul_add_precise(g, av),
                    None => av.add(xv),
                };
                commit_float(acc, index, values.as_slice(), store, write)?;
                index = index.saturating_add(lanes);
            }
            let done = tail_start(n, lanes);
            match gain {
                Some(g) => {
                    if let (Some(s), Some(a)) = (input.get(done..), acc.get_mut(done..)) {
                        math::float_scale_add_pass::<$ty, P>(s, g, a, store, write)?;
                    }
                }
                None => {
                    if let (Some(s), Some(a)) = (input.get(done..), acc.get_mut(done..)) {
                        math::float_add_pass::<$ty, P>(s, a, store, write)?;
                    }
                }
            }
            Ok(acc.len())
        }
        pub(crate) fn $add<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            input: &[Sample<$ty, P>],
            acc: &mut [Sample<$ty, P>],
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            $zip(simd, input, acc, None, store, write)
        }
        pub(crate) fn $madd<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            input: &[Sample<$ty, P>],
            gain: $ty,
            acc: &mut [Sample<$ty, P>],
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            $zip(simd, input, acc, Some(gain), store, write)
        }
    };
}

float_scale!(scale_f32, f32, f32s);
float_scale!(scale_f64, f64, f64s);
float_zip!(add_f32, scale_add_f32, zip_f32, f32, f32s);
float_zip!(add_f64, scale_add_f64, zip_f64, f64, f64s);

fn commit_i64<T: IntSample + RawLayoutRepr, P: SamplePolicy<T>>(
    samples: &mut [Sample<T, P>],
    start: usize,
    lanes: &[i64],
    out: ScaleOut,
) -> Result<usize, PcmError> {
    for (offset, value) in lanes.iter().enumerate() {
        let index = start.saturating_add(offset);
        let product = if out.wide {
            i128::from(*value)
                .checked_mul(i128::from(out.gain.mantissa()))
                .ok_or(at(index, SampleError::ArithmeticOverflow))?
        } else {
            i128::from(*value)
        };
        let rounded =
            math::round_shift(product, out.gain.fractional_bits()).map_err(|e| at(index, e))?;
        let next = math::finish_int::<T, P>(rounded, out.store).map_err(|e| at(index, e))?;
        put(samples, index, next, out.write);
    }
    Ok(lanes.len())
}

fn mul_i32s<S: Simd>(values: S::i32s, splat: S::i64s) -> (S::i64s, S::i64s) {
    let (lo, hi) = values.widen();
    (lo.mul(splat), hi.mul(splat))
}

fn commit_pair<S: Simd, T: IntSample + RawLayoutRepr, P: SamplePolicy<T>>(
    samples: &mut [Sample<T, P>],
    start: usize,
    pair: (S::i64s, S::i64s),
    out: ScaleOut,
) -> Result<usize, PcmError> {
    let n = commit_i64::<T, P>(samples, start, pair.0.as_slice(), out)?;
    let m = commit_i64::<T, P>(samples, start.saturating_add(n), pair.1.as_slice(), out)?;
    Ok(n.saturating_add(m))
}

fn simd_mantissa(gain: BinaryGain) -> Result<i64, PcmError> {
    i32::try_from(gain.mantissa())
        .map(i64::from)
        .map_err(|_| PcmError::InvalidGain)
}

fn scale_i32_slice<S: Simd, T: IntSample + RawLayoutRepr, P: SamplePolicy<T>>(
    simd: S,
    samples: &mut [Sample<T, P>],
    raw: &[i32],
    out: ScaleOut,
) -> Result<usize, PcmError> {
    let lanes = S::i32s::LEN;
    let splat = S::i64s::splat(simd, simd_mantissa(out.gain)?);
    let mut index = 0;
    for chunk in raw.chunks_exact(lanes) {
        commit_pair::<S, T, P>(
            samples,
            index,
            mul_i32s::<S>(S::i32s::from_slice(simd, chunk), splat),
            out,
        )?;
        index = index.saturating_add(lanes);
    }
    if let Some(tail) = samples.get_mut(tail_start(raw.len(), lanes)..) {
        math::int_scale_pass::<T, P>(tail, out.gain, out.store, out.write)?;
    }
    Ok(samples.len())
}

pub(crate) fn scale_i16<S: Simd, P: SamplePolicy<i16>>(
    simd: S,
    samples: &mut [Sample<i16, P>],
    gain: BinaryGain,
    store: Store,
    write: bool,
) -> Result<usize, PcmError> {
    let raw = raw_view::<i16, P>(samples)?;
    let lanes = S::i16s::LEN;
    let splat = S::i64s::splat(simd, simd_mantissa(gain)?);
    let out = ScaleOut {
        gain,
        store,
        write,
        wide: false,
    };
    let mut index = 0;
    for chunk in raw.chunks_exact(lanes) {
        let (lo, hi) = S::i16s::from_slice(simd, chunk).widen();
        let n = commit_pair::<S, i16, P>(samples, index, mul_i32s::<S>(lo, splat), out)?;
        commit_pair::<S, i16, P>(samples, index.saturating_add(n), mul_i32s::<S>(hi, splat), out)?;
        index = index.saturating_add(lanes);
    }
    if let Some(tail) = samples.get_mut(tail_start(raw.len(), lanes)..) {
        math::int_scale_pass::<i16, P>(tail, gain, store, write)?;
    }
    Ok(samples.len())
}

fn rebias_u32s<S: Simd>(simd: S, values: S::u32s, bias_raw: i64) -> (S::i64s, S::i64s) {
    let (lo, hi) = values.widen();
    let bias = S::i64s::splat(simd, bias_raw);
    (
        lo.bitcast::<S::i64s>().sub(bias),
        hi.bitcast::<S::i64s>().sub(bias),
    )
}

pub(crate) fn scale_u16<S: Simd, P: SamplePolicy<u16>>(
    simd: S,
    samples: &mut [Sample<u16, P>],
    gain: BinaryGain,
    store: Store,
    write: bool,
) -> Result<usize, PcmError> {
    let raw = raw_view::<u16, P>(samples)?;
    let lanes = S::u16s::LEN;
    let splat = S::i64s::splat(simd, simd_mantissa(gain)?);
    let out = ScaleOut {
        gain,
        store,
        write,
        wide: false,
    };
    let mut index = 0;
    for chunk in raw.chunks_exact(lanes) {
        let (lo, hi) = S::u16s::from_slice(simd, chunk).widen();
        let (a, b) = rebias_u32s::<S>(simd, lo, consts::U16_BIAS);
        let n = commit_pair::<S, u16, P>(samples, index, (a.mul(splat), b.mul(splat)), out)?;
        let (c, d) = rebias_u32s::<S>(simd, hi, consts::U16_BIAS);
        commit_pair::<S, u16, P>(
            samples,
            index.saturating_add(n),
            (c.mul(splat), d.mul(splat)),
            out,
        )?;
        index = index.saturating_add(lanes);
    }
    if let Some(tail) = samples.get_mut(tail_start(raw.len(), lanes)..) {
        math::int_scale_pass::<u16, P>(tail, gain, store, write)?;
    }
    Ok(samples.len())
}

macro_rules! i32_scale {
    ($name:ident, $ty:ty) => {
        pub(crate) fn $name<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            samples: &mut [Sample<$ty, P>],
            gain: BinaryGain,
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            scale_i32_slice(
                simd,
                samples,
                raw_view::<$ty, P>(samples)?,
                ScaleOut {
                    gain,
                    store,
                    write,
                    wide: false,
                },
            )
        }
    };
}

i32_scale!(scale_i32, i32);
i32_scale!(scale_i24, I24);

fn scale_u32_slice<S: Simd, T: IntSample + RawLayoutRepr, P: SamplePolicy<T>>(
    simd: S,
    samples: &mut [Sample<T, P>],
    raw: &[u32],
    out: ScaleOut,
    bias_raw: i64,
) -> Result<usize, PcmError> {
    let lanes = S::u32s::LEN;
    let mut index = 0;
    for chunk in raw.chunks_exact(lanes) {
        let (lo_u, hi_u) = S::u32s::from_slice(simd, chunk).widen();
        let bias = S::i64s::splat(simd, bias_raw);
        let lo = lo_u.bitcast::<S::i64s>().sub(bias);
        let hi = hi_u.bitcast::<S::i64s>().sub(bias);
        commit_pair::<S, T, P>(samples, index, (lo, hi), out)?;
        index = index.saturating_add(lanes);
    }
    if let Some(tail) = samples.get_mut(tail_start(raw.len(), lanes)..) {
        math::int_scale_pass::<T, P>(tail, out.gain, out.store, out.write)?;
    }
    Ok(samples.len())
}

macro_rules! u32_scale {
    ($name:ident, $ty:ty, $bias:expr) => {
        pub(crate) fn $name<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            samples: &mut [Sample<$ty, P>],
            gain: BinaryGain,
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            scale_u32_slice(
                simd,
                samples,
                raw_view::<$ty, P>(samples)?,
                ScaleOut {
                    gain,
                    store,
                    write,
                    wide: true,
                },
                $bias,
            )
        }
    };
}

u32_scale!(scale_u32, u32, consts::U32_BIAS);
u32_scale!(scale_u24, U24, consts::U24_BIAS);
