use std::{num::NonZeroUsize, ops::Range};

use fearless_simd::{Level, Simd, dispatch};
use kithara_signal::PlanarView;

use super::{Split, scalar, simd};
use crate::backend::route::{route, table};

pub(crate) fn interleave(source: PlanarView<'_>, output: &mut [f32]) -> usize {
    route!(table::layout_interleave => (source, output))
}

pub(crate) fn split<'a, I: ExactSizeIterator<Item = &'a mut [f32]>>(
    input: &[f32],
    channels: NonZeroUsize,
    planes: I,
    range: Range<usize>,
) -> usize {
    split_prepared(Split::prepared(input, channels, planes, range))
}

pub(crate) fn major(
    input: &[f32],
    channels: NonZeroUsize,
    output: &mut [f32],
    stride: NonZeroUsize,
    range: Range<usize>,
) -> usize {
    route!(table::layout_deinterleave_major => (input, channels, output, stride, range))
}

pub(crate) fn downmix(input: &[f32], channels: NonZeroUsize, output: &mut [f32]) -> usize {
    route!(table::layout_downmix => (input, channels, output))
}

pub(in crate::backend) fn split_native<'a, I: ExactSizeIterator<Item = &'a mut [f32]>>(
    job: Split<'_, I>,
) -> usize {
    dispatch!(Level::new(), level => simd::split_kernel(level, job))
}

#[inline(always)]
pub(in crate::backend) fn major_kernel<S: Simd>(
    level: S,
    input: &[f32],
    channels: NonZeroUsize,
    output: &mut [f32],
    stride: NonZeroUsize,
    range: Range<usize>,
) -> usize {
    simd::split_kernel(level, Split::major(input, channels, output, stride, range))
}

pub(in crate::backend) fn major_scalar(
    input: &[f32],
    channels: NonZeroUsize,
    output: &mut [f32],
    stride: NonZeroUsize,
    range: Range<usize>,
) -> usize {
    scalar::split(Split::major(input, channels, output, stride, range))
}

pub(in crate::backend) fn split_prepared<'a, I: ExactSizeIterator<Item = &'a mut [f32]>>(
    job: Split<'_, I>,
) -> usize {
    route!(table::layout_deinterleave => (job))
}
