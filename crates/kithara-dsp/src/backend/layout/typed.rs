use std::num::NonZeroUsize;

use kithara_signal::PlanarView;

pub(crate) fn interleave<E: Copy>(source: PlanarView<'_, E>, output: &mut [E]) -> usize {
    let channels = source.channels().len();
    let frames = source.frames().get();
    let Some(needed) = frames.checked_mul(channels) else {
        return 0;
    };
    let Some(output) = output.get_mut(..needed) else {
        return 0;
    };
    if channels == 0 || frames == 0 {
        return 0;
    }
    for (channel, plane) in source.channels().enumerate() {
        for (frame, sample) in plane.iter().copied().enumerate() {
            if let Some(slot) = frame
                .checked_mul(channels)
                .and_then(|base| base.checked_add(channel))
                .and_then(|index| output.get_mut(index))
            {
                *slot = sample;
            }
        }
    }
    frames
}

pub(crate) fn deinterleave_at<E: Copy>(
    input: &[E],
    channels: NonZeroUsize,
    output: &mut [&mut [E]],
    offset: usize,
    frames: usize,
) {
    let width = channels.get();
    for (channel, plane) in output.iter_mut().enumerate().take(width) {
        for frame in 0..frames {
            if let (Some(sample), Some(slot)) = (
                frame
                    .checked_mul(width)
                    .and_then(|base| base.checked_add(channel))
                    .and_then(|index| input.get(index))
                    .copied(),
                offset
                    .checked_add(frame)
                    .and_then(|index| plane.get_mut(index)),
            ) {
                *slot = sample;
            }
        }
    }
}
