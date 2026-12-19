use std::ops::{Add, Mul, Sub};

use fearless_simd::prelude::*;
use kithara_sample::{FloatSample, I24, IntSample, Sample, SampleError, SamplePolicy, U24};

use super::{BinaryGain, PcmError, Store, math};

fn at(index: usize, source: SampleError) -> PcmError {
    PcmError::Sample { index, source }
}

fn store_float<T: FloatSample, P: SamplePolicy<T>>(
    output: &mut [Sample<T, P>],
    values: &[T],
    base: usize,
    store: Store,
    write: bool,
) -> Result<(), PcmError> {
    for (lane, (slot, &value)) in output.iter_mut().zip(values).enumerate() {
        let next =
            math::finish_float(value, store).map_err(|e| at(base.saturating_add(lane), e))?;
        if write {
            *slot = next;
        }
    }
    Ok(())
}

macro_rules! float_lanes {
    ($scale:ident, $add:ident, $madd:ident, $zip:ident, $ty:ty, $vec:ident) => {
        pub(crate) fn $scale<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            samples: &mut [Sample<$ty, P>],
            gain: $ty,
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            let gain = S::$vec::splat(simd, gain);
            for (block, slots) in samples.chunks_mut(S::$vec::LEN).enumerate() {
                let values =
                    S::$vec::from_fn(simd, |lane| slots.get(lane).map_or(0.0, |s| s.get()));
                store_float(
                    slots,
                    values.mul(gain).as_slice(),
                    block.saturating_mul(S::$vec::LEN),
                    store,
                    write,
                )?;
            }
            Ok(samples.len())
        }

        fn $zip<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            input: &[Sample<$ty, P>],
            acc: &mut [Sample<$ty, P>],
            gain: Option<$ty>,
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            let gain = gain.map(|g| S::$vec::splat(simd, g));
            for (block, (src, dst)) in input
                .chunks(S::$vec::LEN)
                .zip(acc.chunks_mut(S::$vec::LEN))
                .enumerate()
            {
                let x = S::$vec::from_fn(simd, |lane| src.get(lane).map_or(0.0, |s| s.get()));
                let a = S::$vec::from_fn(simd, |lane| dst.get(lane).map_or(0.0, |s| s.get()));
                let values = match gain {
                    Some(g) => x.mul_add_precise(g, a),
                    None => a.add(x),
                };
                store_float(
                    dst,
                    values.as_slice(),
                    block.saturating_mul(S::$vec::LEN),
                    store,
                    write,
                )?;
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

float_lanes!(scale_f32, add_f32, scale_add_f32, zip_f32, f32, f32s);
float_lanes!(scale_f64, add_f64, scale_add_f64, zip_f64, f64, f64s);

fn store_int<T: IntSample, P: SamplePolicy<T>>(
    output: &mut [Sample<T, P>],
    values: impl Iterator<Item = i128>,
    base: usize,
    gain: BinaryGain,
    store: Store,
    write: bool,
) -> Result<(), PcmError> {
    for (lane, (slot, product)) in output.iter_mut().zip(values).enumerate() {
        let next = math::round_shift(product, gain.fractional_bits())
            .and_then(|code| math::finish_int(code, store))
            .map_err(|e| at(base.saturating_add(lane), e))?;
        if write {
            *slot = next;
        }
    }
    Ok(())
}

fn mul_widen<S: Simd>(values: S::i32s, gain: S::i64s) -> (S::i64s, S::i64s) {
    let (lo, hi) = values.widen();
    (lo.mul(gain), hi.mul(gain))
}

macro_rules! signed_scale {
    ($name:ident, $ty:ty, $vec:ident, $multiply:ident) => {
        pub(crate) fn $name<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            samples: &mut [Sample<$ty, P>],
            gain: BinaryGain,
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            // Preparation bounds the mantissa. Each product fits its widened lane.
            let coefficient = S::i64s::splat(simd, gain.mantissa());
            for (block, slots) in samples.chunks_mut(S::$vec::LEN).enumerate() {
                let values = S::$vec::from_fn(simd, |lane| slots.get(lane).map_or(0, |s| s.get()));
                let products = $multiply::<S>(values, coefficient);
                store_int(
                    slots,
                    products
                        .iter()
                        .flat_map(|v| v.as_slice())
                        .copied()
                        .map(i128::from),
                    block.saturating_mul(S::$vec::LEN),
                    gain,
                    store,
                    write,
                )?;
            }
            Ok(samples.len())
        }
    };
}

fn multiply_i16<S: Simd>(values: S::i16s, gain: S::i64s) -> [S::i64s; 4] {
    let (lo, hi) = values.widen();
    // Both factors fit `i16`. Products fit `i32`, including `MIN * MIN`.
    let gain = gain.narrow(gain);
    let (a, b) = lo.mul(gain).widen();
    let (c, d) = hi.mul(gain).widen();
    [a, b, c, d]
}

fn multiply_i32<S: Simd>(values: S::i32s, gain: S::i64s) -> [S::i64s; 2] {
    let (lo, hi) = mul_widen::<S>(values, gain);
    [lo, hi]
}

signed_scale!(scale_i16, i16, i16s, multiply_i16);
signed_scale!(scale_i32, i32, i32s, multiply_i32);
signed_scale!(scale_i24, I24, i32s, multiply_i32);

fn rebias_u32<S: Simd>(simd: S, values: S::u32s, bias: i64) -> [S::i64s; 2] {
    let (lo, hi) = values.widen();
    let bias = S::i64s::splat(simd, bias);
    [
        lo.bitcast::<S::i64s>().sub(bias),
        hi.bitcast::<S::i64s>().sub(bias),
    ]
}

fn centered_u16<S: Simd>(simd: S, values: S::u16s) -> [S::i64s; 4] {
    let (lo, hi) = values.widen();
    let [a, b] = rebias_u32::<S>(simd, lo, 32_768);
    let [c, d] = rebias_u32::<S>(simd, hi, 32_768);
    [a, b, c, d]
}

fn centered_u32<S: Simd>(simd: S, values: S::u32s) -> [S::i64s; 2] {
    rebias_u32::<S>(simd, values, 2_147_483_648)
}

fn centered_u24<S: Simd>(simd: S, values: S::u32s) -> [S::i64s; 2] {
    rebias_u32::<S>(simd, values, 8_388_608)
}

macro_rules! unsigned_scale {
    ($name:ident, $ty:ty, $vec:ident, $center:ident) => {
        pub(crate) fn $name<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            samples: &mut [Sample<$ty, P>],
            gain: BinaryGain,
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            for (block, slots) in samples.chunks_mut(S::$vec::LEN).enumerate() {
                let values = S::$vec::from_fn(simd, |lane| slots.get(lane).map_or(0, |s| s.get()));
                let centered = $center::<S>(simd, values);
                // Rebias in native SIMD; retain the full product in `i128` before rounding.
                let products = centered
                    .iter()
                    .flat_map(|v| v.as_slice())
                    .map(|&v| i128::from(v).mul(i128::from(gain.mantissa())));
                store_int(
                    slots,
                    products,
                    block.saturating_mul(S::$vec::LEN),
                    gain,
                    store,
                    write,
                )?;
            }
            Ok(samples.len())
        }
    };
}

unsigned_scale!(scale_u16, u16, u16s, centered_u16);
unsigned_scale!(scale_u32, u32, u32s, centered_u32);
unsigned_scale!(scale_u24, U24, u32s, centered_u24);
