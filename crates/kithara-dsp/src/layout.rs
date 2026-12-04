use std::{num::NonZeroUsize, ops::Range};

use crate::backend::layout;

/// Splits `input`, which holds `num_in_channels` samples per frame, into
/// `output_range` of every `output` channel.
///
/// Matches `fast_interleave::deinterleave_variable` for `f32`: output channels
/// past `num_in_channels` stay untouched and input channels past
/// `output.len()` are skipped. Where `fast_interleave` panics on a short
/// slice, this splits the whole frames every slice holds and leaves the rest
/// of `output` untouched.
pub fn deinterleave_variable<Vout: AsMut<[f32]>>(
    input: &[f32],
    num_in_channels: NonZeroUsize,
    output: &mut [Vout],
    output_range: Range<usize>,
) {
    let used = output.len().min(num_in_channels.get());
    let Some(channels) = output.get_mut(..used) else {
        return;
    };
    let frames = channels.iter_mut().fold(
        frame_bound(&output_range, input.len() / num_in_channels),
        |frames, channel| frames.min(channel.as_mut().len().saturating_sub(output_range.start)),
    );
    layout::split(
        input,
        num_in_channels,
        channels.iter_mut().map(AsMut::as_mut),
        output_range.start..output_range.start.saturating_add(frames),
    );
}

/// Splits `input`, which holds `num_in_channels` samples per frame, into
/// `output_range` of every channel of channel-major `output`, whose channel
/// `c` fills `output[c * stride..(c + 1) * stride]`.
///
/// Equals [`deinterleave_variable`] over `output.chunks_exact_mut(stride)`,
/// without a slice of channel references: samples past the last whole plane
/// stay untouched, and any channel count runs without allocating.
pub fn deinterleave_channel_major(
    input: &[f32],
    num_in_channels: NonZeroUsize,
    output: &mut [f32],
    stride: NonZeroUsize,
    output_range: Range<usize>,
) {
    layout::major(input, num_in_channels, output, stride, output_range);
}

/// Averages each frame of `interleaved`, which holds `channels` samples per
/// frame, into one sample of `mono`: the channel sum in channel order times
/// `1 / channels`.
///
/// Writes the whole frames both slices hold and returns their count; a
/// trailing partial frame is ignored. One channel is a copy, two run the
/// backend's pair kernel, and every branch gives the bits of that formula.
#[must_use]
pub fn downmix(interleaved: &[f32], channels: NonZeroUsize, mono: &mut [f32]) -> usize {
    layout::downmix(interleaved, channels, mono)
}

/// Frames of `range` that `available` whole interleaved frames can hold.
fn frame_bound(range: &Range<usize>, available: usize) -> usize {
    range.end.saturating_sub(range.start).min(available)
}
