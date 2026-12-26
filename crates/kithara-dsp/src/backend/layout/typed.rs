use std::num::NonZeroUsize;

use kithara_signal::PlanarView;

pub(crate) fn interleave<E: Copy>(source: PlanarView<'_, E>, output: &mut [E]) {
    let width = source.channels().len();
    for (channel, plane) in source.channels().enumerate() {
        let slots = output.iter_mut().skip(channel).step_by(width);
        for (slot, &sample) in slots.zip(plane) {
            *slot = sample;
        }
    }
}

pub(crate) fn unpack<E: Copy>(
    input: &[E],
    width: NonZeroUsize,
    channel: usize,
    plane: &mut [E],
    offset: usize,
) {
    let samples = input.iter().skip(channel).step_by(width.get());
    for (slot, &sample) in plane.iter_mut().skip(offset).zip(samples) {
        *slot = sample;
    }
}
