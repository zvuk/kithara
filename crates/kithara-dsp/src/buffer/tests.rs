use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, OverallBudget, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_sample::{Bounded, I24, IntOffset, Sample, SamplePolicy, SampleRepr, SampleSlice, U24};
use kithara_signal::{AudioSpec, ChannelLayout, FrameCount, Interleaved, Planar};
use kithara_test_utils::kithara;

use super::{
    append_interleaved_typed, deinterleave_typed_into_at, interleave_typed_into,
    permute_typed_channels,
};

const RATE: NonZeroU32 = NonZeroU32::MIN;
struct Pools<T: SampleRepr, P: 'static>(PoolSlot<VecKey<Sample<T, P>, 8>>)
where
    Sample<T, P>: Send;
impl<T: SampleRepr, P: SamplePolicy<T>> HasPool<VecKey<Sample<T, P>, 8>> for Pools<T, P>
where
    Sample<T, P>: Send + 'static,
{
    fn __slot(&self) -> &PoolSlot<VecKey<Sample<T, P>, 8>> {
        &self.0
    }
}
fn pools<T: SampleRepr, P: SamplePolicy<T>>() -> PoolRegion<Pools<T, P>>
where
    Sample<T, P>: Send + 'static,
{
    PoolRegion::__build(OverallBudget(64 * 1024), |c| {
        Ok(Pools(c.slot(PoolConfig::builder().max_buffers(8).build())?))
    })
    .expect("pool")
}
fn spec(ch: u16) -> AudioSpec {
    AudioSpec::new(ChannelLayout::unspecified(ch), RATE)
}
fn admit<T: SampleRepr, P: SamplePolicy<T>>(raw: T::Raw) -> Sample<T, P> {
    Sample::new(raw).expect("admit")
}
fn n(v: usize) -> u16 {
    u16::try_from(v).unwrap_or(0)
}
trait Codes: SampleRepr {
    fn code(channel: usize, frame: usize) -> Self::Raw;
}
macro_rules! codes {
    ($($ty:ty => |$channel:ident, $frame:ident| $e:expr),+ $(,)?) => {$( impl Codes for $ty { fn code($channel: usize, $frame: usize) -> Self::Raw { $e } } )+};
}
codes! {
    f32 => |channel, frame| f32::from(n(channel)) - f32::from(n(frame)) * 0.25,
    f64 => |channel, frame| f64::from(n(channel)) - f64::from(n(frame)) * 0.125,
    i8 => |channel, frame| i8::try_from(channel.wrapping_add(frame)).unwrap_or(0).wrapping_sub(4),
    i16 => |channel, frame| i16::try_from(channel.wrapping_mul(32).wrapping_add(frame)).unwrap_or(0).wrapping_sub(8),
    i32 => |channel, frame| i32::try_from(channel.wrapping_mul(64).wrapping_add(frame)).unwrap_or(0),
    i64 => |channel, frame| i64::try_from(channel.wrapping_add(frame)).unwrap_or(0).wrapping_sub(2),
    u8 => |channel, frame| 128u8.wrapping_add(u8::try_from(channel.wrapping_add(frame)).unwrap_or(0)),
    u16 => |channel, frame| 32_768u16.wrapping_add(u16::try_from(channel.wrapping_add(frame)).unwrap_or(0)),
    u32 => |channel, frame| 0x8000_0000u32.wrapping_add(u32::try_from(channel.wrapping_add(frame)).unwrap_or(0)),
    u64 => |channel, frame| (1u64 << 63).wrapping_add(u64::try_from(channel.wrapping_add(frame)).unwrap_or(0)),
    I24 => |channel, frame| I24::MIN.wrapping_add(i32::try_from(channel.wrapping_add(frame)).unwrap_or(0)),
    U24 => |channel, frame| (1u32 << 23).wrapping_add(u32::try_from(channel.wrapping_add(frame)).unwrap_or(0)),
}

fn fill<T: Codes, P: SamplePolicy<T>>(planar: &mut Planar<T, P>, frames: usize) {
    for channel in 0..usize::from(planar.spec().channels()) {
        for frame in 0..frames {
            if let Some(slot) = planar.channel_mut(channel).expect("ch").get_mut(frame) {
                *slot = admit(T::code(channel, frame));
            }
        }
    }
}

fn check<T: Codes>()
where
    T::Raw: PartialEq,
    Sample<T>: Send + PartialEq,
{
    let (frames, offset, width) = (5usize, 1usize, 3usize);
    let pools = pools::<T, T::DefaultPolicy>();
    let mut planar = Planar::<T>::new(&pools, spec(3), FrameCount::new(7)).expect("p");
    fill::<T, T::DefaultPolicy>(&mut planar, 7);
    let view = planar.view().range(offset..offset + frames).expect("r");
    let mut out = vec![
        admit::<T, T::DefaultPolicy>(T::code(0, 0));
        frames.wrapping_mul(width).wrapping_add(1)
    ];
    let tail = out.last().copied();
    let written = interleave_typed_into(view, &mut out).expect("il");
    let want: Vec<_> = (offset..offset + frames)
        .flat_map(|f| (0..width).map(move |c| T::code(c, f)))
        .collect();
    assert_eq!(
        written
            .samples()
            .iter()
            .map(|s| s.get())
            .collect::<Vec<_>>(),
        want
    );
    assert_eq!(out.last().copied(), tail);
    let mut short = vec![
        admit::<T, T::DefaultPolicy>(T::code(1, 1));
        frames.wrapping_mul(width).wrapping_sub(1)
    ];
    let before = short.clone();
    assert!(interleave_typed_into(view, &mut short).is_err());
    assert_eq!(short, before);

    let raw: Vec<_> = (0..frames)
        .flat_map(|f| (0..width).map(move |c| T::code(c, f)))
        .collect();
    let samples: Vec<_> = raw
        .iter()
        .copied()
        .map(admit::<T, T::DefaultPolicy>)
        .collect();
    let src = Interleaved::<T>::new(
        SampleSlice::try_from_samples(&samples).expect("s"),
        spec(3),
        FrameCount::new(frames),
    )
    .expect("v");
    let mark = admit::<T, T::DefaultPolicy>(T::code(2, 2));
    let mut planes = vec![vec![mark; offset.wrapping_add(frames).wrapping_add(2)]; width];
    {
        let mut dest: Vec<_> = planes.iter_mut().map(Vec::as_mut_slice).collect();
        deinterleave_typed_into_at(src, &mut dest, offset).expect("d");
    }
    for (channel, plane) in planes.iter().enumerate() {
        assert_eq!(plane.first().copied(), Some(mark));
        for frame in 0..frames {
            assert_eq!(
                plane.get(offset.wrapping_add(frame)).map(|s| s.get()),
                Some(T::code(channel, frame))
            );
        }
        assert_eq!(plane.last().copied(), Some(mark));
    }
    let kept = planes.clone();
    {
        let mut dest: Vec<_> = planes.iter_mut().map(Vec::as_mut_slice).collect();
        dest.pop();
        assert!(deinterleave_typed_into_at(src, &mut dest, offset).is_err());
    }
    assert_eq!(planes, kept);

    let mut short = vec![vec![mark; offset + frames - 1]; width];
    let before = short.clone();
    let mut slices: Vec<_> = short.iter_mut().map(Vec::as_mut_slice).collect();
    assert!(deinterleave_typed_into_at(src, &mut slices, offset).is_err());
    assert_eq!(short, before);
    let mut slices: Vec<_> = planes.iter_mut().map(Vec::as_mut_slice).collect();
    assert!(deinterleave_typed_into_at(src, &mut slices, usize::MAX).is_err());
    assert_eq!(planes, kept);

    let mut dest = Planar::<T>::new(&pools, spec(3), FrameCount::new(1)).expect("a");
    fill::<T, T::DefaultPolicy>(&mut dest, 1);
    append_interleaved_typed(&mut dest, src).expect("ap");
    for channel in 0..width {
        for frame in 0..frames {
            assert_eq!(
                dest.channel(channel)
                    .expect("ch")
                    .get(1usize.wrapping_add(frame))
                    .map(|s| s.get()),
                Some(T::code(channel, frame))
            );
        }
    }
    let stored = dest.as_samples().to_vec();
    let foreign_s: Vec<_> = raw
        .iter()
        .copied()
        .take(frames.wrapping_mul(2))
        .map(admit::<T, T::DefaultPolicy>)
        .collect();
    let foreign = Interleaved::<T>::new(
        SampleSlice::try_from_samples(&foreign_s).expect("f"),
        spec(2),
        FrameCount::new(frames),
    )
    .expect("fv");
    assert!(append_interleaved_typed(&mut dest, foreign).is_err());
    assert_eq!(dest.as_samples(), stored.as_slice());

    permute_typed_channels(&mut planar, &[2, 0, 1]).expect("pm");
    for channel in 0..width {
        let src_ch = [2usize, 0, 1].get(channel).copied().expect("o");
        for frame in 0..7 {
            assert_eq!(
                planar
                    .channel(channel)
                    .expect("ch")
                    .get(frame)
                    .map(|s| s.get()),
                Some(T::code(src_ch, frame))
            );
        }
    }
    let snap = planar.as_samples().to_vec();
    assert!(permute_typed_channels(&mut planar, &[0, 0, 1]).is_err());
    assert_eq!(planar.as_samples(), snap.as_slice());
}

#[kithara::test]
fn typed_layout_preserves_independent_codes_for_every_format() {
    check::<f32>();
    check::<f64>();
    check::<i8>();
    check::<i16>();
    check::<I24>();
    check::<i32>();
    check::<i64>();
    check::<u8>();
    check::<u16>();
    check::<U24>();
    check::<u32>();
    check::<u64>();
}

#[kithara::test]
fn bounded_i16_layout_keeps_policy_and_stride_padding() {
    type P = Bounded<IntOffset<64>>;
    let pools = pools::<i16, P>();
    let mut planar = Planar::<i16, P>::new(&pools, spec(2), FrameCount::new(4)).expect("p");
    for channel in 0_usize..2 {
        for frame in 0_usize..4 {
            let raw = i16::try_from(channel.wrapping_mul(8).wrapping_add(frame))
                .unwrap_or(0)
                .wrapping_sub(4);
            if let Some(slot) = planar.channel_mut(channel).expect("ch").get_mut(frame) {
                *slot = admit::<i16, P>(raw);
            }
        }
    }
    planar.resize_frames(FrameCount::new(3)).expect("shrink");
    assert!(planar.stride().get() > planar.frames().get());
    let stored = planar.as_samples().to_vec();
    let mut output = vec![admit::<i16, P>(0); 6];
    let written = interleave_typed_into(planar.view(), &mut output).expect("il");
    assert_eq!(
        written
            .samples()
            .iter()
            .map(|s| s.get())
            .collect::<Vec<_>>(),
        [-4, 4, -3, 5, -2, 6]
    );
    assert_eq!(planar.as_samples(), stored.as_slice());
}
