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
fn check_channel<T: Codes>(plane: &[Sample<T>], channel: usize, offset: usize, frames: usize)
where
    T::Raw: PartialEq,
{
    for frame in 0..frames {
        let index = offset.checked_add(frame).expect("fixture index");
        let actual = plane.get(index).map(|s| s.get());
        assert_eq!(actual, Some(T::code(channel, frame)));
    }
}
fn check<T: Codes>()
where
    T::Raw: PartialEq,
    Sample<T>: Send + PartialEq,
{
    const FRAMES: usize = 5;
    const OFFSET: usize = 1;
    const END: usize = OFFSET + FRAMES;
    const WIDTH: usize = 3;
    const SAMPLES: usize = WIDTH * FRAMES;
    let pools = pools::<T, T::DefaultPolicy>();
    let mut planar = Planar::<T>::new(&pools, spec(3), FrameCount::new(7)).expect("p");
    fill(&mut planar, 7);
    let view = planar.view().range(OFFSET..END).expect("range");
    let sample = |c, f| admit::<T, T::DefaultPolicy>(T::code(c, f));
    let mut out = vec![sample(0, 0); SAMPLES + 1];
    let tail = out.last().copied();
    let written = interleave_typed_into(view, &mut out).expect("il");
    let want: Vec<_> = (OFFSET..END)
        .flat_map(|f| (0..WIDTH).map(move |c| T::code(c, f)))
        .collect();
    let actual: Vec<_> = written.samples().iter().map(|s| s.get()).collect();
    assert_eq!(actual, want);
    assert_eq!(out.last().copied(), tail);
    let mut short = vec![sample(1, 1); SAMPLES - 1];
    let before = short.clone();
    assert!(interleave_typed_into(view, &mut short).is_err());
    assert_eq!(short, before);
    let samples: Vec<_> = (0..FRAMES)
        .flat_map(|f| (0..WIDTH).map(move |c| sample(c, f)))
        .collect();
    let src = Interleaved::<T>::new(
        SampleSlice::try_from_samples(&samples).expect("s"),
        spec(3),
        FrameCount::new(FRAMES),
    )
    .expect("v");
    let mark = sample(2, 2);
    let mut planes = vec![vec![mark; END + 2]; WIDTH];
    {
        let mut dest: Vec<_> = planes.iter_mut().map(Vec::as_mut_slice).collect();
        deinterleave_typed_into_at(src, &mut dest, OFFSET).expect("d");
    }
    for (channel, plane) in planes.iter().enumerate() {
        assert_eq!(plane.first().copied(), Some(mark));
        check_channel(plane, channel, OFFSET, FRAMES);
        assert_eq!(plane.last().copied(), Some(mark));
    }
    let kept = planes.clone();
    {
        let mut dest: Vec<_> = planes.iter_mut().map(Vec::as_mut_slice).collect();
        dest.pop();
        assert!(deinterleave_typed_into_at(src, &mut dest, OFFSET).is_err());
    }
    assert_eq!(planes, kept);
    let mut short = vec![vec![mark; END - 1]; WIDTH];
    let before = short.clone();
    let mut slices: Vec<_> = short.iter_mut().map(Vec::as_mut_slice).collect();
    assert!(deinterleave_typed_into_at(src, &mut slices, OFFSET).is_err());
    assert_eq!(short, before);
    let mut slices: Vec<_> = planes.iter_mut().map(Vec::as_mut_slice).collect();
    assert!(deinterleave_typed_into_at(src, &mut slices, usize::MAX).is_err());
    assert_eq!(planes, kept);
    let mut dest = Planar::<T>::new(&pools, spec(3), FrameCount::new(1)).expect("a");
    fill(&mut dest, 1);
    append_interleaved_typed(&mut dest, src).expect("ap");
    for channel in 0..WIDTH {
        check_channel(dest.channel(channel).expect("ch"), channel, 1, FRAMES);
    }
    let stored = dest.as_samples().to_vec();
    let foreign_s = samples.get(..FRAMES * 2).expect("stereo prefix");
    let foreign = Interleaved::<T>::new(
        SampleSlice::try_from_samples(foreign_s).expect("f"),
        spec(2),
        FrameCount::new(FRAMES),
    )
    .expect("fv");
    assert!(append_interleaved_typed(&mut dest, foreign).is_err());
    assert_eq!(dest.as_samples(), stored.as_slice());

    permute_typed_channels(&mut planar, &[2, 0, 1]).expect("pm");
    for (channel, source) in [2, 0, 1].into_iter().enumerate() {
        check_channel(planar.channel(channel).expect("ch"), source, 0, 7);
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
    let actual: Vec<_> = written.samples().iter().map(|s| s.get()).collect();
    assert_eq!(actual, [-4, 4, -3, 5, -2, 6]);
    assert_eq!(planar.as_samples(), stored.as_slice());
}
