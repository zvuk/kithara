use std::num::NonZeroUsize;

use kithara_signal::PlanarView;
use num_traits::ToPrimitive;

use super::{
    Split,
    strided::{gather, scatter},
};

pub(in crate::backend) fn interleave(source: PlanarView<'_>, output: &mut [f32]) -> usize {
    interleave_with(source, output, interleave_pair, scatter)
}

pub(super) fn interleave_with(
    source: PlanarView<'_>,
    output: &mut [f32],
    pair: impl FnOnce(&[f32], &[f32], &mut [f32]) -> usize,
    scatter: impl Fn(&[f32], &mut [f32], NonZeroUsize) -> usize,
) -> usize {
    let mut planes = source.channels();
    let Some(channels) = NonZeroUsize::new(planes.len()) else {
        return 0;
    };
    let frames = source.frames().get();
    let Some(output) = frames
        .checked_mul(channels.get())
        .and_then(|len| output.get_mut(..len))
    else {
        return 0;
    };
    if frames == 0 {
        return 0;
    }
    match channels.get() {
        1 => {
            if let Some(plane) = planes.next() {
                output.copy_from_slice(plane);
            }
        }
        2 => {
            if let (Some(left), Some(right)) = (planes.next(), planes.next()) {
                pair(left, right, output);
            }
        }
        _ => {
            for (channel, plane) in planes.enumerate() {
                if let Some(output) = output.get_mut(channel..) {
                    scatter(plane, output, channels);
                }
            }
        }
    }
    frames
}

pub(in crate::backend) fn split<'a, I: ExactSizeIterator<Item = &'a mut [f32]>>(
    job: Split<'_, I>,
) -> usize {
    split_with(job, deinterleave_pair, gather)
}

pub(super) fn split_mono_stereo<'a, I, Pair>(job: &mut Split<'_, I>, pair: Pair) -> Option<usize>
where
    I: ExactSizeIterator<Item = &'a mut [f32]>,
    Pair: FnOnce(&[f32], &mut [f32], &mut [f32]) -> usize,
{
    let frames = job.frames();
    if frames == 0 || job.planes.len() == 0 {
        return Some(0);
    }
    match (job.channels.get(), job.planes.len()) {
        (1, 1) => {
            if let Some(plane) = job.planes.next().and_then(|p| p.get_mut(job.range.clone())) {
                plane.copy_from_slice(job.input);
            }
            Some(frames)
        }
        (2, 2) => {
            if let (Some(left), Some(right)) = (
                job.planes.next().and_then(|p| p.get_mut(job.range.clone())),
                job.planes.next().and_then(|p| p.get_mut(job.range.clone())),
            ) {
                pair(job.input, left, right);
            }
            Some(frames)
        }
        _ => None,
    }
}

pub(super) fn split_with<'a, I: ExactSizeIterator<Item = &'a mut [f32]>>(
    mut job: Split<'_, I>,
    pair: impl FnOnce(&[f32], &mut [f32], &mut [f32]) -> usize,
    gather: impl Fn(&[f32], NonZeroUsize, &mut [f32]) -> usize,
) -> usize {
    if let Some(frames) = split_mono_stereo(&mut job, pair) {
        return frames;
    }
    let frames = job.frames();
    for (channel, plane) in job.planes.enumerate() {
        if let (Some(plane), Some(input)) =
            (plane.get_mut(job.range.clone()), job.input.get(channel..))
        {
            gather(input, job.channels, plane);
        }
    }
    frames
}

pub(in crate::backend) fn interleave_pair(
    left: &[f32],
    right: &[f32],
    output: &mut [f32],
) -> usize {
    let frames = left.len().min(right.len()).min(output.len() / 2);
    for ((pair, left), right) in output
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(left)
        .zip(right)
    {
        *pair = [*left, *right];
    }
    frames
}

pub(in crate::backend) fn deinterleave_pair(
    input: &[f32],
    left: &mut [f32],
    right: &mut [f32],
) -> usize {
    let frames = (input.len() / 2).min(left.len()).min(right.len());
    for (([a, b], left), right) in input.as_chunks::<2>().0.iter().zip(left).zip(right) {
        *left = *a;
        *right = *b;
    }
    frames
}

pub(in crate::backend) fn downmix(
    input: &[f32],
    channels: NonZeroUsize,
    output: &mut [f32],
) -> usize {
    let frames = (input.len() / channels).min(output.len());
    let scale = 1.0 / channels.get().to_f32().unwrap_or(1.0);
    for (input, output) in input.chunks_exact(channels.get()).zip(output) {
        *output = if channels.get() == 1 {
            input.first().copied().unwrap_or_default()
        } else {
            input.iter().sum::<f32>() * scale
        };
    }
    frames
}
