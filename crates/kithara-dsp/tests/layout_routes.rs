#![cfg(feature = "routes")]
#![forbid(unsafe_code)]

use std::{
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_dsp::routes::{
    layout_deinterleave, layout_deinterleave_major, layout_downmix, layout_interleave,
};
use kithara_signal::{AudioSpec, ChannelLayout, FrameCount, PlanarBuffer};
use kithara_test_utils::{bufpool::pools, kithara};

#[kithara::test]
fn layout_forms_share_bits_shapes_and_guards() {
    for channels in [1u16, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12] {
        let count = NonZeroUsize::new(usize::from(channels)).unwrap();
        for frames in [0, 1, 3, 4, 5, 7, 8, 9, 16, 17, 257] {
            let spec = AudioSpec::new(ChannelLayout::unspecified(channels), NonZeroU32::MIN);
            let stride = frames + 7;
            let mut source = PlanarBuffer::new(&pools(), spec, FrameCount::new(stride)).unwrap();
            for (index, sample) in source.as_samples_mut().iter_mut().enumerate() {
                *sample = f32::from_bits(u32::try_from(index).unwrap().wrapping_mul(0x9e37_79b9));
            }
            let view = source.view().range(3..3 + frames).unwrap();
            let mut reference = vec![-1.0; frames * count.get() + 3];
            kithara_dsp::interleave_into(view, &mut reference).unwrap();
            let names: Vec<_> = layout_interleave::routes().map(|(name, _)| name).collect();
            for required in ["scalar", "simd", "entry"] {
                assert!(names.contains(&required));
            }
            for (name, form) in layout_interleave::routes() {
                let mut actual = vec![-1.0; reference.len()];
                assert_eq!(form(view, &mut actual), frames, "{name}");
                assert_eq!(
                    actual.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    reference.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    "{name}"
                );
            }
            for (name, form) in layout_deinterleave_major::routes() {
                let mut actual = vec![-1.0; stride * count.get() + 1];
                assert_eq!(
                    form(
                        &reference[..frames * count.get()],
                        count,
                        &mut actual,
                        NonZeroUsize::new(stride).unwrap(),
                        3..3 + frames
                    ),
                    frames,
                    "{name}"
                );
                for (channel, plane) in actual.chunks_exact(stride).enumerate() {
                    assert_eq!(plane[..3], [-1.0; 3]);
                    assert_eq!(
                        plane[3..3 + frames]
                            .iter()
                            .map(|v| v.to_bits())
                            .collect::<Vec<_>>(),
                        view.channel(channel)
                            .unwrap()
                            .iter()
                            .map(|v| v.to_bits())
                            .collect::<Vec<_>>(),
                        "{name}"
                    );
                    assert!(plane[3 + frames..].iter().all(|v| *v == -1.0));
                }
                assert_eq!(actual.last(), Some(&-1.0));
            }
            for (name, form) in layout_deinterleave::routes() {
                let mut planes = vec![vec![-1.0; stride]; count.get()];
                let written = {
                    let mut slices: Vec<&mut [f32]> =
                        planes.iter_mut().map(Vec::as_mut_slice).collect();
                    form(
                        &reference[..frames * count.get()],
                        count,
                        &mut slices,
                        3..3 + frames,
                    )
                };
                assert_eq!(written, frames, "{name}");
                for (channel, plane) in planes.iter().enumerate() {
                    assert_eq!(plane[..3], [-1.0; 3], "{name}");
                    assert_eq!(
                        plane[3..3 + frames]
                            .iter()
                            .map(|v| v.to_bits())
                            .collect::<Vec<_>>(),
                        view.channel(channel)
                            .unwrap()
                            .iter()
                            .map(|v| v.to_bits())
                            .collect::<Vec<_>>(),
                        "{name}"
                    );
                    assert!(plane[3 + frames..].iter().all(|v| *v == -1.0), "{name}");
                }
            }
        }
    }
}

#[kithara::test]
fn downmix_forms_preserve_ordered_scalar_arithmetic() {
    for channels in [1usize, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12] {
        let count = NonZeroUsize::new(channels).unwrap();
        for frames in [0, 1, 3, 4, 5, 7, 8, 9, 16, 17, 257] {
            let input: Vec<_> = (0..frames * channels)
                .map(|i| f32::from_bits(u32::try_from(i).unwrap().wrapping_mul(0x9e37_79b9)))
                .collect();
            let mut expected = vec![-1.0; frames + 3];
            for (frame, value) in input.chunks_exact(channels).zip(&mut expected) {
                *value = if channels == 1 {
                    frame[0]
                } else {
                    frame.iter().sum::<f32>() * (1.0 / f32::from(u16::try_from(channels).unwrap()))
                };
            }
            for (name, form) in layout_downmix::routes() {
                let mut actual = vec![-1.0; frames + 3];
                assert_eq!(form(&input, count, &mut actual[..frames]), frames, "{name}");
                for (got, want) in actual.iter().zip(&expected) {
                    assert!(
                        got.to_bits() == want.to_bits() || (got.is_nan() && want.is_nan()),
                        "{name}: {got} / {want}"
                    );
                }
            }
        }
    }
}

#[kithara::test]
fn split_forms_bound_short_shapes_and_preserve_unused_planes() {
    for channels in [1usize, 2, 3, 4, 5, 6, 8, 12] {
        let count = NonZeroUsize::new(channels).unwrap();
        for outputs in [0, 1, channels, channels + 1] {
            for stride in [1usize, 3, 7] {
                for range in [
                    0..usize::MAX,
                    1..9,
                    Range { start: 3, end: 2 },
                    usize::MAX..usize::MAX,
                ] {
                    let input: Vec<f32> = (0..5 * channels + 1)
                        .map(|i| f32::from(u16::try_from(i).unwrap()))
                        .collect();
                    let mut expected = vec![-1.0; outputs * stride + stride - 1];
                    let used = (expected.len() / stride).min(channels);
                    let frames = if used == 0 {
                        0
                    } else {
                        range
                            .end
                            .saturating_sub(range.start)
                            .min(input.len() / channels)
                            .min(stride.saturating_sub(range.start))
                    };
                    for channel in 0..used {
                        for frame in 0..frames {
                            expected[channel * stride + range.start + frame] =
                                input[frame * channels + channel];
                        }
                    }
                    for (name, form) in layout_deinterleave_major::routes() {
                        let mut actual = vec![-1.0; expected.len()];
                        assert_eq!(
                            form(
                                &input,
                                count,
                                &mut actual,
                                NonZeroUsize::new(stride).unwrap(),
                                range.clone()
                            ),
                            frames,
                            "{name}"
                        );
                        assert_eq!(actual, expected, "{name}");
                    }
                }
            }
        }
    }
}
