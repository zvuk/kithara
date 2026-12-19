use fearless_simd::prelude::*;

pub(in crate::backend) fn interleave_pair_scalar<E: Copy>(
    left: &[E],
    right: &[E],
    output: &mut [E],
) -> usize {
    let frames = left.len().min(right.len()).min(output.len() / 2);
    for ((pair, left), right) in output
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(left)
        .zip(right)
        .take(frames)
    {
        *pair = [*left, *right];
    }
    frames
}

pub(in crate::backend) fn deinterleave_pair_scalar<E: Copy>(
    input: &[E],
    left: &mut [E],
    right: &mut [E],
) -> usize {
    let frames = (input.len() / 2).min(left.len()).min(right.len());
    for (([a, b], left), right) in input
        .as_chunks::<2>()
        .0
        .iter()
        .zip(left)
        .zip(right)
        .take(frames)
    {
        *left = *a;
        *right = *b;
    }
    frames
}

macro_rules! lane_pair {
    ($interleave:ident, $deinterleave:ident, $ty:ty, $vec:ident) => {
        #[inline(always)]
        pub(in crate::backend) fn $interleave<S: Simd>(
            simd: S,
            left: &[$ty],
            right: &[$ty],
            output: &mut [$ty],
        ) -> usize {
            let frames = left.len().min(right.len()).min(output.len() / 2);
            let (Some(left), Some(right), Some(pairs)) = (
                left.get(..frames),
                right.get(..frames),
                output.as_chunks_mut::<2>().0.get_mut(..frames),
            ) else {
                return 0;
            };
            let lanes = S::$vec::LEN;
            let mut lefts = left.chunks_exact(lanes);
            let mut rights = right.chunks_exact(lanes);
            let mut outputs = pairs.chunks_exact_mut(lanes);
            for ((l, r), out) in (&mut lefts).zip(&mut rights).zip(&mut outputs) {
                let (lo, hi) =
                    S::$vec::from_slice(simd, l).interleave(S::$vec::from_slice(simd, r));
                let (out_lo, out_hi) = out.as_flattened_mut().split_at_mut(lanes);
                lo.store_slice(out_lo);
                hi.store_slice(out_hi);
            }
            interleave_pair_scalar(
                lefts.remainder(),
                rights.remainder(),
                outputs.into_remainder().as_flattened_mut(),
            );
            frames
        }

        #[inline(always)]
        pub(in crate::backend) fn $deinterleave<S: Simd>(
            simd: S,
            input: &[$ty],
            left: &mut [$ty],
            right: &mut [$ty],
        ) -> usize {
            let frames = (input.len() / 2).min(left.len()).min(right.len());
            let (Some(pairs), Some(left), Some(right)) = (
                input.as_chunks::<2>().0.get(..frames),
                left.get_mut(..frames),
                right.get_mut(..frames),
            ) else {
                return 0;
            };
            let lanes = S::$vec::LEN;
            let mut inputs = pairs.chunks_exact(lanes);
            let mut lefts = left.chunks_exact_mut(lanes);
            let mut rights = right.chunks_exact_mut(lanes);
            for ((block, l), r) in (&mut inputs).zip(&mut lefts).zip(&mut rights) {
                let (lo, hi) = block.as_flattened().split_at(lanes);
                let (even, odd) =
                    S::$vec::from_slice(simd, lo).deinterleave(S::$vec::from_slice(simd, hi));
                even.store_slice(l);
                odd.store_slice(r);
            }
            deinterleave_pair_scalar(
                inputs.remainder().as_flattened(),
                lefts.into_remainder(),
                rights.into_remainder(),
            );
            frames
        }
    };
}

lane_pair!(interleave_i8, deinterleave_i8, i8, i8s);
lane_pair!(interleave_u8, deinterleave_u8, u8, u8s);
lane_pair!(interleave_i16, deinterleave_i16, i16, i16s);
lane_pair!(interleave_u16, deinterleave_u16, u16, u16s);
lane_pair!(interleave_i32, deinterleave_i32, i32, i32s);
lane_pair!(interleave_u32, deinterleave_u32, u32, u32s);
lane_pair!(interleave_i64, deinterleave_i64, i64, i64s);
lane_pair!(interleave_u64, deinterleave_u64, u64, u64s);
lane_pair!(interleave_f32, deinterleave_f32, f32, f32s);
lane_pair!(interleave_f64, deinterleave_f64, f64, f64s);
