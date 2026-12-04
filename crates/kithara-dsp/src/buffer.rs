use std::num::NonZeroUsize;

use kithara_signal::{InterleavedView, PlanarBuffer, PlanarView, SignalError};

use crate::{deinterleave_channel_major, deinterleave_variable, layout::interleave_planes};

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
    let channels = spec.channel_count()?;
    let required = spec.sample_count(frames)?.get();
    let available = output.len();
    let output = output.get_mut(..required).ok_or(SignalError::Capacity {
        required_samples: required,
        available_samples: available,
    })?;
    if !output.is_empty() {
        interleave_planes(source.channels(), channels.get(), output, channels);
    }
    InterleavedView::new(output, spec, frames)
}
