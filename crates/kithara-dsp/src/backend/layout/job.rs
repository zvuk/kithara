use std::{iter::Take, num::NonZeroUsize, ops::Range, slice::ChunksExactMut};

pub(crate) struct Split<'a, I> {
    pub(super) input: &'a [f32],
    pub(super) channels: NonZeroUsize,
    pub(super) range: Range<usize>,
    pub(super) planes: Take<I>,
}

impl<'a, I: ExactSizeIterator> Split<'a, I> {
    pub(super) const fn frames(&self) -> usize {
        self.range.end.saturating_sub(self.range.start)
    }

    pub(super) fn prepared(
        input: &'a [f32],
        channels: NonZeroUsize,
        planes: I,
        range: Range<usize>,
    ) -> Self {
        let frames = range
            .end
            .saturating_sub(range.start)
            .min(input.len() / channels);
        Self {
            input: input
                .get(..frames.wrapping_mul(channels.get()))
                .unwrap_or_default(),
            channels,
            range: range.start..range.start.wrapping_add(frames),
            planes: planes.take(channels.get()),
        }
    }
}

impl<'a, 'b> Split<'a, ChunksExactMut<'b, f32>> {
    pub(super) fn major(
        input: &'a [f32],
        channels: NonZeroUsize,
        output: &'b mut [f32],
        stride: NonZeroUsize,
        range: Range<usize>,
    ) -> Self {
        let frames = range
            .end
            .saturating_sub(range.start)
            .min(input.len() / channels)
            .min(stride.get().saturating_sub(range.start));
        Self::prepared(
            input,
            channels,
            output.chunks_exact_mut(stride.get()),
            range.start..range.start.wrapping_add(frames),
        )
    }
}
