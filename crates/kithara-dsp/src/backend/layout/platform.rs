use std::{num::NonZeroUsize, ops::Range};

use kithara_signal::PlanarView;

use super::{
    Split, scalar,
    strided::{gather, scatter},
};
use crate::backend::accelerate;

pub(in crate::backend) fn interleave(source: PlanarView<'_>, output: &mut [f32]) -> usize {
    scalar::interleave_with(source, output, accelerate::interleave_pair, scatter)
}

pub(in crate::backend) fn split<'a, I: ExactSizeIterator<Item = &'a mut [f32]>>(
    job: Split<'_, I>,
) -> usize {
    scalar::split_with(job, accelerate::deinterleave_pair, gather)
}

pub(in crate::backend) fn major(
    input: &[f32],
    channels: NonZeroUsize,
    output: &mut [f32],
    stride: NonZeroUsize,
    range: Range<usize>,
) -> usize {
    split(Split::major(input, channels, output, stride, range))
}

pub(in crate::backend) fn downmix(
    input: &[f32],
    channels: NonZeroUsize,
    output: &mut [f32],
) -> usize {
    if channels.get() == 2 {
        accelerate::downmix_pair(input, output)
    } else {
        scalar::downmix(input, channels, output)
    }
}
