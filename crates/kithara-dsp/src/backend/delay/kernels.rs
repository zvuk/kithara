use std::ops::Sub;

use fearless_simd::{f32x16, prelude::*};
use num_traits::ToPrimitive;

#[inline(always)]
pub(crate) fn diffuse_kernel<S: Simd>(
    simd: S,
    samples: &mut [f32],
    history: &[f32],
    gain: f32,
    writes: &mut [f32],
) -> usize {
    let len = samples.len().min(history.len()).min(writes.len());
    let (Some(samples), Some(history), Some(writes)) = (
        samples.get_mut(..len),
        history.get(..len),
        writes.get_mut(..len),
    ) else {
        return 0;
    };
    let gains = f32x16::splat(simd, gain);
    let lanes = f32x16::<S>::LEN;
    let mut inputs = samples.chunks_exact_mut(lanes);
    let mut delayed = history.chunks_exact(lanes);
    let mut outputs = writes.chunks_exact_mut(lanes);
    for ((input, history), output) in (&mut inputs).zip(&mut delayed).zip(&mut outputs) {
        let x = f32x16::from_slice(simd, input);
        let d = f32x16::from_slice(simd, history);
        d.mul_add_precise(gains, x).store_slice(output);
        d.sub(x).store_slice(input);
    }
    diffuse_scalar(
        inputs.into_remainder(),
        delayed.remainder(),
        gain,
        outputs.into_remainder(),
    );
    len
}

#[inline(always)]
pub(crate) fn blend_kernel<S: Simd>(
    simd: S,
    newer: &[f32],
    older: &[f32],
    fraction: f32,
    output: &mut [f32],
) -> usize {
    let len = output.len().min(newer.len()).min(older.len());
    let (Some(newer), Some(older), Some(output)) =
        (newer.get(..len), older.get(..len), output.get_mut(..len))
    else {
        return 0;
    };
    let fractions = f32x16::splat(simd, fraction);
    let lanes = f32x16::<S>::LEN;
    let mut newer = newer.chunks_exact(lanes);
    let mut older = older.chunks_exact(lanes);
    let mut outputs = output.chunks_exact_mut(lanes);
    for ((newer, older), output) in (&mut newer).zip(&mut older).zip(&mut outputs) {
        let a = f32x16::from_slice(simd, newer);
        let b = f32x16::from_slice(simd, older);
        fractions.mul_add_precise(b.sub(a), a).store_slice(output);
    }
    blend_scalar(
        newer.remainder(),
        older.remainder(),
        fraction,
        outputs.into_remainder(),
    );
    len
}

/// Scalar form of [`diffuse_kernel`] and its tail: `w = d·g + x`, `y = d - x`.
pub(crate) fn diffuse_scalar(
    samples: &mut [f32],
    history: &[f32],
    gain: f32,
    writes: &mut [f32],
) -> usize {
    let len = samples.len().min(history.len()).min(writes.len());
    for ((x, d), w) in samples.iter_mut().zip(history).zip(writes) {
        *w = d.mul_add(gain, *x);
        *x = *d - *x;
    }
    len
}

/// Scalar form of [`blend_kernel`] and its tail: `y = f·(o - n) + n`.
pub(crate) fn blend_scalar(
    newer: &[f32],
    older: &[f32],
    fraction: f32,
    output: &mut [f32],
) -> usize {
    let len = output.len().min(newer.len()).min(older.len());
    for ((n, o), y) in newer.iter().zip(older).zip(output) {
        *y = fraction.mul_add(o - n, *n);
    }
    len
}

fn sample_pair(plane: &[f32], capacity: usize, write_pos: usize, delay: f64) -> (f32, f32, f32) {
    if capacity == 0 || !delay.is_finite() || delay < 0.0 {
        return (0.0, 0.0, 0.0);
    }
    let whole_f = delay.floor();
    let whole = whole_f.to_usize().unwrap_or(0);
    let fraction = (delay - whole_f).to_f32().unwrap_or(0.0);
    let step = if whole <= capacity {
        whole
    } else {
        whole.checked_rem(capacity).unwrap_or(0)
    };
    let newer_idx = if step <= write_pos {
        write_pos.wrapping_sub(step)
    } else {
        write_pos.wrapping_add(capacity).wrapping_sub(step)
    };
    let older_idx = if fraction == 0.0 {
        newer_idx
    } else if newer_idx == 0 {
        capacity.wrapping_sub(1)
    } else {
        newer_idx.wrapping_sub(1)
    };
    let newer = plane.get(newer_idx).copied().unwrap_or(0.0);
    let older = plane.get(older_idx).copied().unwrap_or(0.0);
    (newer, older, fraction)
}

const fn advance_cursor(write_pos: usize, capacity: usize) -> usize {
    let next = write_pos.wrapping_add(1);
    if next >= capacity { 0 } else { next }
}

pub(super) fn read_modulated_scalar_at(
    plane: &[f32],
    capacity: usize,
    mut write_pos: usize,
    delays: &[f64],
    output: &mut [f32],
) {
    for (out, &delay) in output.iter_mut().zip(delays) {
        let (newer, older, fraction) = sample_pair(plane, capacity, write_pos, delay);
        *out = fraction.mul_add(older - newer, newer);
        write_pos = advance_cursor(write_pos, capacity);
    }
}

#[inline(always)]
pub(crate) fn read_modulated_kernel<S: Simd>(
    simd: S,
    plane: &[f32],
    cursor: usize,
    delays: &[f64],
    output: &mut [f32],
) -> usize {
    let capacity = plane.len();
    let len = delays.len().min(output.len());
    let (Some(delays), Some(output)) = (delays.get(..len), output.get_mut(..len)) else {
        return 0;
    };
    if capacity == 0 {
        return 0;
    }
    let mut write_pos = cursor.checked_rem(capacity).unwrap_or(0);
    let lanes = f32x16::<S>::LEN;
    let mut delay_chunks = delays.chunks_exact(lanes);
    let mut out_chunks = output.chunks_exact_mut(lanes);
    let mut newer_buf = [0.0_f32; 16];
    let mut older_buf = [0.0_f32; 16];
    let mut frac_buf = [0.0_f32; 16];
    for (delay_chunk, out_chunk) in (&mut delay_chunks).zip(&mut out_chunks) {
        for (((n_slot, o_slot), f_slot), &delay) in newer_buf
            .iter_mut()
            .zip(&mut older_buf)
            .zip(&mut frac_buf)
            .zip(delay_chunk)
        {
            let (newer, older, fraction) = sample_pair(plane, capacity, write_pos, delay);
            *n_slot = newer;
            *o_slot = older;
            *f_slot = fraction;
            write_pos = advance_cursor(write_pos, capacity);
        }
        let n = f32x16::from_slice(simd, &newer_buf);
        let o = f32x16::from_slice(simd, &older_buf);
        let f = f32x16::from_slice(simd, &frac_buf);
        f.mul_add_precise(o.sub(n), n).store_slice(out_chunk);
    }
    read_modulated_scalar_at(
        plane,
        capacity,
        write_pos,
        delay_chunks.remainder(),
        out_chunks.into_remainder(),
    );
    len
}

/// Scalar form of [`read_modulated_kernel`]: per-frame circular read and `f·(o - n) + n`.
pub(crate) fn read_modulated_scalar(
    plane: &[f32],
    cursor: usize,
    delays: &[f64],
    output: &mut [f32],
) -> usize {
    let capacity = plane.len();
    let len = delays.len().min(output.len());
    let (Some(delays), Some(output)) = (delays.get(..len), output.get_mut(..len)) else {
        return 0;
    };
    if capacity == 0 {
        return 0;
    }
    let write_pos = cursor.checked_rem(capacity).unwrap_or(0);
    read_modulated_scalar_at(plane, capacity, write_pos, delays, output);
    len
}
