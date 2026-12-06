use std::{num::NonZeroUsize, ops::Range};

use fearless_simd::Simd;
use kithara_signal::PlanarView;

use super::{Split, scalar, simd};
use crate::backend::route::{route, table};

pub(crate) fn interleave(source: PlanarView<'_>, output: &mut [f32]) -> usize {
    route!(table::layout_interleave => (source, output))
}

pub(crate) fn split<Vout: AsMut<[f32]>>(
    input: &[f32],
    channels: NonZeroUsize,
    output: &mut [Vout],
    range: Range<usize>,
) -> usize {
    route!(table::layout_deinterleave => (input, channels, output, range))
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

#[inline(always)]
pub(in crate::backend) fn split_kernel<S: Simd, Vout: AsMut<[f32]>>(
    level: S,
    input: &[f32],
    channels: NonZeroUsize,
    output: &mut [Vout],
    range: Range<usize>,
) -> usize {
    simd::split_kernel(
        level,
        Split::prepared(input, channels, output.iter_mut().map(AsMut::as_mut), range),
    )
}

pub(in crate::backend) fn split_scalar<Vout: AsMut<[f32]>>(
    input: &[f32],
    channels: NonZeroUsize,
    output: &mut [Vout],
    range: Range<usize>,
) -> usize {
    scalar::split(Split::prepared(
        input,
        channels,
        output.iter_mut().map(AsMut::as_mut),
        range,
    ))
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
