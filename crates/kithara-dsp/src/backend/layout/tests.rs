use std::num::{NonZeroU32, NonZeroUsize};

use fearless_simd::{Level, dispatch};
use kithara_sample::{I24, U24};
use kithara_signal::{AudioSpec, ChannelLayout, FrameCount, PlanarBuffer};
use kithara_test_utils::{bufpool::pools, kithara};

use super::{Split, lanes, scalar, simd};
use crate::backend::route::table;

#[kithara::test]
fn native_and_fallback_tiles_preserve_layout_bits_and_generic_split_guards() {
    for channels in 1u16..=12 {
        let count = NonZeroUsize::new(usize::from(channels)).unwrap();
        for frames in [0usize, 1, 3, 4, 5, 7, 8, 9, 17, 257] {
            let spec = AudioSpec::new(ChannelLayout::unspecified(channels), NonZeroU32::MIN);
            let mut source = PlanarBuffer::new(&pools(), spec, FrameCount::new(frames)).unwrap();
            for (index, value) in source.as_samples_mut().iter_mut().enumerate() {
                *value = f32::from_bits(u32::try_from(index).unwrap().wrapping_mul(0x9e37_79b9));
            }
            let length = frames.wrapping_mul(count.get());
            let mut expected = vec![-1.0; length.saturating_add(3)];
            assert_eq!(scalar::interleave(source.view(), &mut expected), frames);
            for level in [Level::fallback(), Level::new()] {
                let mut output = vec![-1.0; expected.len()];
                assert_eq!(
                    dispatch!(level, simd => simd::interleave_kernel(simd, source.view(), &mut output)),
                    frames
                );
                assert!(
                    output
                        .iter()
                        .map(|v| v.to_bits())
                        .eq(expected.iter().map(|v| v.to_bits()))
                );
                let mut planes =
                    vec![vec![-1.0; frames.saturating_add(5)]; count.get().saturating_add(1)];
                let job = Split::prepared(
                    expected.get(..length).unwrap(),
                    count,
                    planes.iter_mut().map(Vec::as_mut_slice),
                    2..frames.saturating_add(2),
                );
                assert_eq!(
                    dispatch!(level, simd => simd::split_kernel(simd, job)),
                    frames
                );
                for (plane, original) in planes.iter().zip(source.view().channels()) {
                    assert_eq!(plane.get(..2), Some([-1.0; 2].as_slice()));
                    assert!(
                        plane
                            .get(2..frames.saturating_add(2))
                            .unwrap()
                            .iter()
                            .map(|v| v.to_bits())
                            .eq(original.iter().map(|v| v.to_bits()))
                    );
                    assert!(
                        plane
                            .get(frames.saturating_add(2)..)
                            .unwrap()
                            .iter()
                            .all(|v| *v == -1.0)
                    );
                }
                assert!(planes.last().unwrap().iter().all(|v| *v == -1.0));
                let mut expected_mono = vec![-1.0; frames.saturating_add(3)];
                let mut actual_mono = expected_mono.clone();
                scalar::downmix(
                    expected.get(..length).unwrap(),
                    count,
                    expected_mono.get_mut(..frames).unwrap(),
                );
                assert_eq!(
                    dispatch!(level, simd => simd::downmix_kernel(simd,
                    expected.get(..length).unwrap(), count, actual_mono.get_mut(..frames).unwrap())),
                    frames
                );
                assert!(
                    actual_mono
                        .iter()
                        .zip(&expected_mono)
                        .all(|(got, want)| got.to_bits() == want.to_bits()
                            || (got.is_nan() && want.is_nan()))
                );
            }
        }
    }
}

#[kithara::test]
fn registered_layout_forms_execute_the_same_prepared_block() {
    let count = NonZeroUsize::new(3).unwrap();
    let spec = AudioSpec::new(ChannelLayout::unspecified(3), NonZeroU32::MIN);
    let mut source = PlanarBuffer::new(&pools(), spec, FrameCount::new(5)).unwrap();
    for (index, value) in source.as_samples_mut().iter_mut().enumerate() {
        *value = f32::from(u16::try_from(index).unwrap());
    }
    let mut expected = [0.0; 15];
    scalar::interleave(source.view(), &mut expected);
    for (name, form) in table::layout_interleave::routes() {
        let mut actual = [0.0; 15];
        assert_eq!(form(source.view(), &mut actual), 5, "{name}");
        assert_eq!(actual, expected, "{name}");
    }
    for (name, form) in table::layout_deinterleave_major::routes() {
        let mut actual = [0.0; 15];
        assert_eq!(
            form(
                &expected,
                count,
                &mut actual,
                NonZeroUsize::new(5).unwrap(),
                0..5
            ),
            5,
            "{name}"
        );
        assert_eq!(actual.as_slice(), source.as_samples(), "{name}");
    }
    let mut mean = [0.0; 5];
    scalar::downmix(&expected, count, &mut mean);
    for (name, form) in table::layout_downmix::routes() {
        let mut actual = [0.0; 5];
        assert_eq!(form(&expected, count, &mut actual), 5, "{name}");
        assert_eq!(actual, mean, "{name}");
    }
    for (name, form) in table::layout_deinterleave::routes() {
        let mut planes = [[0.0_f32; 7]; 3];
        let written = {
            let mut slices = planes.each_mut().map(<[f32; 7]>::as_mut_slice);
            form(&expected, count, &mut slices, 1..6)
        };
        assert_eq!(written, 5, "{name}");
        for (plane, original) in planes.iter().zip(source.view().channels()) {
            assert_eq!(plane.get(..1), Some([0.0_f32; 1].as_slice()), "{name}");
            assert_eq!(plane.get(1..6), Some(original), "{name}");
            assert_eq!(plane.get(6..), Some([0.0_f32; 1].as_slice()), "{name}");
        }
    }
}

fn probe_pair<E: Copy + PartialEq + core::fmt::Debug>(
    left: &[E],
    right: &[E],
    simd_il: impl Fn(&[E], &[E], &mut [E]) -> usize,
    simd_dl: impl Fn(&[E], &mut [E], &mut [E]) -> usize,
) {
    let frames = left.len();
    let first = *left.first().expect("left");
    let other = *right.first().expect("right");
    assert_ne!(first, other);
    let mut expected = vec![first; frames.wrapping_mul(2)];
    lanes::interleave_pair_scalar(left, right, &mut expected);
    let mut actual: Vec<_> = expected
        .iter()
        .map(|&v| if v == first { other } else { first })
        .collect();
    assert_eq!(simd_il(left, right, &mut actual), frames);
    assert_eq!(actual, expected);
    let mut lo = vec![*left.first().expect("l"); frames];
    let mut ro = vec![*right.first().expect("r"); frames];
    assert_eq!(simd_dl(&expected, &mut lo, &mut ro), frames);
    assert_eq!((lo.as_slice(), ro.as_slice()), (left, right));
}

macro_rules! probe_width {
    ($ty:ty, $il:ident, $dl:ident, $code:expr) => {{
        let code: fn(usize, usize) -> $ty = $code;
        for frames in [1usize, 3, 5, 8, 9, 17] {
            let left: Vec<$ty> = (0..frames).map(|frame| code(0, frame)).collect();
            let right: Vec<$ty> = (0..frames).map(|frame| code(1, frame)).collect();
            for level in [Level::fallback(), Level::new()] {
                probe_pair(&left, &right, |l, r, o| dispatch!(level, simd => lanes::$il(simd, l, r, o)), |i, l, r| {
                    dispatch!(level, simd => lanes::$dl(simd, i, l, r))
                });
            }
        }
    }};
}

#[kithara::test]
fn same_width_lane_pairs_match_independent_scalar_codes() {
    probe_width!(i8, interleave_i8, deinterleave_i8, |ch, fr| i8::try_from(
        ch.wrapping_add(fr)
    )
    .unwrap_or(0)
    .wrapping_sub(3));
    probe_width!(u8, interleave_u8, deinterleave_u8, |ch, fr| 128u8
        .wrapping_add(u8::try_from(ch.wrapping_add(fr)).unwrap_or(0)));
    probe_width!(i16, interleave_i16, deinterleave_i16, |ch, fr| {
        i16::try_from(ch.wrapping_add(fr))
            .unwrap_or(0)
            .wrapping_sub(11)
    });
    probe_width!(u16, interleave_u16, deinterleave_u16, |ch, fr| 32_768u16
        .wrapping_add(u16::try_from(ch.wrapping_add(fr)).unwrap_or(0)));
    probe_width!(i32, interleave_i32, deinterleave_i32, |ch, fr| {
        i32::try_from(ch.wrapping_add(fr))
            .unwrap_or(0)
            .wrapping_sub(4)
    });
    probe_width!(u32, interleave_u32, deinterleave_u32, |ch, fr| {
        0x8000_0000u32.wrapping_add(u32::try_from(ch.wrapping_add(fr)).unwrap_or(0))
    });
    probe_width!(i64, interleave_i64, deinterleave_i64, |ch, fr| {
        i64::try_from(ch.wrapping_add(fr)).unwrap_or(0)
    });
    probe_width!(u64, interleave_u64, deinterleave_u64, |ch, fr| (1u64 << 63)
        .wrapping_add(u64::try_from(ch.wrapping_add(fr)).unwrap_or(0)));
    probe_width!(f32, interleave_f32, deinterleave_f32, |ch, fr| f32::from(
        u16::try_from(ch.wrapping_add(fr)).unwrap_or(0)
    ) * 0.25
        - 1.0);
    probe_width!(f64, interleave_f64, deinterleave_f64, |ch, fr| f64::from(
        u16::try_from(ch.wrapping_add(fr)).unwrap_or(0)
    ) * 0.125
        - 0.5);
    probe_width!(i32, interleave_i32, deinterleave_i32, |ch, fr| {
        I24::try_new(I24::MIN.wrapping_add(i32::try_from(ch.wrapping_add(fr)).unwrap_or(0)))
            .map(I24::get)
            .unwrap_or(0)
    });
    probe_width!(u32, interleave_u32, deinterleave_u32, |ch, fr| {
        U24::try_new(u32::try_from(ch.wrapping_add(fr)).unwrap_or(0))
            .map(U24::get)
            .unwrap_or(0)
    });
}
