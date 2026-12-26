use std::ops::{Add, Mul, Sub};

use fearless_simd::prelude::*;
use kithara_sample::{I24, Sample, SamplePolicy, U24};

use super::{BinaryGain, PcmError, Store, math};

macro_rules! float_lanes {
    ($scale:ident, $zip:ident, $ty:ty, $vec:ident) => {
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
                let base = block.saturating_mul(S::$vec::LEN);
                let result = values.mul(gain);
                math::apply(slots, result.as_slice().iter(), base, write, |&v, _| {
                    math::finish_float(v, store)
                })?;
            }
            Ok(samples.len())
        }
        pub(super) fn $zip<S: Simd, P: SamplePolicy<$ty>>(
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
                let base = block.saturating_mul(S::$vec::LEN);
                math::apply(dst, values.as_slice().iter(), base, write, |&v, _| {
                    math::finish_float(v, store)
                })?;
            }
            Ok(acc.len())
        }
    };
}

float_lanes!(scale_f32, zip_f32, f32, f32s);
float_lanes!(scale_f64, zip_f64, f64, f64s);

macro_rules! integer_scale {
    ($name:ident, $ty:ty, $vec:ident, $prepare:ident, $product:ident) => {
        pub(crate) fn $name<S: Simd, P: SamplePolicy<$ty>>(
            simd: S,
            samples: &mut [Sample<$ty, P>],
            gain: BinaryGain,
            store: Store,
            write: bool,
        ) -> Result<usize, PcmError> {
            let coefficient = gain.mantissa();
            for (block, slots) in samples.chunks_mut(S::$vec::LEN).enumerate() {
                let values = S::$vec::from_fn(simd, |lane| slots.get(lane).map_or(0, |s| s.get()));
                let lanes = $prepare::<S>(simd, values, coefficient);
                let products = lanes
                    .iter()
                    .flat_map(|v| v.as_slice())
                    .map(|&v| $product(v, coefficient));
                let base = block.saturating_mul(S::$vec::LEN);
                math::apply(slots, products, base, write, |product, _| {
                    math::finish_int(math::round_shift(product, gain.fractional_bits())?, store)
                })?;
            }
            Ok(samples.len())
        }
    };
}

fn multiply_i16<S: Simd>(simd: S, values: S::i16s, gain: i64) -> [S::i64s; 4] {
    let gain = S::i64s::splat(simd, gain);
    let (lo, hi) = values.widen();
    let gain = gain.narrow(gain);
    let (a, b) = lo.mul(gain).widen();
    let (c, d) = hi.mul(gain).widen();
    [a, b, c, d]
}

fn multiply_i32<S: Simd>(simd: S, values: S::i32s, gain: i64) -> [S::i64s; 2] {
    let gain = S::i64s::splat(simd, gain);
    let (lo, hi) = values.widen();
    [lo.mul(gain), hi.mul(gain)]
}

fn rebias_u32<S: Simd>(simd: S, values: S::u32s, bias: i64) -> [S::i64s; 2] {
    let (lo, hi) = values.widen();
    let bias = S::i64s::splat(simd, bias);
    [
        lo.bitcast::<S::i64s>().sub(bias),
        hi.bitcast::<S::i64s>().sub(bias),
    ]
}

fn centered_u16<S: Simd>(simd: S, values: S::u16s, _: i64) -> [S::i64s; 4] {
    let (lo, hi) = values.widen();
    let [a, b] = rebias_u32::<S>(simd, lo, 32_768);
    let [c, d] = rebias_u32::<S>(simd, hi, 32_768);
    [a, b, c, d]
}

fn centered_u32<S: Simd>(simd: S, values: S::u32s, _: i64) -> [S::i64s; 2] {
    rebias_u32::<S>(simd, values, 2_147_483_648)
}

fn centered_u24<S: Simd>(simd: S, values: S::u32s, _: i64) -> [S::i64s; 2] {
    rebias_u32::<S>(simd, values, 8_388_608)
}

fn widen(product: i64, _: i64) -> i128 {
    i128::from(product)
}

fn multiply(value: i64, gain: i64) -> i128 {
    i128::from(value).wrapping_mul(i128::from(gain))
}

integer_scale!(scale_i16, i16, i16s, multiply_i16, widen);
integer_scale!(scale_i32, i32, i32s, multiply_i32, widen);
integer_scale!(scale_i24, I24, i32s, multiply_i32, widen);
integer_scale!(scale_u16, u16, u16s, centered_u16, multiply);
integer_scale!(scale_u32, u32, u32s, centered_u32, multiply);
integer_scale!(scale_u24, U24, u32s, centered_u24, multiply);
