#[cfg(feature = "symphonia")]
use std::{any::Any, ops::Range};

#[cfg(feature = "symphonia")]
use kithara_bufpool::PooledVec;
use kithara_signal::Speakers;
#[cfg(feature = "symphonia")]
use kithara_signal::{I24, Sample as Pcm, SampleRepr, U24};
#[cfg(feature = "symphonia")]
use smallvec::SmallVec;
use symphonia_core::audio::{
    Audio, AudioBuffer, ChannelLabel, Channels, GenericAudioBufferRef, Position, conv::IntoSample,
    sample::Sample,
};

use crate::{DecodeError, DecodeResult, channel_layout::ChannelOrder};

pub(crate) fn output_order(channels: &Channels) -> DecodeResult<ChannelOrder> {
    let count = u16::try_from(channels.count())?;
    match channels {
        Channels::Positioned(positions) => {
            ChannelOrder::from_roles(count, positions.iter().map(role))
        }
        Channels::Custom(labels) => {
            let mut seen = Position::empty();
            for label in labels {
                if let ChannelLabel::Positioned(position) = label {
                    if position.bits().count_ones() != 1 || seen.intersects(*position) {
                        return Err(DecodeError::InvalidChannelLayout {
                            detail: "malformed Symphonia custom channel labels",
                        });
                    }
                    seen |= *position;
                }
            }
            let roles = labels.iter().map(|label| match label {
                ChannelLabel::Positioned(position) => role(*position),
                _ => None,
            });
            ChannelOrder::from_roles(count, roles)
        }
        _ => ChannelOrder::from_roles(count, (0..count).map(|_| None)),
    }
}

const fn role(position: Position) -> Option<Speakers> {
    Some(match position {
        Position::FRONT_LEFT => Speakers::FRONT_LEFT,
        Position::FRONT_RIGHT => Speakers::FRONT_RIGHT,
        Position::FRONT_CENTER => Speakers::FRONT_CENTER,
        Position::LFE1 => Speakers::LFE,
        Position::REAR_LEFT => Speakers::BACK_LEFT,
        Position::REAR_RIGHT => Speakers::BACK_RIGHT,
        Position::SIDE_LEFT => Speakers::SIDE_LEFT,
        Position::SIDE_RIGHT => Speakers::SIDE_RIGHT,
        _ => return None,
    })
}

pub(crate) fn copy_canonical(
    decoded: &GenericAudioBufferRef<'_>,
    order: &ChannelOrder,
    out: &mut [f32],
) -> DecodeResult<()> {
    if order.is_identity() {
        decoded.copy_to_slice_interleaved(out);
        return Ok(());
    }
    match decoded {
        GenericAudioBufferRef::U8(buffer) => copy_planes(buffer, order, out),
        GenericAudioBufferRef::U16(buffer) => copy_planes(buffer, order, out),
        GenericAudioBufferRef::U24(buffer) => copy_planes(buffer, order, out),
        GenericAudioBufferRef::U32(buffer) => copy_planes(buffer, order, out),
        GenericAudioBufferRef::S8(buffer) => copy_planes(buffer, order, out),
        GenericAudioBufferRef::S16(buffer) => copy_planes(buffer, order, out),
        GenericAudioBufferRef::S24(buffer) => copy_planes(buffer, order, out),
        GenericAudioBufferRef::S32(buffer) => copy_planes(buffer, order, out),
        GenericAudioBufferRef::F32(buffer) => copy_planes(buffer, order, out),
        GenericAudioBufferRef::F64(buffer) => copy_planes(buffer, order, out),
    }
}

fn copy_planes<S>(
    buffer: &AudioBuffer<S>,
    order: &ChannelOrder,
    out: &mut [f32],
) -> DecodeResult<()>
where
    S: Sample + IntoSample<f32>,
{
    let channels = usize::from(order.layout.channels());
    for (canonical, native) in order.indices().enumerate() {
        let plane = buffer
            .plane(native)
            .ok_or(DecodeError::InvalidChannelLayout {
                detail: "native channel plane is absent",
            })?;
        for (frame, sample) in out.chunks_exact_mut(channels).zip(plane) {
            frame[canonical] = (*sample).into_sample();
        }
    }
    Ok(())
}

#[cfg(feature = "symphonia")]
pub(crate) fn copy_typed<T: SampleRepr>(
    decoded: &GenericAudioBufferRef<'_>,
    order: &ChannelOrder,
    out: &mut PooledVec<Pcm<T>, 8>,
    widen: bool,
    frames: Range<usize>,
) -> DecodeResult<()> {
    if usize::from(order.layout.channels()) != decoded.num_planes() {
        return Err(DecodeError::InvalidChannelLayout {
            detail: "decoded planes disagree with PCM channel order",
        });
    }
    match decoded {
        GenericAudioBufferRef::U8(b) => copy_native::<_, u8>(b, order, out, frames, |s| s),
        GenericAudioBufferRef::U16(b) => copy_native::<_, u16>(b, order, out, frames, |s| s),
        GenericAudioBufferRef::U24(b) => copy_native::<_, U24>(b, order, out, frames, |s| s.0),
        GenericAudioBufferRef::U32(b) => copy_native::<_, u32>(b, order, out, frames, |s| s),
        GenericAudioBufferRef::S8(b) => copy_native::<_, i8>(b, order, out, frames, |s| s),
        GenericAudioBufferRef::S16(b) => copy_native::<_, i16>(b, order, out, frames, |s| s),
        GenericAudioBufferRef::S24(b) => copy_native::<_, I24>(b, order, out, frames, |s| s.0),
        GenericAudioBufferRef::S32(b) => copy_native::<_, i32>(b, order, out, frames, |s| s),
        GenericAudioBufferRef::F32(b) if widen => {
            copy_native::<_, f64>(b, order, out, frames, f64::from)
        }
        GenericAudioBufferRef::F32(b) => copy_native::<_, f32>(b, order, out, frames, |s| s),
        GenericAudioBufferRef::F64(_) if widen => Err(DecodeError::InvalidData {
            detail: "float precision changed within a PCM epoch",
        }),
        GenericAudioBufferRef::F64(b) => copy_native::<_, f64>(b, order, out, frames, |s| s),
    }
}

#[cfg(feature = "symphonia")]
fn copy_native<S: Sample, T: SampleRepr>(
    buffer: &AudioBuffer<S>,
    order: &ChannelOrder,
    out: &mut dyn Any,
    frames: Range<usize>,
    raw: impl Fn(S) -> T::Raw,
) -> DecodeResult<()> {
    let out = out
        .downcast_mut::<PooledVec<Pcm<T>, 8>>()
        .ok_or(DecodeError::InvalidData {
            detail: "decoded PCM representation changed",
        })?;
    out.clear();
    let channels = buffer.num_planes();
    out.try_reserve(frames.len() * channels)?;
    let mut append = |sample| -> DecodeResult<()> {
        let sample = Pcm::<T>::new(raw(sample)).map_err(|_| DecodeError::InvalidData {
            detail: "invalid native PCM code",
        })?;
        out.try_push(sample)?;
        Ok(())
    };
    if order.is_identity() {
        return buffer
            .iter_interleaved()
            .skip(frames.start * channels)
            .take(frames.len() * channels)
            .try_for_each(append);
    }
    let mut planes = SmallVec::<[&[S]; 8]>::new();
    for native in order.indices() {
        planes.push(
            buffer
                .plane(native)
                .ok_or(DecodeError::InvalidChannelLayout {
                    detail: "native channel plane is absent",
                })?,
        );
    }
    for frame in frames {
        for plane in &planes {
            append(plane[frame])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn channel_layout_unestablished_roles_stay_unspecified() {
        for channels in [
            Channels::Discrete(6),
            Channels::Ambisonic(1),
            Channels::Positioned(Position::FRONT_LEFT | Position::TOP_CENTER),
            Channels::Custom(
                vec![
                    ChannelLabel::Positioned(Position::FRONT_LEFT),
                    ChannelLabel::Discrete(0),
                ]
                .into_boxed_slice(),
            ),
        ] {
            let order = output_order(&channels).unwrap();
            assert_eq!(usize::from(order.layout.channels()), channels.count());
            assert!(order.layout.speakers().is_none());
            assert!(order.is_identity());
        }
    }
}
