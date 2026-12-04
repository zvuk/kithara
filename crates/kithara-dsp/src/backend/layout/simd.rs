use std::{
    num::NonZeroUsize,
    ops::{Add, Mul},
};

use fearless_simd::{f32x4, prelude::*};
use kithara_signal::PlanarView;
use num_traits::ToPrimitive;

use super::{Split, pair};
use crate::backend::simd::transpose;

#[inline(always)]
pub(in crate::backend) fn interleave_kernel<S: Simd>(
    simd: S,
    source: PlanarView<'_>,
    output: &mut [f32],
) -> usize {
    let mut planes = source.channels();
    let channels = planes.len();
    let frames = source.frames().get();
    let Some(output) = channels
        .checked_mul(frames)
        .and_then(|len| output.get_mut(..len))
    else {
        return 0;
    };
    if frames == 0 {
        return 0;
    }
    match channels {
        1 => {
            if let Some(plane) = planes.next() {
                output.copy_from_slice(plane);
            }
        }
        2 => {
            if let (Some(left), Some(right)) = (planes.next(), planes.next()) {
                pair::interleave_kernel(simd, left, right, output);
            }
        }
        _ => {
            let mut channel = 0;
            while planes.len() > 0 {
                let rows = std::array::from_fn(|_| planes.next());
                let mut frame = 0;
                for block in output.chunks_mut(channels.saturating_mul(f32x4::<S>::LEN)) {
                    let values = transpose(rows.map(|row| load4(simd, row, frame)));
                    for (slots, value) in block.chunks_exact_mut(channels).zip(values) {
                        if let Some(slots) = slots.get_mut(channel..) {
                            store4(value, slots);
                        }
                    }
                    frame = frame.wrapping_add(f32x4::<S>::LEN);
                }
                channel = channel.wrapping_add(f32x4::<S>::LEN);
            }
        }
    }
    frames
}

#[inline(always)]
pub(in crate::backend) fn split_kernel<'a, S: Simd, I: ExactSizeIterator<Item = &'a mut [f32]>>(
    simd: S,
    mut job: Split<'_, I>,
) -> usize {
    let frames = job.frames();
    if frames == 0 || job.planes.len() == 0 {
        return 0;
    }
    match (job.channels.get(), job.planes.len()) {
        (1, 1) => {
            if let Some(plane) = job.planes.next().and_then(|p| p.get_mut(job.range)) {
                plane.copy_from_slice(job.input);
            }
        }
        (2, 2) => {
            if let (Some(left), Some(right)) = (
                job.planes.next().and_then(|p| p.get_mut(job.range.clone())),
                job.planes.next().and_then(|p| p.get_mut(job.range)),
            ) {
                pair::deinterleave_kernel(simd, job.input, left, right);
            }
        }
        _ => {
            let mut channel = 0;
            while job.planes.len() > 0 {
                let mut rows: [Option<&mut [f32]>; 4] = std::array::from_fn(|_| {
                    job.planes.next().and_then(|p| p.get_mut(job.range.clone()))
                });
                let mut frame = 0;
                for block in job
                    .input
                    .chunks(job.channels.get().saturating_mul(f32x4::<S>::LEN))
                {
                    let mut inputs = block.chunks_exact(job.channels.get());
                    let values =
                        transpose(std::array::from_fn(|_| load4(simd, inputs.next(), channel)));
                    for (row, value) in rows.iter_mut().zip(values) {
                        if let Some(row) = row.as_deref_mut().and_then(|p| p.get_mut(frame..)) {
                            store4(value, row);
                        }
                    }
                    frame = frame.wrapping_add(f32x4::<S>::LEN);
                }
                channel = channel.wrapping_add(f32x4::<S>::LEN);
            }
        }
    }
    frames
}

#[inline(always)]
pub(in crate::backend) fn downmix_kernel<S: Simd>(
    simd: S,
    input: &[f32],
    channels: NonZeroUsize,
    output: &mut [f32],
) -> usize {
    let frames = (input.len() / channels).min(output.len());
    let (Some(input), Some(output)) = (
        input.get(..frames.wrapping_mul(channels.get())),
        output.get_mut(..frames),
    ) else {
        return 0;
    };
    match channels.get() {
        1 => output.copy_from_slice(input),
        2 => {
            pair::downmix_kernel(simd, input, output);
        }
        _ => {
            let scale = f32x4::splat(simd, 1.0 / channels.get().to_f32().unwrap_or(1.0));
            for (input, output) in input
                .chunks(channels.get().saturating_mul(f32x4::<S>::LEN))
                .zip(output.chunks_mut(f32x4::<S>::LEN))
            {
                let mut frames = input.chunks_exact(channels.get());
                let rows: [Option<&[f32]>; 4] = std::array::from_fn(|_| frames.next());
                let mut sum = f32x4::splat(simd, -0.0);
                for channel in 0..channels.get() {
                    let values = f32x4::from_fn(simd, |lane| {
                        rows.get(lane)
                            .and_then(|row| row.and_then(|r| r.get(channel)))
                            .copied()
                            .unwrap_or_default()
                    });
                    sum = sum.add(values);
                }
                store4(sum.mul(scale), output);
            }
        }
    }
    frames
}

#[inline(always)]
fn load4<S: Simd>(simd: S, row: Option<&[f32]>, start: usize) -> f32x4<S> {
    f32x4::from_fn(simd, |lane| {
        row.and_then(|r| r.get(start.wrapping_add(lane)))
            .copied()
            .unwrap_or_default()
    })
}

#[inline(always)]
fn store4<S: Simd>(value: f32x4<S>, output: &mut [f32]) {
    if let Some(output) = output.first_chunk_mut::<4>() {
        value.store_slice(output);
    } else {
        for (slot, value) in output.iter_mut().zip(value.as_slice()) {
            *slot = *value;
        }
    }
}
