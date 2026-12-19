use std::num::NonZeroUsize;

use kithara_sample::{Sample, SamplePolicy, SampleRepr, SampleSlice};
use kithara_signal::{
    Interleaved, InterleavedView, Planar, PlanarBuffer, PlanarRef, PlanarView, SignalError,
};

use crate::{backend::layout, deinterleave_channel_major, deinterleave_variable};

/// Append an interleaved view to a checked planar buffer.
///
/// # Errors
/// Returns a signal error for channel mismatch, size overflow or pool exhaustion.
pub fn append_interleaved(
    destination: &mut PlanarBuffer,
    source: InterleavedView<'_>,
) -> Result<(), SignalError> {
    let channels = destination.spec().channel_count()?;
    let source_channels = source.spec().channel_count()?;
    if channels != source_channels {
        return Err(SignalError::ChannelCount {
            expected: channels.get(),
            actual: source_channels.get(),
        });
    }
    let range = destination.extend_frames(source.frames())?;
    if let Some(stride) = NonZeroUsize::new(destination.stride().get()) {
        deinterleave_channel_major(
            source.samples(),
            channels,
            destination.as_samples_mut(),
            stride,
            range,
        );
    }
    Ok(())
}

/// Deinterleave a checked view into a frame offset of caller-owned channels.
///
/// # Errors
/// Rejects mismatched channels, unequal channel lengths, overflow or insufficient capacity.
pub fn deinterleave_channels_into_at(
    source: InterleavedView<'_>,
    output: &mut [&mut [f32]],
    offset: usize,
) -> Result<(), SignalError> {
    let channel_count = source.spec().channel_count()?;
    let channels = channel_count.get();
    if output.len() != channels {
        return Err(SignalError::ChannelCount {
            expected: channels,
            actual: output.len(),
        });
    }
    let available = output.first().map_or(0, |channel| channel.len());
    for (channel, samples) in output.iter().enumerate().skip(1) {
        if samples.len() != available {
            return Err(SignalError::ChannelFrames {
                channel,
                expected: available,
                actual: samples.len(),
            });
        }
    }
    let required = offset.checked_add(source.frames().get()).ok_or_else(|| {
        SignalError::SampleCountOverflow {
            channels,
            frames: source.frames().get(),
        }
    })?;
    if available < required {
        return Err(SignalError::Capacity {
            required_samples: required.saturating_mul(channels),
            available_samples: available.saturating_mul(channels),
        });
    }
    deinterleave_variable(source.samples(), channel_count, output, offset..required);
    Ok(())
}

/// Interleave the logical channels of a checked planar view into caller storage.
///
/// # Errors
/// Rejects insufficient output capacity without changing any output samples.
pub fn interleave_into<'out>(
    source: PlanarView<'_>,
    output: &'out mut [f32],
) -> Result<InterleavedView<'out>, SignalError> {
    let spec = source.spec();
    let frames = source.frames();
    let required = spec.sample_count(frames)?.get();
    let available = output.len();
    let output = output.get_mut(..required).ok_or(SignalError::Capacity {
        required_samples: required,
        available_samples: available,
    })?;
    if !output.is_empty() {
        layout::interleave(source, output);
    }
    InterleavedView::new(output, spec, frames)
}

/// Append admitted interleaved PCM. Copies stored codes without conversion or rescans.
/// # Errors
/// Channel mismatch, size overflow, or pool exhaustion.
pub fn append_interleaved_typed<T: SampleRepr, P: SamplePolicy<T>, const N: usize>(
    destination: &mut Planar<T, P, N>,
    source: Interleaved<'_, T, P>,
) -> Result<(), SignalError> {
    let channels = destination.spec().channel_count()?;
    if channels != source.spec().channel_count()? {
        return Err(SignalError::ChannelCount {
            expected: channels.get(),
            actual: source.spec().channel_count()?.get(),
        });
    }
    let range = destination.extend_frames(source.frames())?;
    let (frames, width) = (source.frames().get(), channels.get());
    for channel in 0..width {
        let plane = destination.channel_mut(channel)?;
        for frame in 0..frames {
            if let (Some(sample), Some(slot)) = (
                frame
                    .checked_mul(width)
                    .and_then(|b| b.checked_add(channel))
                    .and_then(|i| source.samples().get(i))
                    .copied(),
                range.start.checked_add(frame).and_then(|i| plane.get_mut(i)),
            ) {
                *slot = sample;
            }
        }
    }
    Ok(())
}

/// Deinterleave admitted PCM into a caller offset. Failures leave channels unchanged.
/// # Errors
/// Channel mismatch, unequal lengths, overflow, or short capacity.
pub fn deinterleave_typed_into_at<T: SampleRepr, P: SamplePolicy<T>>(
    source: Interleaved<'_, T, P>,
    output: &mut [&mut [Sample<T, P>]],
    offset: usize,
) -> Result<(), SignalError> {
    let channels = source.spec().channel_count()?;
    check_dest(output, channels.get(), source.frames().get(), offset)?;
    layout::deinterleave_at(
        &*source.samples(),
        channels,
        output,
        offset,
        source.frames().get(),
    );
    Ok(())
}

/// Interleave typed planar channels into caller storage. Short output stays unchanged.
/// # Errors
/// Insufficient capacity.
pub fn interleave_typed_into<'out, T: SampleRepr, P: SamplePolicy<T>>(
    source: PlanarRef<'_, T, P>,
    output: &'out mut [Sample<T, P>],
) -> Result<Interleaved<'out, T, P>, SignalError> {
    let (spec, frames) = (source.spec(), source.frames());
    let required = spec.sample_count(frames)?.get();
    let available = output.len();
    let output = output.get_mut(..required).ok_or(SignalError::Capacity {
        required_samples: required,
        available_samples: available,
    })?;
    if !output.is_empty() {
        layout::interleave_typed(source, output);
    }
    Interleaved::new(
        SampleSlice::try_from_samples(output).map_err(SignalError::Samples)?,
        spec,
        frames,
    )
}

/// Permute logical channels. `order[dst]` is the source index. Padding stays put.
/// # Errors
/// Bad length, missing channel, or repeated channel. Failure writes nothing.
pub fn permute_typed_channels<T: SampleRepr, P: SamplePolicy<T>, const N: usize>(
    buffer: &mut Planar<T, P, N>,
    order: &[usize],
) -> Result<(), SignalError> {
    let channels = buffer.spec().channel_count()?.get();
    if order.len() != channels {
        return Err(SignalError::ChannelCount {
            expected: channels,
            actual: order.len(),
        });
    }
    for (index, &channel) in order.iter().enumerate() {
        if channel >= channels || order.iter().take(index).any(|&earlier| earlier == channel) {
            return Err(SignalError::ChannelRange { channel, channels });
        }
    }
    let frames = buffer.frames().get();
    for start in 0..channels {
        if !cycle_min(order, start) {
            continue;
        }
        let mut node = start;
        while *order.get(node).unwrap_or(&start) != start {
            let next = *order.get(node).unwrap_or(&node);
            swap_logical(buffer, node, next, frames)?;
            node = next;
        }
    }
    Ok(())
}

fn check_dest<E>(
    output: &[&mut [E]],
    channels: usize,
    frames: usize,
    offset: usize,
) -> Result<(), SignalError> {
    if output.len() != channels {
        return Err(SignalError::ChannelCount {
            expected: channels,
            actual: output.len(),
        });
    }
    let available = output.first().map_or(0, |channel| channel.len());
    for (channel, samples) in output.iter().enumerate().skip(1) {
        if samples.len() != available {
            return Err(SignalError::ChannelFrames {
                channel,
                expected: available,
                actual: samples.len(),
            });
        }
    }
    let required = offset
        .checked_add(frames)
        .ok_or(SignalError::SampleCountOverflow { channels, frames })?;
    if available < required {
        return Err(SignalError::Capacity {
            required_samples: required.saturating_mul(channels),
            available_samples: available.saturating_mul(channels),
        });
    }
    Ok(())
}

fn cycle_min(order: &[usize], start: usize) -> bool {
    let mut node = start;
    loop {
        node = *order.get(node).unwrap_or(&node);
        if node == start {
            return true;
        }
        if node < start {
            return false;
        }
    }
}

fn swap_logical<T: SampleRepr, P: SamplePolicy<T>, const N: usize>(
    buffer: &mut Planar<T, P, N>,
    left: usize,
    right: usize,
    frames: usize,
) -> Result<(), SignalError> {
    for frame in 0..frames {
        if let (Some(a), Some(b)) = (
            buffer.channel(left)?.get(frame).copied(),
            buffer.channel(right)?.get(frame).copied(),
        ) {
            if let Some(slot) = buffer.channel_mut(left)?.get_mut(frame) {
                *slot = b;
            }
            if let Some(slot) = buffer.channel_mut(right)?.get_mut(frame) {
                *slot = a;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
