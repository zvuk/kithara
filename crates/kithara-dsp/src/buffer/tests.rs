use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, OverallBudget, PoolConfig, PoolKey, PoolRegion, PoolSlot};
use kithara_sample::{Bounded, I24, IntOffset, Sample, SampleRepr, SampleSlice, U24};
use kithara_signal::{AudioSpec, ChannelLayout, FrameCount, Interleaved, Planar};
use kithara_test_utils::kithara;

use super::{
    append_interleaved_typed, deinterleave_typed_into_at, interleave_typed_into,
    permute_typed_channels,
};

struct Pools<K: PoolKey>(PoolSlot<K>);

impl<K: PoolKey> HasPool<K> for Pools<K> {
    fn __slot(&self) -> &PoolSlot<K> {
        &self.0
    }
}

fn pools<K: PoolKey>() -> PoolRegion<Pools<K>> {
    PoolRegion::__build(OverallBudget(64 * 1024), |c| {
        Ok(Pools(c.slot(PoolConfig::builder().max_buffers(8).build())?))
    })
    .expect("pool")
}

fn spec(ch: u16) -> AudioSpec {
    AudioSpec::new(ChannelLayout::unspecified(ch), NonZeroU32::MIN)
}

#[kithara::test]
fn typed_layout_preserves_independent_codes_for_every_format() {
    check::<f32>(|c, f| f32::from(c) - f32::from(f) * 0.25);
    check::<f64>(|c, f| f64::from(c) - f64::from(f) * 0.125);
    check::<i8>(|c, f| i8::try_from(c + f).expect("code") - 4);
    check::<i16>(|c, f| i16::try_from(c * 32 + f).expect("code") - 8);
    check::<i32>(|c, f| i32::from(c * 64 + f));
    check::<i64>(|c, f| i64::from(c + f) - 2);
    check::<u8>(|c, f| 128 + u8::try_from(c + f).expect("code"));
    check::<u16>(|c, f| 32_768 + c + f);
    check::<u32>(|c, f| 0x8000_0000 + u32::from(c + f));
    check::<u64>(|c, f| (1 << 63) + u64::from(c + f));
    check::<I24>(|c, f| I24::MIN + i32::from(c + f));
    check::<U24>(|c, f| (1 << 23) + u32::from(c + f));
}

fn check<T: SampleRepr>(raw: fn(u16, u16) -> T::Raw)
where
    T::Raw: PartialEq,
    Sample<T>: Send + PartialEq,
{
    const FRAMES: usize = 5;
    const OFFSET: usize = 1;
    const END: usize = OFFSET + FRAMES;
    const WIDTH: usize = 3;
    const SAMPLES: usize = WIDTH * FRAMES;
    let index = |v| u16::try_from(v).expect("fixture index");
    let code = |c, f| raw(index(c), index(f));
    let sample = |c, f| Sample::<T>::new(code(c, f)).expect("code");
    let fill = |planar: &mut Planar<T>, frames| {
        for channel in 0..WIDTH {
            let plane = planar.channel_mut(channel).expect("channel");
            for (f, slot) in plane.iter_mut().take(frames).enumerate() {
                *slot = sample(channel, f);
            }
        }
    };
    let check_channel = |plane: &[Sample<T>], channel, offset: usize, frames| {
        for f in 0..frames {
            assert_eq!(plane[offset + f].get(), code(channel, f));
        }
    };
    let pools = pools();
    let mut planar = Planar::<T>::new(&pools, spec(3), FrameCount::new(7)).expect("p");
    fill(&mut planar, 7);
    let view = planar.view().range(OFFSET..END).expect("range");
    let mut out = [sample(0, 0); SAMPLES + 1];
    let written = interleave_typed_into(view, &mut out).expect("il");
    let want: [_; SAMPLES] = std::array::from_fn(|i| code(i % WIDTH, OFFSET + i / WIDTH));
    let actual: Vec<_> = written.samples().iter().map(|s| s.get()).collect();
    assert_eq!(actual, want);
    assert_eq!(out[SAMPLES], sample(0, 0));
    let mut short = [sample(1, 1); SAMPLES - 1];
    let before = short;
    assert!(interleave_typed_into(view, &mut short).is_err());
    assert_eq!(short, before);
    let samples: [_; SAMPLES] = std::array::from_fn(|i| sample(i % WIDTH, i / WIDTH));
    let interleaved = |ch| {
        let slice = &samples[..FRAMES * usize::from(ch)];
        let data = SampleSlice::try_from_samples(slice).expect("samples");
        Interleaved::<T>::new(data, spec(ch), FrameCount::new(FRAMES)).expect("view")
    };
    let src = interleaved(3);
    let mark = sample(2, 2);
    let mut planes = [[mark; END + 2]; WIDTH];
    let mut dest = planes.each_mut().map(<[_; END + 2]>::as_mut_slice);
    deinterleave_typed_into_at(src, &mut dest, OFFSET).expect("d");
    for (channel, plane) in planes.iter().enumerate() {
        assert_eq!(plane.first().copied(), Some(mark));
        check_channel(plane, channel, OFFSET, FRAMES);
        assert_eq!(plane.last().copied(), Some(mark));
    }
    let kept = planes;
    let mut dest = planes.each_mut().map(<[_; END + 2]>::as_mut_slice);
    assert!(deinterleave_typed_into_at(src, &mut dest[..WIDTH - 1], OFFSET).is_err());
    assert_eq!(planes, kept);
    let mut short = [[mark; END - 1]; WIDTH];
    let before = short;
    let mut slices = short.each_mut().map(<[_; END - 1]>::as_mut_slice);
    assert!(deinterleave_typed_into_at(src, &mut slices, OFFSET).is_err());
    assert_eq!(short, before);
    let mut slices = planes.each_mut().map(<[_; END + 2]>::as_mut_slice);
    assert!(deinterleave_typed_into_at(src, &mut slices, usize::MAX).is_err());
    assert_eq!(planes, kept);
    let mut dest = Planar::<T>::new(&pools, spec(3), FrameCount::new(1)).expect("a");
    fill(&mut dest, 1);
    append_interleaved_typed(&mut dest, src).expect("ap");
    for channel in 0..WIDTH {
        check_channel(dest.channel(channel).expect("ch"), channel, 1, FRAMES);
    }
    let stored = dest.as_samples().to_vec();
    let foreign = interleaved(2);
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
fn bounded_i16_layout_keeps_policy_and_stride_padding() {
    type P = Bounded<IntOffset<64>>;
    let pools = pools();
    let mut planar = Planar::<i16, P>::new(&pools, spec(2), FrameCount::new(4)).expect("p");
    for (ch, start) in [-4, 4].into_iter().enumerate() {
        let plane = planar.channel_mut(ch).expect("ch");
        for (slot, raw) in plane.iter_mut().zip(start..start + 4) {
            *slot = Sample::<i16, P>::new(raw).expect("bounded");
        }
    }
    planar.resize_frames(FrameCount::new(3)).expect("shrink");
    assert!(planar.stride().get() > planar.frames().get());
    let stored = planar.as_samples().to_vec();
    let mut output = [Sample::<i16, P>::new(0).expect("zero"); 6];
    let written = interleave_typed_into(planar.view(), &mut output).expect("il");
    let actual: Vec<_> = written.samples().iter().map(|s| s.get()).collect();
    assert_eq!(actual, [-4, 4, -3, 5, -2, 6]);
    assert_eq!(planar.as_samples(), stored.as_slice());
}
