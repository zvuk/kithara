use std::{
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    ops::Range,
};

use fearless_simd::{Level, dispatch};
use kithara_test_fixtures::{
    portable::{harmonics, sawtooth, sine_440},
    signal::Wave,
};
use kithara_test_utils::kithara;
use num_traits::{AsPrimitive, ToPrimitive};

use super::{
    cascade,
    curve::{self, fade},
    delay,
    layout::{pair as layout_pair, strided},
    route, simd, window,
};
use crate::{
    curve::Progression,
    fade::FadeCurve,
    filter::{Coefficients, Hertz, Type},
    interp::{InterpError, Interpolation, RateRamp},
};

const SIZES: [usize; 19] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 17, 63, 64, 66, 258, 1023, 4096,
];
const OFFSETS: [usize; 2] = [0, 1];
const RATE: u32 = 48_000;
const UNWRITTEN: f32 = -1.0;
/// A signaling `NaN`: a plain copy keeps its quiet bit clear.
const SIGNALING_NAN: u32 = 0x7f80_0001;
const SPECIALS: [f32; 9] = [
    0.0,
    -0.0,
    f32::from_bits(1),
    f32::MIN_POSITIVE,
    f32::MAX,
    f32::INFINITY,
    f32::NEG_INFINITY,
    f32::NAN,
    f32::from_bits(SIGNALING_NAN),
];

#[kithara::test]
fn finite_admission_matches_scalar_at_every_level() {
    for size in SIZES {
        for value in SPECIALS {
            let samples = vec![value; size];
            let expected = samples.iter().all(|sample| sample.is_finite());
            for (name, check) in route::table::all_finite::routes() {
                assert_eq!(check(&samples), expected, "all_finite {name}");
            }
            dispatch!(Level::fallback(), simd => assert_eq!(window::all_finite_kernel(simd, &samples), expected));
        }
    }
}

#[kithara::test]
fn last_loud_matches_scalar_at_native_and_fallback_levels() {
    for limit in [-1.0, 0.0, 1e-6, f32::INFINITY, f32::NAN] {
        for size in SIZES {
            for offset in OFFSETS {
                let samples: Vec<_> = [limit.next_down(), limit, -limit, limit.next_up()]
                    .into_iter()
                    .chain(SPECIALS)
                    .cycle()
                    .take(size.checked_add(offset).expect("bounded fixture length"))
                    .collect();
                let samples = samples.get(offset..).expect("fixture includes its offset");
                let expected = samples.iter().rposition(|sample| sample.abs() > limit);
                for (name, search) in route::table::last_loud::routes() {
                    assert_eq!(
                        search(samples, limit),
                        expected,
                        "{name}: size={size} offset={offset} limit={limit}"
                    );
                }
                dispatch!(Level::fallback(), simd => {
                    assert_eq!(
                        simd::last_loud_kernel(simd, samples, limit),
                        expected,
                        "fallback: size={size} offset={offset} limit={limit}"
                    );
                });
            }
        }
    }
}

#[kithara::test]
fn last_loud_finds_every_position_across_full_blocks_and_a_partial_tail() {
    for size in SIZES.into_iter().chain([128, 512]) {
        for offset in OFFSETS {
            for level in [Level::fallback(), Level::new()] {
                let mut samples = vec![0.0_f32; size.saturating_add(offset)];
                let input = samples.get(offset..).expect("fixture contains its offset");
                assert_eq!(
                    dispatch!(level, simd => simd::last_loud_kernel(simd, input, 1e-6)),
                    None
                );
                assert_eq!(crate::last_loud(input, 1e-6), None);
                for position in 0..size {
                    *samples
                        .get_mut(offset.saturating_add(position))
                        .expect("fixture position fits") = -0.25;
                    let input = samples.get(offset..).expect("fixture contains its offset");
                    let actual =
                        dispatch!(level, simd => simd::last_loud_kernel(simd, input, 1e-6));
                    assert_eq!(actual, Some(position), "size={size} offset={offset}");
                    assert_eq!(crate::last_loud(input, 1e-6), Some(position));
                }
            }
        }
    }
}

#[kithara::test]
fn scalar_gain_matches_ieee_multiplication_at_every_level() {
    let fallback: fn(&mut [f32], f32) -> usize = |samples, gain| dispatch!(Level::fallback(), simd => simd::scale_in_place_kernel(simd, samples, gain));
    for (_name, scale) in route::table::scale_in_place::routes().chain([("fallback", fallback)]) {
        for gain in [0.7, -1.5].into_iter().chain(SPECIALS) {
            for size in SIZES {
                for offset in OFFSETS {
                    let input = padded_signal(size.saturating_add(offset), sine_440());
                    let mut output = input.clone();
                    let region = output.split_at_mut(offset).1;
                    let count = scale(region.split_at_mut(size).0, gain);
                    assert_prefix(
                        &format!("gain {gain}, size {size}, offset {offset}"),
                        count,
                        region,
                        size,
                        |slot, got| {
                            input
                                .get(offset.saturating_add(slot))
                                .is_some_and(|x| same(got, x * gain))
                        },
                    );
                    assert!(
                        output
                            .iter()
                            .zip(&input)
                            .take(offset)
                            .all(|(got, want)| got.to_bits() == want.to_bits())
                    );
                }
            }
        }
    }
}

type Diffuse = fn(&mut [f32], &[f32], f32, &mut [f32]) -> usize;
type DelayBlend = fn(&[f32], &[f32], f32, &mut [f32]) -> usize;

/// Measured diffuser forms and the fallback parity reference.
fn diffusers() -> impl Iterator<Item = (&'static str, Diffuse)> {
    let fallback: Diffuse =
        |x, d, g, w| dispatch!(Level::fallback(), simd => delay::diffuse_kernel(simd, x, d, g, w));
    route::table::delay_diffuse::routes().chain([("fallback", fallback)])
}

/// Measured delay blend forms and the fallback parity reference.
fn delay_blends() -> impl Iterator<Item = (&'static str, DelayBlend)> {
    let fallback: DelayBlend =
        |x, d, f, y| dispatch!(Level::fallback(), simd => delay::blend_kernel(simd, x, d, f, y));
    route::table::delay_blend::routes().chain([("fallback", fallback)])
}

fn assert_delay_bits(name: &str, actual: &[f32], expected: &[f32]) {
    assert_eq!(actual.len(), expected.len());
    for (frame, (actual, expected)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(
            actual.to_bits(),
            expected.to_bits(),
            "{name}, frame {frame}: {actual} != {expected}"
        );
    }
}

const DELAY_INPUT: [f32; 5] = [0.3, -0.7, -0.0, 0.125, -1.000_488_3];
const DELAY_HISTORY: [f32; 5] = [0.731, -0.5, 0.0, -0.125, 1.000_244_1];
const PARTITION_COUNTS: [usize; 6] = [0, 1, 3, 127, 2, 257];

fn cycle_take(pattern: &[f32], frames: usize) -> Vec<f32> {
    pattern.iter().copied().cycle().take(frames).collect()
}

fn for_each_partition(frames: usize, mut visit: impl FnMut(Range<usize>)) {
    let mut start = 0_usize;
    for count in PARTITION_COUNTS.into_iter().cycle() {
        let end = start.saturating_add(count).min(frames);
        visit(start..end);
        start = end;
        if start == frames {
            break;
        }
    }
}

#[kithara::test]
fn delay_diffusion_native_and_fallback_keep_bits_across_partitions() {
    for (name, diffuse) in diffusers() {
        for frames in SIZES {
            let input = cycle_take(&DELAY_INPUT, frames);
            let history = cycle_take(&DELAY_HISTORY, frames);
            let mut whole = input.clone();
            let whole_history = history.clone();
            let mut writes = vec![0.0; frames];
            assert_eq!(
                diffuse(&mut whole, &whole_history, 0.731, &mut writes),
                frames
            );
            let expected: Vec<_> = history.iter().zip(&input).map(|(d, x)| d - x).collect();
            let expected_writes: Vec<_> = history
                .iter()
                .zip(&input)
                .map(|(d, x)| d.mul_add(0.731, *x))
                .collect();
            assert_delay_bits(name, &whole, &expected);
            assert_delay_bits(name, &whole_history, &history);
            assert_delay_bits(name, &writes, &expected_writes);
            let mut split = input;
            let split_history = history;
            let mut split_writes = vec![0.0; frames];
            for_each_partition(frames, |range| {
                assert_eq!(
                    diffuse(
                        split.get_mut(range.clone()).expect("split input span"),
                        split_history
                            .get(range.clone())
                            .expect("split history span"),
                        0.731,
                        split_writes
                            .get_mut(range.clone())
                            .expect("split write span")
                    ),
                    range.end.wrapping_sub(range.start)
                );
            });
            assert_delay_bits(name, &split, &whole);
            assert_delay_bits(name, &split_writes, &writes);
        }
    }
}

#[kithara::test]
fn delay_fraction_native_and_fallback_preserve_fused_scalar_bits() {
    for (name, blend) in delay_blends() {
        for fraction in [0.0_f32, 0.1, 0.25, 0.731, 0.999_999_94] {
            for frames in SIZES {
                let newer = cycle_take(&DELAY_INPUT, frames);
                let older = cycle_take(&DELAY_HISTORY, frames);
                let expected: Vec<_> = newer
                    .iter()
                    .zip(&older)
                    .map(|(n, o)| fraction.mul_add(o - n, *n))
                    .collect();
                let mut whole = vec![0.0; frames];
                assert_eq!(blend(&newer, &older, fraction, &mut whole), frames);
                assert_delay_bits(name, &whole, &expected);
                let mut split = vec![0.0; frames];
                for_each_partition(frames, |range| {
                    assert_eq!(
                        blend(
                            newer.get(range.clone()).expect("newer span"),
                            older.get(range.clone()).expect("older span"),
                            fraction,
                            split.get_mut(range.clone()).expect("split output span")
                        ),
                        range.end.wrapping_sub(range.start)
                    );
                });
                assert_delay_bits(name, &split, &whole);
            }
        }
    }
}

type DeinterleavePair = fn(&[f32], &mut [f32], &mut [f32]) -> usize;
type DownmixPair = fn(&[f32], &mut [f32]) -> usize;
type InterleavePair = fn(&[f32], &[f32], &mut [f32]) -> usize;

/// One backend's pair kernels, so every check runs the same matrix on each.
struct Pairs {
    name: &'static str,
    deinterleave_pair: DeinterleavePair,
    downmix_pair: DownmixPair,
    interleave_pair: InterleavePair,
}

fn pairs() -> Vec<Pairs> {
    Vec::from([
        Pairs {
            name: "portable-native",
            deinterleave_pair: |input, left, right| dispatch!(Level::new(), simd => layout_pair::deinterleave_kernel(simd, input, left, right)),
            downmix_pair: |input, output| dispatch!(Level::new(), simd => layout_pair::downmix_kernel(simd, input, output)),
            interleave_pair: |left, right, output| dispatch!(Level::new(), simd => layout_pair::interleave_kernel(simd, left, right, output)),
        },
        Pairs {
            name: "portable-fallback",
            deinterleave_pair: |input, left, right| dispatch!(Level::fallback(), simd => layout_pair::deinterleave_kernel(simd, input, left, right)),
            downmix_pair: |input, mono| dispatch!(Level::fallback(), simd => layout_pair::downmix_kernel(simd, input, mono)),
            interleave_pair: |left, right, output| dispatch!(Level::fallback(), simd => layout_pair::interleave_kernel(simd, left, right, output)),
        },
    ])
}

fn signal(len: usize, prepared: &[f32]) -> Vec<f32> {
    let mut samples = Vec::with_capacity(len);
    samples.extend_from_slice(
        SPECIALS
            .get(..len.min(SPECIALS.len()))
            .expect("special input extent"),
    );
    samples.extend_from_slice(
        prepared
            .get(..len.saturating_sub(SPECIALS.len()))
            .expect("prepared input extent"),
    );
    samples
}

fn bits(values: &[f32]) -> Vec<u32> {
    values.iter().map(|value| value.to_bits()).collect()
}

fn stride(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).expect("strides are non-zero")
}

#[kithara::test]
#[case::portable(pairs)]
#[case::accelerate(platform = apple, apple::pairs)]
fn interleave_pair_matches_the_oracle(#[case] rows: fn() -> Vec<Pairs>) {
    for layout in rows() {
        let name = layout.name;
        for size in SIZES {
            for offset in OFFSETS {
                let left = signal(size.saturating_add(offset), sine_440());
                let right = signal(size.saturating_add(offset), sawtooth());
                let mut expected = vec![UNWRITTEN; size.saturating_mul(2).saturating_add(offset)];
                let mut actual = expected.clone();
                let ((_, left), (_, right)) = (left.split_at(offset), right.split_at(offset));
                let want = oracle::interleave_pair(left, right, expected.split_at_mut(offset).1);
                let got = (layout.interleave_pair)(left, right, actual.split_at_mut(offset).1);
                assert_eq!(got, want, "{name}: frames, size {size}, offset {offset}");
                assert_eq!(
                    bits(&actual),
                    bits(&expected),
                    "{name}: size {size}, offset {offset}"
                );
            }
        }
    }
}

#[kithara::test]
#[case::portable(pairs)]
#[case::accelerate(platform = apple, apple::pairs)]
fn deinterleave_pair_matches_the_oracle(#[case] rows: fn() -> Vec<Pairs>) {
    for layout in rows() {
        let name = layout.name;
        for size in SIZES {
            for offset in OFFSETS {
                let input = signal(size.saturating_mul(2).saturating_add(offset), sine_440());
                let input = input.split_at(offset).1;
                let plane = vec![UNWRITTEN; size.saturating_add(offset)];
                let (mut want, mut got) = ((plane.clone(), plane.clone()), (plane.clone(), plane));
                let want_frames = oracle::deinterleave_pair(
                    input,
                    want.0.split_at_mut(offset).1,
                    want.1.split_at_mut(offset).1,
                );
                let got_frames = (layout.deinterleave_pair)(
                    input,
                    got.0.split_at_mut(offset).1,
                    got.1.split_at_mut(offset).1,
                );
                assert_eq!(
                    got_frames, want_frames,
                    "{name}: frames, size {size}, offset {offset}"
                );
                assert_eq!(
                    bits(&got.0),
                    bits(&want.0),
                    "{name}: left, size {size}, offset {offset}"
                );
                assert_eq!(
                    bits(&got.1),
                    bits(&want.1),
                    "{name}: right, size {size}, offset {offset}"
                );
            }
        }
    }
}

/// `(l + r) · 0.5` bit for bit, the formula every analysis path used
/// before `downmix`; a `NaN` payload is the backend's to choose.
#[kithara::test]
#[case::portable(pairs)]
#[case::accelerate(platform = apple, apple::pairs)]
fn downmix_pair_matches_the_scalar_mean(#[case] rows: fn() -> Vec<Pairs>) {
    for layout in rows() {
        let name = layout.name;
        for size in SIZES {
            for offset in OFFSETS {
                let input = signal(
                    size.saturating_mul(2)
                        .saturating_add(offset)
                        .saturating_add(1),
                    sine_440(),
                );
                let input = input.split_at(offset).1;
                let mut mono = vec![UNWRITTEN; size.saturating_add(2)];
                assert_eq!(
                    (layout.downmix_pair)(input, &mut mono),
                    size,
                    "{name}: frames, size {size}, offset {offset}"
                );
                for (index, (got, [left, right])) in
                    mono.iter().zip(input.as_chunks::<2>().0).enumerate()
                {
                    assert!(
                        same(*got, (left + right) * 0.5),
                        "{name}: mean of {left} and {right} at {index}, size {size}, offset {offset}"
                    );
                }
                assert!(
                    mono.iter()
                        .skip(size)
                        .all(|value| value.to_bits() == UNWRITTEN.to_bits()),
                    "{name}: wrote past {size}, offset {offset}"
                );
            }
        }
    }
}

#[kithara::test]
fn scatter_and_gather_match_the_oracle() {
    const STRIDES: [usize; 5] = [1, 2, 3, 6, 9];

    for size in SIZES {
        for step in STRIDES {
            for channel in 0..step {
                let plane = signal(size, sawtooth());
                let mut want = vec![UNWRITTEN; size.saturating_mul(step)];
                let mut got = want.clone();
                let start = channel.min(want.len());
                let want_frames = oracle::scatter(&plane, want.split_at_mut(start).1, stride(step));
                let got_frames = strided::scatter(&plane, got.split_at_mut(start).1, stride(step));
                assert_eq!(
                    got_frames, want_frames,
                    "scatter frames, size {size}, stride {step}, channel {channel}"
                );
                assert_eq!(
                    bits(&got),
                    bits(&want),
                    "scatter, size {size}, stride {step}, channel {channel}"
                );

                let interleaved = want.split_at(start).1;
                let mut want_plane = vec![UNWRITTEN; size];
                let mut got_plane = want_plane.clone();
                let want_frames = oracle::gather(interleaved, stride(step), &mut want_plane);
                let got_frames = strided::gather(interleaved, stride(step), &mut got_plane);
                assert_eq!(
                    got_frames, want_frames,
                    "gather frames, size {size}, stride {step}, channel {channel}"
                );
                assert_eq!(
                    bits(&got_plane),
                    bits(&want_plane),
                    "gather, size {size}, stride {step}, channel {channel}"
                );
            }
        }
    }
}

#[kithara::test]
fn sanitize_matches_the_oracle_at_every_level() {
    let fallback: fn(&mut [f32]) = |samples| {
        dispatch!(Level::fallback(), simd => simd::sanitize_kernel(simd, samples));
    };
    for (name, sanitize) in route::table::sanitize::routes().chain([("fallback", fallback)]) {
        for size in SIZES {
            for offset in OFFSETS {
                let mut want = signal(size.saturating_add(offset), sine_440());
                let mut got = want.clone();
                oracle::sanitize(want.split_at_mut(offset).1);
                sanitize(got.split_at_mut(offset).1);
                assert_eq!(
                    bits(&got),
                    bits(&want),
                    "{name}: size {size}, offset {offset}"
                );
            }
        }
    }
}

#[kithara::test]
#[case::portable(pairs)]
#[case::accelerate(platform = apple, apple::pairs)]
fn a_short_side_bounds_every_pair_kernel(#[case] rows: fn() -> Vec<Pairs>) {
    for layout in rows() {
        let name = layout.name;
        let mut output = [UNWRITTEN; 7];
        assert_eq!(
            (layout.interleave_pair)(&[1.0, 2.0, 3.0, 4.0], &[-1.0, -2.0, -3.0], &mut output),
            3,
            "{name}"
        );
        assert_eq!(
            bits(&output),
            bits(&[1.0, -1.0, 2.0, -2.0, 3.0, -3.0, UNWRITTEN]),
            "{name}"
        );

        let (mut left, mut right) = ([UNWRITTEN; 4], [UNWRITTEN; 4]);
        assert_eq!(
            (layout.deinterleave_pair)(&[1.0, -1.0, 2.0, -2.0, 3.0], &mut left, &mut right),
            2,
            "{name}"
        );
        assert_eq!(
            bits(&left),
            bits(&[1.0, 2.0, UNWRITTEN, UNWRITTEN]),
            "{name}"
        );
        assert_eq!(
            bits(&right),
            bits(&[-1.0, -2.0, UNWRITTEN, UNWRITTEN]),
            "{name}"
        );

        let mut mono = [UNWRITTEN; 3];
        assert_eq!(
            (layout.downmix_pair)(&[1.0, 3.0, -2.0, 2.0, 5.0], &mut mono),
            2,
            "{name}"
        );
        assert_eq!(bits(&mono), bits(&[2.0, 0.0, UNWRITTEN]), "{name}");
        let mut mono = [UNWRITTEN; 1];
        assert_eq!(
            (layout.downmix_pair)(&[1.0, 3.0, 5.0, 7.0], &mut mono),
            1,
            "{name}"
        );
        assert_eq!(bits(&mono), bits(&[2.0]), "{name}");
    }
}

#[kithara::test]
fn a_short_side_bounds_the_strided_copies() {
    let mut output = [UNWRITTEN; 7];
    assert_eq!(
        strided::scatter(&[1.0, 2.0, 3.0, 4.0], &mut output, stride(3)),
        3
    );
    assert_eq!(
        bits(&output),
        bits(&[1.0, UNWRITTEN, UNWRITTEN, 2.0, UNWRITTEN, UNWRITTEN, 3.0])
    );

    let mut plane = [UNWRITTEN; 4];
    assert_eq!(
        strided::gather(&[1.0, 0.0, 0.0, 2.0, 0.0, 0.0, 3.0], stride(3), &mut plane),
        3
    );
    assert_eq!(bits(&plane), bits(&[1.0, 2.0, 3.0, UNWRITTEN]));
}

/// Scalar reference for the kernels: index arithmetic instead of lanes.
mod oracle {
    use std::num::NonZeroUsize;

    pub(super) fn interleave_pair(left: &[f32], right: &[f32], output: &mut [f32]) -> usize {
        let frames = left.len().min(right.len()).min(output.len() / 2);
        for ((pair, l), r) in output
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(left)
            .zip(right)
            .take(frames)
        {
            pair.copy_from_slice(&[*l, *r]);
        }
        frames
    }

    pub(super) fn deinterleave_pair(input: &[f32], left: &mut [f32], right: &mut [f32]) -> usize {
        let frames = (input.len() / 2).min(left.len()).min(right.len());
        for ((pair, l), r) in input
            .as_chunks::<2>()
            .0
            .iter()
            .zip(left.iter_mut())
            .zip(right.iter_mut())
            .take(frames)
        {
            [*l, *r] = *pair;
        }
        frames
    }

    pub(super) fn scatter(plane: &[f32], output: &mut [f32], stride: NonZeroUsize) -> usize {
        let frames = plane.len().min(output.len().div_ceil(stride.get()));
        for (frame, sample) in plane.iter().take(frames).enumerate() {
            if let Some(slot) = frame
                .checked_mul(stride.get())
                .and_then(|slot| output.get_mut(slot))
            {
                *slot = *sample;
            }
        }
        frames
    }

    pub(super) fn gather(input: &[f32], stride: NonZeroUsize, plane: &mut [f32]) -> usize {
        let frames = plane.len().min(input.len().div_ceil(stride.get()));
        for (frame, slot) in plane.iter_mut().take(frames).enumerate() {
            if let Some(sample) = frame
                .checked_mul(stride.get())
                .and_then(|slot| input.get(slot))
            {
                *slot = *sample;
            }
        }
        frames
    }

    pub(super) fn sanitize(samples: &mut [f32]) {
        for sample in samples {
            if !sample.is_finite() || sample.abs() < f32::MIN_POSITIVE {
                *sample = 0.0;
            }
        }
    }
}

/// Largest error of a cascade against the `f64` oracle, relative to the
/// oracle's peak: −100 dB.
const PARITY: f64 = 1.0e-5;

/// Section coefficients per half of the stream: the second half retunes.
fn halves(sections: usize) -> [Vec<[f32; 5]>; 2] {
    const CUTOFFS: [[f64; 4]; 2] = [
        [1_000.0, 2_000.0, 4_000.0, 8_000.0],
        [3_000.0, 5_000.0, 7_000.0, 9_000.0],
    ];

    CUTOFFS.map(|cutoffs| {
        cutoffs
            .iter()
            .take(sections)
            .map(|cutoff| {
                let Coefficients { a1, a2, b0, b1, b2 } = Coefficients::from_params(
                    Type::LowPass,
                    Hertz::from_hz(f64::from(RATE)).expect("positive rate"),
                    Hertz::from_hz(*cutoff).expect("positive cutoff"),
                    std::f64::consts::FRAC_1_SQRT_2,
                )
                .expect("valid low-pass");
                [b0, b1, b2, a1, a2].map(|value| value.to_f32().expect("coefficient fits f32"))
            })
            .collect()
    })
}

fn tones(channels: usize) -> Vec<Vec<f32>> {
    harmonics()
        .get(..channels)
        .expect("prepared channel extent")
        .iter()
        .map(|plane| plane.to_vec())
        .collect()
}

/// Direct form I in `f64` over the same `f32` coefficients.
fn oracle(input: &[Vec<f32>], halves: &[Vec<[f32; 5]>; 2]) -> Vec<Vec<f64>> {
    input
        .iter()
        .map(|plane| {
            let [first, second] = halves;
            let mut state = vec![[0.0_f64; 4]; first.len()];
            let half = plane.len().wrapping_div(2);
            plane
                .iter()
                .enumerate()
                .map(|(frame, sample)| {
                    let set = if frame < half { first } else { second };
                    set.iter().zip(state.iter_mut()).fold(
                        f64::from(*sample),
                        |x, (section, delay)| {
                            let [b0, b1, b2, a1, a2] = section.map(f64::from);
                            let [x1, x2, y1, y2] = *delay;
                            let y = b0.mul_add(
                                x,
                                b1.mul_add(x1, b2.mul_add(x2, (-a1).mul_add(y1, -a2 * y2))),
                            );
                            *delay = [x, x1, y, y1];
                            y
                        },
                    )
                })
                .collect()
        })
        .collect()
}

type RunCascade = fn(&mut [Vec<f32>], &[Vec<[f32; 5]>; 2]);

/// Drives a cascade through its whole interface the way glide does: a stale
/// state cleared by `reset`, then the second half on a twin that took over
/// the state and retuned.
macro_rules! handover_run {
    ($cascade:ty) => {
        |planes: &mut [Vec<f32>], halves: &[Vec<[f32; 5]>; 2]| {
            let channels = NonZeroUsize::new(planes.len()).expect("channels");
            let sections = NonZeroUsize::new(halves[0].len()).expect("sections");
            let mut cascade = <$cascade>::new(channels, sections).expect("cascade");
            let mut twin = <$cascade>::new(channels, sections).expect("cascade");
            let frames = planes.first().map_or(0, Vec::len);
            let half = frames.wrapping_div(2);
            for (section, coefficients) in halves[0].iter().enumerate() {
                cascade
                    .set_section(section, 0..channels.get(), *coefficients)
                    .expect("section");
            }
            cascade
                .process(&mut planes.to_vec(), 0..frames)
                .expect("shape matches");
            cascade.reset();
            cascade.process(planes, 0..half).expect("shape matches");
            twin.copy_state_from(&cascade).expect("same shape");
            for (section, coefficients) in halves[1].iter().enumerate() {
                twin.set_section(section, 0..channels.get(), *coefficients)
                    .expect("section");
            }
            twin.process(planes, half..frames).expect("shape matches");
        }
    };
}

/// Retunes the live state in place through the kernel at `Level::fallback()`.
fn portable_fallback_run(planes: &mut [Vec<f32>], halves: &[Vec<[f32; 5]>; 2]) {
    let channels = NonZeroUsize::new(planes.len()).expect("channels");
    let sections = NonZeroUsize::new(halves[0].len()).expect("sections");
    let mut cascade = cascade::core::Cascade::new(channels, sections).expect("cascade");
    let frames = planes.first().map_or(0, Vec::len);
    let half = frames.wrapping_div(2);
    for (range, set) in [(0..half, &halves[0]), (half..frames, &halves[1])] {
        for (section, coefficients) in set.iter().enumerate() {
            cascade
                .set_section(section, 0..channels.get(), *coefficients)
                .expect("section");
        }
        let mut refs: Vec<&mut [f32]> = planes.iter_mut().map(Vec::as_mut_slice).collect();
        dispatch!(Level::fallback(), simd => cascade::core::cascade_kernel(
            simd,
            &cascade.coefficients,
            &mut cascade.state,
            cascade.sections,
            &mut refs,
            range,
        ));
    }
}

fn cascade_runs() -> Vec<(&'static str, RunCascade)> {
    Vec::from([
        (
            "portable-native",
            handover_run!(cascade::core::Cascade) as RunCascade,
        ),
        ("portable-fallback", portable_fallback_run),
    ])
}

/// The Accelerate rows of each backend matrix; the backend exists only on Apple.
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple {
    use std::num::NonZeroUsize;

    use super::{Pairs, RunCascade};
    use crate::backend::accelerate;

    pub(super) fn pairs() -> Vec<Pairs> {
        Vec::from([Pairs {
            name: "accelerate",
            deinterleave_pair: accelerate::deinterleave_pair,
            downmix_pair: accelerate::downmix_pair,
            interleave_pair: accelerate::interleave_pair,
        }])
    }

    pub(super) fn cascade_runs() -> Vec<(&'static str, RunCascade)> {
        Vec::from([(
            "accelerate",
            handover_run!(accelerate::Cascade) as RunCascade,
        )])
    }
}

#[kithara::test]
#[case::portable(cascade_runs)]
#[case::accelerate(platform = apple, apple::cascade_runs)]
fn every_cascade_backend_tracks_the_f64_oracle_across_a_retune(
    #[case] rows: fn() -> Vec<(&'static str, RunCascade)>,
) {
    let runs = rows();
    for channels in [1_usize, 2, 8] {
        for sections in [1_usize, 4] {
            let halves = halves(sections);
            let input = tones(channels);
            let expected = oracle(&input, &halves);
            for (name, run) in &runs {
                let mut planes = input.clone();
                run(&mut planes, &halves);
                for (plane, reference) in planes.iter().zip(&expected) {
                    let peak = reference.iter().fold(0.0_f64, |peak, y| peak.max(y.abs()));
                    let worst = plane.iter().zip(reference).fold(0.0_f64, |worst, (y, r)| {
                        worst.max((f64::from(*y) - r).abs())
                    });
                    assert!(
                        worst <= PARITY * peak,
                        "{name}: {channels} ch × {sections} sections off by {worst} of {peak}"
                    );
                }
            }
        }
    }
}

type CascadeCall = fn(&mut cascade::core::Cascade, &mut [Vec<f32>], Range<usize>);

fn native_call(cascade: &mut cascade::core::Cascade, planes: &mut [Vec<f32>], range: Range<usize>) {
    cascade.process(planes, range).expect("shape matches");
}

fn fallback_call(
    cascade: &mut cascade::core::Cascade,
    planes: &mut [Vec<f32>],
    range: Range<usize>,
) {
    let mut refs: Vec<&mut [f32]> = planes.iter_mut().map(Vec::as_mut_slice).collect();
    dispatch!(Level::fallback(), simd => cascade::core::cascade_kernel(
        simd,
        &cascade.coefficients,
        &mut cascade.state,
        cascade.sections,
        &mut refs,
        range,
    ));
}

/// Channel 0 plays a tone while channel 1 rings out from one impulse through
/// glide's low-pass below unity (`0.9 · sr / 2`), eight frames per call.
#[kithara::test]
fn a_silent_channel_beside_a_playing_one_never_reaches_subnormals() {
    const CALL: usize = 8;
    const CALLS: usize = 1_024;
    let Coefficients { a1, a2, b0, b1, b2 } = Coefficients::from_params(
        Type::LowPass,
        Hertz::from_hz(f64::from(RATE)).expect("positive rate"),
        Hertz::from_hz(0.45 * f64::from(RATE)).expect("positive cutoff"),
        std::f64::consts::FRAC_1_SQRT_2,
    )
    .expect("valid low-pass");
    let section = [b0, b1, b2, a1, a2].map(|value| value.to_f32().expect("coefficient fits f32"));
    let runs: [(&str, CascadeCall); 2] = [
        ("portable-native", native_call),
        ("portable-fallback", fallback_call),
    ];
    for (name, call) in runs {
        let mut cascade = cascade::core::Cascade::new(stride(2), stride(1)).expect("cascade");
        cascade.set_section(0, 0..2, section).expect("section");
        assert_eq!(sine_440().len(), CALL.saturating_mul(CALLS));
        let subnormal: usize = sine_440()
            .as_chunks::<CALL>()
            .0
            .iter()
            .enumerate()
            .map(|(block, tone)| {
                let tone = tone.to_vec();
                let mut ring = vec![0.0; CALL];
                if let Some(first) = ring.first_mut().filter(|_| block == 0) {
                    *first = 1.0;
                }
                let mut planes = [tone, ring];
                call(&mut cascade, &mut planes, 0..CALL);
                let [_, ring] = &planes;
                ring.iter().filter(|sample| sample.is_subnormal()).count()
            })
            .sum();
        assert_eq!(
            subnormal, 0,
            "{name}: the silent channel rang in subnormals"
        );
    }
}

#[cfg(feature = "spectrum")]
type Multiply = fn(&[f32], &[f32], &mut [f32]) -> usize;
type SumSquares = fn(&[f32]) -> f32;
type WithScalars = fn(&mut [f32], f32, f32) -> usize;
type Sub = fn(&mut [f32], &[f32]) -> usize;
type ScaleAdd = fn(&[f32], f32, &mut [f32]) -> usize;
type MulAdd = fn(&[f32], &[f32], &mut [f32]) -> usize;
type Accumulate = fn(&[f32], &mut [f32]) -> usize;

/// One backend's element-wise kernels, so every check runs the same matrix
/// on each.
struct Vectors {
    name: &'static str,
    #[cfg(feature = "spectrum")]
    multiply: Multiply,
    sum_squares: SumSquares,
    affine: WithScalars,
    sub: Sub,
    scale_add: ScaleAdd,
    add: Accumulate,
}

fn vectors() -> Vec<Vectors> {
    #[cfg(feature = "spectrum")]
    let mut mults = route::table::multiply::routes();
    let mut rows: Vec<Vectors> = route::table::sum_squares::routes()
        .zip(route::table::affine::routes())
        .zip(route::table::sub::routes())
        .zip(route::table::scale_add::routes())
        .zip(route::table::add::routes())
        .map(
            |(((((name, sum_squares), (_, affine)), (_, sub)), (_, scale_add)), (_, add))| {
                Vectors {
                    name,
                    #[cfg(feature = "spectrum")]
                    multiply: mults.next().expect("matching multiply route").1,
                    sum_squares,
                    affine,
                    sub,
                    scale_add,
                    add,
                }
            },
        )
        .collect();
    rows.push(Vectors {
        name: "fallback",
        #[cfg(feature = "spectrum")]
        multiply: |a, b, output| {
            dispatch!(Level::fallback(), simd => super::portable::multiply_kernel(simd, a, b, output))
        },
        sum_squares: |samples| {
            dispatch!(Level::fallback(), simd => super::portable::sum_squares_kernel(simd, samples))
        },
        affine: |samples, scale, offset| {
            dispatch!(Level::fallback(), simd => super::portable::affine_kernel(simd, samples, scale, offset))
        },
        sub: |x, y| dispatch!(Level::fallback(), simd => super::portable::sub_kernel(simd, x, y)),
        scale_add: |x, gain, acc| {
            dispatch!(Level::fallback(), simd => super::portable::scale_add_kernel(simd, x, gain, acc))
        },
        add: |x, acc| dispatch!(Level::fallback(), simd => super::portable::add_kernel(simd, x, acc)),
    });
    rows
}

/// Measured ramp forms and the fallback parity reference.
fn ramps() -> impl Iterator<Item = (&'static str, WithScalars)> {
    let fallback: WithScalars = |output, start, step| dispatch!(Level::fallback(), simd => simd::ramp_kernel(simd, output, start, step));
    route::table::ramp::routes().chain([("fallback", fallback)])
}

/// Measured multiply-add forms and the fallback parity reference.
fn mul_adds() -> impl Iterator<Item = (&'static str, MulAdd)> {
    let fallback: MulAdd =
        |x, y, acc| dispatch!(Level::fallback(), simd => simd::mul_add_kernel(simd, x, y, acc));
    route::table::mul_add::routes().chain([("fallback", fallback)])
}

/// Equal bits, or both `NaN`: a `NaN` payload is the backend's to choose.
fn same(got: f32, want: f32) -> bool {
    got.to_bits() == want.to_bits() || (got.is_nan() && want.is_nan())
}

#[cfg(feature = "spectrum")]
#[kithara::test]
#[case::routed(vectors)]
fn multiply_matches_the_scalar_product_on_every_backend(#[case] rows: fn() -> Vec<Vectors>) {
    for row in rows() {
        let name = row.name;
        for size in SIZES {
            let a = signal(size, sine_440());
            let b = signal(size.saturating_add(1), sawtooth());
            let mut output = vec![UNWRITTEN; size.saturating_add(2)];
            assert_eq!(
                (row.multiply)(&a, &b, &mut output),
                size,
                "{name}: count at {size}"
            );
            for (index, ((got, x), y)) in output.iter().zip(&a).zip(&b).enumerate() {
                assert!(same(*got, x * y), "{name}: {x} · {y} at {index} of {size}");
            }
            assert!(
                output
                    .iter()
                    .skip(size)
                    .all(|value| value.to_bits() == UNWRITTEN.to_bits()),
                "{name}: wrote past {size}"
            );
        }
    }
}

/// `Σx²` within the reduction bound `N·ε·Σx²` of the `f64` sum (spec,
/// reduction level); a `NaN` or an infinity carries through.
#[kithara::test]
#[case::routed(vectors)]
fn sum_squares_tracks_the_f64_sum_on_every_backend(#[case] rows: fn() -> Vec<Vectors>) {
    for row in rows() {
        let name = row.name;
        for size in SIZES {
            let samples: Vec<f32> = signal(size.saturating_add(SPECIALS.len()), sine_440())
                .into_iter()
                .skip(SPECIALS.len())
                .collect();
            let want: f64 = samples.iter().map(|x| f64::from(*x) * f64::from(*x)).sum();
            let reach = size.to_f64().unwrap_or(f64::NAN) * f64::from(f32::EPSILON) * want;
            let got = (row.sum_squares)(&samples);
            assert!(
                (f64::from(got) - want).abs() <= reach,
                "{name}: {got}, f64 {want} at {size}"
            );
        }
        assert_eq!(
            (row.sum_squares)(&[]).to_bits(),
            0.0_f32.to_bits(),
            "{name}: an empty slice"
        );
        assert!(
            (row.sum_squares)(&[1.0, f32::NAN, 2.0]).is_nan(),
            "{name}: a NaN carries through"
        );
        assert_eq!(
            (row.sum_squares)(&[1.0, f32::NEG_INFINITY]).to_bits(),
            f32::INFINITY.to_bits(),
            "{name}: an infinity carries through"
        );
    }
}

/// Largest interpolation error against the `f64` oracle, relative to the
/// window peak: four `f32` epsilons.
const INTERP_PARITY: f64 = 4.768_371_582_031_25e-7;
const INTERP_METHODS: [Interpolation; 4] = [
    Interpolation::Linear,
    Interpolation::Quadratic,
    Interpolation::Hermite,
    Interpolation::Watte,
];

type Interp = fn(Interpolation, &[f32], &[f32], &mut [f32]) -> Result<usize, InterpError>;

/// The textbook formulas in `f64` over the same `f32` samples and positions.
fn interp_oracle(method: Interpolation, window: &[f32], position: f32) -> f64 {
    let p = f64::from(position);
    let base = p.floor();
    let x = p - base;
    let [ym1, y0, y1, y2] = [-1.0, 0.0, 1.0, 2.0].map(|offset: f64| {
        (base + offset)
            .to_usize()
            .and_then(|index| window.get(index))
            .map_or(0.0, |sample| f64::from(*sample))
    });
    match method {
        Interpolation::Linear => (y1 - y0).mul_add(x, y0),
        Interpolation::Quadratic => {
            let slope = 0.5 * (y1 - ym1);
            let curve = 0.5 * (y1 - 2.0 * y0 + ym1);
            curve.mul_add(x, slope).mul_add(x, y0)
        }
        Interpolation::Hermite => {
            let c1 = 0.5 * (y1 - ym1);
            let c2 = ym1 - 2.5 * y0 + 2.0 * y1 - 0.5 * y2;
            let c3 = 1.5 * (y0 - y1) + 0.5 * (y2 - ym1);
            c3.mul_add(x, c2).mul_add(x, c1).mul_add(x, y0)
        }
        Interpolation::Watte => {
            let outer = ym1 + y2;
            let c1 = 1.5 * y1 - 0.5 * (y0 + outer);
            let c2 = 0.5 * (outer - y0 - y1);
            c2.mul_add(x, c1).mul_add(x, y0)
        }
    }
}

#[kithara::test]
fn every_interpolation_backend_tracks_the_f64_oracle() {
    const INTERP_WINDOW: u16 = 257;
    const INTERP_POSITIONS: u16 = 1_000;

    let backends: Vec<(&str, Interp)> = route::table::interpolate::routes().collect();
    let window: Vec<f32> = signal(
        usize::from(INTERP_WINDOW).saturating_add(SPECIALS.len()),
        sine_440(),
    )
    .into_iter()
    .skip(SPECIALS.len())
    .collect();
    let peak = window
        .iter()
        .fold(0.0_f64, |peak, sample| peak.max(f64::from(sample.abs())));
    for method in INTERP_METHODS {
        let (before, after) = method.padding();
        let low = f64::from(before);
        let span = f64::from(INTERP_WINDOW) - f64::from(after) - low;
        let positions: Vec<f32> = (0..INTERP_POSITIONS)
            .filter_map(|step| {
                (f64::from(step) / f64::from(INTERP_POSITIONS))
                    .mul_add(span, low)
                    .to_f32()
            })
            .collect();
        for (name, run) in &backends {
            let mut output = vec![UNWRITTEN; positions.len()];
            assert_eq!(
                run(method, &window, &positions, &mut output),
                Ok(positions.len()),
                "{name}: {method:?}"
            );
            let worst = positions
                .iter()
                .zip(&output)
                .fold(0.0_f64, |worst, (position, sample)| {
                    worst
                        .max((f64::from(*sample) - interp_oracle(method, &window, *position)).abs())
                });
            assert!(
                worst <= INTERP_PARITY * peak,
                "{name}: {method:?} off by {worst} of {peak}"
            );
        }
    }
}

/// Neighbours of opposite sign cancel in the Catmull-Rom coefficients; `f32`
/// arithmetic there loses more than the four epsilons the contract allows.
const CANCELLING_WINDOW: [f32; 4] = [-0.573_767_2, 0.718_489_6, -0.533_961_2, 0.338_097_85];

#[kithara::test]
fn every_interpolation_backend_rounds_once_on_a_cancelling_window() {
    const CANCELLING_POSITION: f32 = 1.947_738_2;

    let backends: Vec<(&str, Interp)> = route::table::interpolate::routes().collect();
    let peak = CANCELLING_WINDOW
        .iter()
        .fold(0.0_f64, |peak, sample| peak.max(f64::from(sample.abs())));
    for method in INTERP_METHODS {
        let (before, _) = method.padding();
        let positions = [f32::from(before), CANCELLING_POSITION];
        for (name, run) in &backends {
            let mut output = [UNWRITTEN; 2];
            assert_eq!(
                run(method, &CANCELLING_WINDOW, &positions, &mut output),
                Ok(positions.len()),
                "{name}: {method:?}"
            );
            for (position, sample) in positions.iter().zip(output) {
                let error = (f64::from(sample)
                    - interp_oracle(method, &CANCELLING_WINDOW, *position))
                .abs();
                assert!(
                    error <= INTERP_PARITY * peak,
                    "{name}: {method:?} at {position} off by {error} of {peak}"
                );
            }
        }
    }
}

/// `got` within `ulps` steps of the exact `want`, or both `NaN`.
fn within_ulps(got: f32, want: f64, ulps: usize) -> bool {
    let (mut low, mut high) = (got, got);
    for _ in 0..ulps {
        (low, high) = (low.next_down(), high.next_up());
    }
    (got.is_nan() && want.is_nan()) || (f64::from(low)..=f64::from(high)).contains(&want)
}

/// `values` with the special-value table shifted by one slot, so a binary
/// kernel meets every special against its neighbour, not against itself.
fn shifted(mut values: Vec<f32>) -> Vec<f32> {
    let shift = values.len().min(1);
    values.rotate_left(shift);
    values
}

/// `size` signal slots followed by two `UNWRITTEN` slots, so a kernel
/// that writes past its prefix shows.
fn padded_signal(size: usize, prepared: &[f32]) -> Vec<f32> {
    let mut values = signal(size, prepared);
    values.extend([UNWRITTEN; 2]);
    values
}

/// Asserts the returned count, every value of the prefix through `holds`,
/// and the untouched slots past it.
fn assert_prefix(
    context: &str,
    count: usize,
    output: &[f32],
    size: usize,
    holds: impl Fn(usize, f32) -> bool,
) {
    assert_eq!(count, size, "{context}: count");
    let (head, tail) = output.split_at(size);
    for (index, got) in head.iter().enumerate() {
        assert!(holds(index, *got), "{context}: {got} at {index}");
    }
    assert!(
        tail.iter()
            .all(|value| value.to_bits() == UNWRITTEN.to_bits()),
        "{context}: wrote past {size}"
    );
}

fn float(value: usize) -> f32 {
    value.to_f32().expect("test indices are finite")
}

type RatePositions = fn(RateRamp, f64, f64, &mut [f32]) -> usize;

fn rate_ramp_positions() -> impl Iterator<Item = (&'static str, RatePositions)> {
    let fallback: RatePositions = |ramp, start, end, output| dispatch!(Level::fallback(), simd => crate::backend::curve::ramp::positions_kernel(simd, ramp, start, end, output));
    route::table::rate_ramp_positions::routes().chain([("fallback", fallback)])
}

fn pin_rate_ramp_route(
    name: &str,
    run: RatePositions,
    ramp: RateRamp,
    start: f64,
    end: f64,
    want: usize,
    expected: &[f32],
) {
    let len = expected.len();
    let mut actual = vec![UNWRITTEN; len.saturating_add(2)];
    let got = run(
        ramp,
        start,
        end,
        actual.get_mut(..len).expect("prepared prefix"),
    );
    assert_eq!(got, want, "{name}: count len={len} start={start} end={end}");
    assert_eq!(
        bits(actual.get(..len).expect("prepared prefix")),
        bits(expected),
        "{name}: bits len={len} start={start} end={end}"
    );
    assert!(
        actual
            .iter()
            .skip(got)
            .all(|value| value.to_bits() == UNWRITTEN.to_bits()),
        "{name}: suffix len={len}"
    );
}

/// Same-host SIMD, scalar, and fallback forms keep the positions prefix contract.
#[kithara::test]
fn rate_ramp_positions_match_every_backend() {
    const LENGTHS: [usize; 14] = [0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 64, 129];
    let rise = RateRamp::new(1.0, 1.5, NonZeroU32::MIN.saturating_add(23));
    let fall = RateRamp::new(1.5, 1.0, NonZeroU32::MIN.saturating_add(6));
    let ramps = [
        RateRamp::hold(1.25),
        RateRamp::hold(0.0),
        RateRamp::hold(-0.5),
        RateRamp::hold(f64::NAN),
        RateRamp::hold(f64::INFINITY),
        RateRamp::hold(f64::NEG_INFINITY),
        rise,
        fall,
        RateRamp::new(f64::NAN, 1.0, NonZeroU32::MIN.saturating_add(2)),
        RateRamp::new(1.0, 0.0, NonZeroU32::MIN),
        rise.after(24),
    ];
    let bounds = [
        (0.0, 8.0),
        (0.0, 0.0),
        (-0.0, 0.0),
        (1.0e7, 1.0e7 + 32.0),
        (1.0e300, f64::INFINITY),
        (f64::from(f32::MAX) - 1.0, f64::INFINITY),
    ];
    let fallback: RatePositions = |ramp, start, end, output| dispatch!(Level::fallback(), simd => crate::backend::curve::ramp::positions_kernel(simd, ramp, start, end, output));
    for ramp in ramps {
        for len in LENGTHS {
            for (start, end) in bounds {
                let mut expected = vec![UNWRITTEN; len];
                let want = fallback(ramp, start, end, &mut expected);
                for (name, run) in rate_ramp_positions() {
                    pin_rate_ramp_route(name, run, ramp, start, end, want, &expected);
                }
            }
        }
    }
    for ramp in [RateRamp::hold(1.25), rise, fall, rise.after(24)] {
        for len in [16_usize, 17, 32] {
            for k in 0..16_usize {
                let end = ramp.offset(k);
                let mut expected = vec![UNWRITTEN; len];
                let want = fallback(ramp, 0.0, end, &mut expected);
                assert_eq!(want, k, "fallback first-failure lane {k} of {len}");
                for (name, run) in rate_ramp_positions() {
                    pin_rate_ramp_route(name, run, ramp, 0.0, end, want, &expected);
                }
            }
        }
    }
}

/// Integer ramps are exact at every level, from every special start.
#[kithara::test]
fn ramp_counts_exactly_at_every_level() {
    for (name, ramp) in ramps() {
        for start in SPECIALS.into_iter().chain([5.0, -7.0]) {
            for step in [1.0, -3.0] {
                for size in SIZES {
                    for offset in OFFSETS {
                        let mut output =
                            vec![UNWRITTEN; size.saturating_add(offset).saturating_add(2)];
                        let region = output.split_at_mut(offset).1;
                        let (head, _) = region.split_at_mut(size);
                        let count = ramp(head, start, step);
                        assert_prefix(
                            &format!("{name}: {start} by {step}, size {size}, offset {offset}"),
                            count,
                            region,
                            size,
                            |slot, got| same(got, start + float(slot) * step),
                        );
                    }
                }
            }
        }
    }
}

#[kithara::test]
fn div_matches_ieee_division_at_every_level() {
    let fallback = |samples: &mut [f32], divisor: f32| dispatch!(Level::fallback(), simd => simd::div_kernel(simd, samples, divisor));
    for (name, div) in
        route::table::div::routes().chain([("fallback", fallback as fn(&mut [f32], f32) -> usize)])
    {
        for divisor in [3.0, -0.7].into_iter().chain(SPECIALS) {
            for size in SIZES {
                for offset in OFFSETS {
                    let input = padded_signal(size.saturating_add(offset), sine_440());
                    let mut output = input.clone();
                    let region = output.split_at_mut(offset).1;
                    let count = div(region.split_at_mut(size).0, divisor);
                    let input = input.split_at(offset).1;
                    assert_prefix(
                        &format!("{name}: / {divisor}, size {size}, offset {offset}"),
                        count,
                        region,
                        size,
                        |slot, got| input.get(slot).is_some_and(|x| same(got, x / divisor)),
                    );
                }
            }
        }
    }
}

#[kithara::test]
fn routed_vector_forms_keep_bits_and_untouched_tails() {
    for frames in [0_usize, 1, 3, 7, 31, 128, 129, 512, 513] {
        let input: Vec<_> = SPECIALS.into_iter().cycle().take(frames).collect();
        let seed: Vec<_> = input.iter().copied().chain([UNWRITTEN; 3]).collect();
        let mut expected = seed.clone();
        simd::ramp(expected.split_at_mut(frames).0, -0.0, 0.125);
        for (name, kernel) in route::table::ramp::routes() {
            let mut actual = seed.clone();
            assert_eq!(kernel(actual.split_at_mut(frames).0, -0.0, 0.125), frames);
            assert!(
                actual
                    .iter()
                    .zip(&expected)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "ramp {name}"
            );
        }

        let mut expected = seed.clone();
        simd::div(expected.split_at_mut(frames).0, 3.0);
        for (name, kernel) in route::table::div::routes() {
            let mut actual = seed.clone();
            assert_eq!(kernel(actual.split_at_mut(frames).0, 3.0), frames);
            assert!(
                actual
                    .iter()
                    .zip(&expected)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "div {name}"
            );
        }

        let short = input.split_at(frames.saturating_sub(1)).0;
        let mut expected = seed.clone();
        let count = simd::mul_add(&input, short, &mut expected);
        for (name, kernel) in route::table::mul_add::routes() {
            let mut actual = seed.clone();
            assert_eq!(kernel(&input, short, &mut actual), count);
            assert!(
                actual
                    .iter()
                    .zip(&expected)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "mul_add {name}"
            );
        }
    }
}

#[kithara::test]
#[case::routed(vectors)]
fn affine_rounds_within_one_ulp_on_every_backend(#[case] rows: fn() -> Vec<Vectors>) {
    for row in rows() {
        let name = row.name;
        for (scale, offset_value) in [(0.75, -0.25), (-3.0, 0.5)] {
            for size in SIZES {
                for offset in OFFSETS {
                    let input = padded_signal(size.saturating_add(offset), sine_440());
                    let mut output = input.clone();
                    let region = output.split_at_mut(offset).1;
                    let count = (row.affine)(region.split_at_mut(size).0, scale, offset_value);
                    let input = input.split_at(offset).1;
                    assert_prefix(
                        &format!("{name}: *{scale} + {offset_value}, size {size}, offset {offset}"),
                        count,
                        region,
                        size,
                        |slot, got| {
                            input.get(slot).is_some_and(|x| {
                                let exact = f64::from(*x)
                                    .mul_add(f64::from(scale), f64::from(offset_value));
                                within_ulps(got, exact, 1)
                            })
                        },
                    );
                }
            }
        }
    }
}

#[kithara::test]
#[case::routed(vectors)]
fn sub_rounds_within_one_ulp_on_every_backend(#[case] rows: fn() -> Vec<Vectors>) {
    for row in rows() {
        let name = row.name;
        for size in SIZES {
            for offset in OFFSETS {
                let x = padded_signal(size.saturating_add(offset), sine_440());
                let y = shifted(signal(size.saturating_add(offset), sawtooth()));
                let mut output = x.clone();
                let region = output.split_at_mut(offset).1;
                let count = (row.sub)(region, y.split_at(offset).1);
                let (x, y) = (x.split_at(offset).1, y.split_at(offset).1);
                assert_prefix(
                    &format!("{name}: size {size}, offset {offset}"),
                    count,
                    region,
                    size,
                    |slot, got| {
                        let (Some(x), Some(y)) = (x.get(slot), y.get(slot)) else {
                            return false;
                        };
                        within_ulps(got, f64::from(*x) - f64::from(*y), 1)
                    },
                );
            }
        }
    }
}

#[kithara::test]
#[case::routed(vectors)]
fn scale_add_rounds_within_one_ulp_on_every_backend(#[case] rows: fn() -> Vec<Vectors>) {
    for row in rows() {
        let name = row.name;
        for gain in [0.7, -1.5] {
            for size in SIZES {
                for offset in OFFSETS {
                    let x = shifted(signal(size.saturating_add(offset), sine_440()));
                    let acc = padded_signal(size.saturating_add(offset), sawtooth());
                    let mut output = acc.clone();
                    let region = output.split_at_mut(offset).1;
                    let count = (row.scale_add)(x.split_at(offset).1, gain, region);
                    let (x, acc) = (x.split_at(offset).1, acc.split_at(offset).1);
                    assert_prefix(
                        &format!("{name}: *{gain}, size {size}, offset {offset}"),
                        count,
                        region,
                        size,
                        |slot, got| {
                            let (Some(x), Some(acc)) = (x.get(slot), acc.get(slot)) else {
                                return false;
                            };
                            within_ulps(
                                got,
                                f64::from(*x).mul_add(f64::from(gain), f64::from(*acc)),
                                1,
                            )
                        },
                    );
                }
            }
        }
    }
}

#[kithara::test]
fn mul_add_rounds_within_one_ulp_at_every_level() {
    let descending: Vec<_> = (0..sawtooth().len())
        .map(|frame| f32::from(Wave::SawtoothDescending.sample(frame, RATE)) / 32_768.0)
        .collect();
    for (name, mul_add) in mul_adds() {
        for size in SIZES {
            for offset in OFFSETS {
                let x = signal(size.saturating_add(offset), sine_440());
                let y = shifted(signal(
                    size.saturating_add(offset).saturating_add(1),
                    &descending,
                ));
                let acc = padded_signal(size.saturating_add(offset), sawtooth());
                let mut output = acc.clone();
                let region = output.split_at_mut(offset).1;
                let count = mul_add(x.split_at(offset).1, y.split_at(offset).1, region);
                let (x, y, acc) = (
                    x.split_at(offset).1,
                    y.split_at(offset).1,
                    acc.split_at(offset).1,
                );
                assert_prefix(
                    &format!("{name}: size {size}, offset {offset}"),
                    count,
                    region,
                    size,
                    |slot, got| {
                        let (Some(x), Some(y), Some(acc)) =
                            (x.get(slot), y.get(slot), acc.get(slot))
                        else {
                            return false;
                        };
                        within_ulps(
                            got,
                            f64::from(*x).mul_add(f64::from(*y), f64::from(*acc)),
                            1,
                        )
                    },
                );
            }
        }
    }
}

#[kithara::test]
#[case::routed(vectors)]
fn every_multiply_add_rounds_once_on_a_cancelling_triple(#[case] rows: fn() -> Vec<Vectors>) {
    /// `(1 + 2^-12)*(1 + 2^-12) - (1 + 2^-11)` is exactly 2^-24, but the product
    /// rounded alone cancels to `0.0`: a kernel that rounds the product before
    /// the add loses the whole result.
    const CANCELLING_TRIPLE: [f32; 3] = [1.000_244_1, 1.000_244_1, -1.000_488_3];

    let [x, y, acc] = CANCELLING_TRIPLE;
    let exact = f64::from(x).mul_add(f64::from(y), f64::from(acc));
    let assert_rounds_once = |context: &str, output: &[f32]| {
        for (index, got) in output.iter().enumerate() {
            assert!(within_ulps(*got, exact, 1), "{context}: {got} at {index}");
        }
    };
    for size in SIZES {
        for row in rows() {
            let name = row.name;
            let mut affine = vec![x; size];
            (row.affine)(&mut affine, y, acc);
            assert_rounds_once(&format!("{name}: affine, size {size}"), &affine);
            let mut scale_add = vec![acc; size];
            (row.scale_add)(&vec![x; size], y, &mut scale_add);
            assert_rounds_once(&format!("{name}: scale_add, size {size}"), &scale_add);
        }
        for (name, mul_add) in mul_adds() {
            let mut output = vec![acc; size];
            mul_add(&vec![x; size], &vec![y; size], &mut output);
            assert_rounds_once(&format!("{name}: mul_add, size {size}"), &output);
        }
    }
}

#[kithara::test]
#[case::routed(vectors)]
fn add_rounds_within_one_ulp_on_every_backend(#[case] rows: fn() -> Vec<Vectors>) {
    for row in rows() {
        let name = row.name;
        for size in SIZES {
            for offset in OFFSETS {
                let x = shifted(signal(size.saturating_add(offset), sine_440()));
                let acc = padded_signal(size.saturating_add(offset), sawtooth());
                let mut output = acc.clone();
                let region = output.split_at_mut(offset).1;
                let count = (row.add)(x.split_at(offset).1, region);
                let (x, acc) = (x.split_at(offset).1, acc.split_at(offset).1);
                assert_prefix(
                    &format!("{name}: size {size}, offset {offset}"),
                    count,
                    region,
                    size,
                    |slot, got| {
                        let (Some(x), Some(acc)) = (x.get(slot), acc.get(slot)) else {
                            return false;
                        };
                        within_ulps(got, f64::from(*acc) + f64::from(*x), 1)
                    },
                );
            }
        }
    }
}

type Crossfade = fn(&[f32], &mut [f32], NonZeroUsize, usize, usize) -> usize;

fn crossfades() -> Vec<(&'static str, Crossfade)> {
    let fallback: Crossfade = |old, output, channels, first, frames| dispatch!(Level::fallback(), simd => simd::crossfade_linear_kernel(simd, old, output, channels, first, frames));
    route::table::crossfade_linear::routes()
        .chain([("fallback", fallback)])
        .collect()
}

#[kithara::test]
fn crossfade_linear_preserves_identity_and_integer_frame_gains() {
    let u32_edge = usize::try_from(u32::MAX).expect("u32 fits usize");
    for (name, crossfade) in crossfades() {
        for size in SIZES {
            for offset in OFFSETS {
                for channels in [
                    stride(1),
                    stride(2),
                    stride(3),
                    stride(4),
                    stride(5),
                    stride(6),
                    stride(8),
                    stride(16),
                ] {
                    for first in [
                        0,
                        1,
                        (1 << 24) - 3,
                        (1 << 24) + 1,
                        (1 << 31) + 1,
                        u32_edge.saturating_sub(1024),
                        u32_edge.saturating_sub(3),
                        u32_edge.saturating_add(1),
                        usize::MAX,
                    ] {
                        let frames = (1 << 24) + 137;
                        let count = size / channels;
                        let len = count.saturating_mul(channels.get());
                        for shared in [false, true] {
                            let old = signal(size.saturating_add(offset), sine_440());
                            let old = old.split_at(offset).1;
                            let input = if shared {
                                old.to_vec()
                            } else {
                                shifted(old.to_vec())
                            };
                            let mut output = vec![UNWRITTEN; offset];
                            output.extend_from_slice(&input);
                            output.extend([UNWRITTEN; 2]);
                            let written = crossfade(
                                old,
                                output.split_at_mut(offset).1,
                                channels,
                                first,
                                frames,
                            );
                            assert_eq!(written, count, "{name}, size={size}, channels={channels}");
                            let (prefix, output) = output.split_at(offset);
                            let (signal, suffix) = output.split_at(size);
                            let (processed, remainder) = signal.split_at(len);
                            assert!(prefix.iter().all(|x| x.to_bits() == UNWRITTEN.to_bits()));
                            assert_eq!(
                                bits(remainder),
                                bits(input.get(len..).expect("input tail"))
                            );
                            assert!(suffix.iter().all(|x| x.to_bits() == UNWRITTEN.to_bits()));
                            for (index, ((&got, &old), &incoming)) in
                                processed.iter().zip(old).zip(&input).enumerate()
                            {
                                if old.to_bits() == incoming.to_bits() {
                                    assert_eq!(
                                        got.to_bits(),
                                        incoming.to_bits(),
                                        "{name}: mask at {index}"
                                    );
                                } else {
                                    let numerator = u128::try_from(first)
                                        .expect("usize fits u128")
                                        .checked_add(
                                            u128::try_from(index / channels)
                                                .expect("frame fits u128"),
                                        )
                                        .expect("two usize values fit u128");
                                    let gain =
                                        numerator.to_f32().expect("sum is finite") / float(frames);
                                    let expected = old.mul_add(1.0 - gain, incoming * gain);
                                    assert!(
                                        same(got, expected),
                                        "{name}: law at {index}, got={got}, expected={expected}"
                                    );
                                }
                            }
                            let mut split = input.clone();
                            let split_at = (count / 2).saturating_mul(channels.get());
                            let (head, tail) = split.split_at_mut(split_at);
                            let (old_head, old_tail) = old.split_at(split_at);
                            crossfade(old_head, head, channels, first, frames);
                            if let Some(next) = first.checked_add(split_at / channels) {
                                crossfade(old_tail, tail, channels, next, frames);
                                assert_eq!(
                                    bits(split.get(..len).expect("processed split")),
                                    bits(processed),
                                    "{name}: split"
                                );
                            }
                        }
                        let mut gains = vec![1.0; size.saturating_add(2)];
                        crossfade(&vec![0.0; size], &mut gains, channels, first, frames);
                        for (index, &gain) in gains.iter().take(len).enumerate() {
                            let numerator = u128::try_from(first)
                                .expect("usize fits u128")
                                .checked_add(
                                    u128::try_from(index / channels).expect("frame fits u128"),
                                )
                                .expect("two usize values fit u128");
                            assert_eq!(
                                gain.to_bits(),
                                (numerator.to_f32().expect("finite") / float(frames)).to_bits(),
                                "{name}: gain at {index}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// A target shorter than its inputs bounds the prefix on every backend.
#[kithara::test]
#[case::routed(vectors)]
fn a_short_target_bounds_every_elementwise_kernel(#[case] rows: fn() -> Vec<Vectors>) {
    let input = signal(9, sine_440());
    for row in rows() {
        let name = row.name;
        let mut target = [0.0_f32; 5];
        assert_eq!((row.sub)(&mut target, &input), 5, "{name}: sub");
        assert_eq!(
            (row.scale_add)(&input, 0.5, &mut target),
            5,
            "{name}: scale_add"
        );
        assert_eq!((row.add)(&input, &mut target), 5, "{name}: add");
    }
    for (name, mul_add) in mul_adds() {
        let mut target = [0.0_f32; 5];
        assert_eq!(mul_add(&input, &input, &mut target), 5, "{name}: mul_add");
    }
    for (name, crossfade) in crossfades() {
        let mut target = [0.0_f32; 5];
        assert_eq!(
            crossfade(&input, &mut target, stride(2), 1, 7),
            2,
            "{name}: short output"
        );
        let mut target = [0.25_f32; 9];
        assert_eq!(
            crossfade(
                input.get(..5).expect("short input"),
                &mut target,
                stride(2),
                1,
                7
            ),
            2,
            "{name}: short outgoing"
        );
        assert_eq!(target[4..], [0.25; 5]);
    }
}

/// Edges first, then a band just below the incoming edge where the cosine
/// side tends to zero, then an even grid over `[-1/8, 9/8]`.
fn fade_positions() -> Vec<f32> {
    const GRID: u16 = 4_096;
    let start = 0.000_01_f32;
    let end = 0.999_99_f32;
    let edges = [
        0.0,
        -0.0,
        start,
        start.next_up(),
        start.next_down(),
        end,
        end.next_down(),
        end.next_up(),
        1.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];
    let band = core::iter::successors(Some(end.next_down()), |u: &f32| {
        Some(u.next_down()).filter(|u| *u > 0.999_98)
    });
    let grid = (0..=GRID).map(|step| (f32::from(step) / f32::from(GRID)).mul_add(1.25, -0.125));
    edges.into_iter().chain(band).chain(grid).collect()
}

/// `(outgoing, incoming)` of `curve` at `u` in `f64`, at the angle firewheel
/// rounds to `f32`.
fn exact_gains(curve: FadeCurve, u: f32) -> (f64, f64) {
    let angle = f64::from(core::f32::consts::FRAC_PI_2 * u);
    let u = f64::from(u);
    match curve {
        FadeCurve::EqualPower3dB => (angle.cos(), angle.sin()),
        FadeCurve::EqualPower6dB => (angle.cos().powi(2), angle.sin().powi(2)),
        FadeCurve::SquareRoot => ((1.0 - u).sqrt(), u.sqrt()),
        FadeCurve::Linear => (1.0 - u, u),
    }
}

/// Whether `got` is the outgoing (or incoming) gain of `curve` at `u`:
/// exact at the edges, within the curve's level between them.
fn gain_holds(curve: FadeCurve, outgoing: bool, u: f32, got: f32) -> bool {
    // At an edge, whether this side is the one at full level.
    let full = if u <= 0.000_01 {
        Some(outgoing)
    } else if u >= 0.999_99 {
        Some(!outgoing)
    } else {
        None
    };
    full.map_or_else(
        || {
            let (from, to) = exact_gains(curve, u);
            within_ulps(got, if outgoing { from } else { to }, gain_ulps(curve))
        },
        |full| got.to_bits() == f32::from(u8::from(full)).to_bits(),
    )
}

/// The spec's precision level per curve: 2 ulp for sin/cos, 1 for the rest.
fn gain_ulps(curve: FadeCurve) -> usize {
    match curve {
        FadeCurve::EqualPower3dB | FadeCurve::EqualPower6dB => 2,
        FadeCurve::SquareRoot | FadeCurve::Linear => 1,
    }
}

#[kithara::test]
fn in_place_product_preserves_ieee_prefixes_at_every_level() {
    type Product = fn(&mut [f32], &[f32]) -> usize;
    let fallback: Product = |samples, gains| dispatch!(Level::fallback(), simd => super::portable::multiply_in_place_kernel(simd, samples, gains));
    let products: Vec<(&str, Product)> = route::table::multiply_in_place::routes()
        .chain([("fallback", fallback)])
        .collect();
    for (name, product) in products {
        for size in SIZES {
            for offset in OFFSETS {
                for gain in SPECIALS.into_iter().chain([1.0, -0.7, 1.000_000_1]) {
                    let input = padded_signal(size.saturating_add(offset), sine_440());
                    for shorter in [false, true] {
                        let count = if shorter {
                            size.saturating_sub(1)
                        } else {
                            size
                        };
                        let gains = vec![gain; count];
                        let mut actual = input.clone();
                        assert_eq!(
                            product(actual.split_at_mut(offset).1, &gains),
                            count,
                            "{name}: short side controls the FFI count"
                        );
                        for (index, (&got, &original)) in actual.iter().zip(&input).enumerate() {
                            if (offset..offset.checked_add(count).unwrap()).contains(&index) {
                                assert!(same(got, original * gain), "{name}: {index}, gain {gain}");
                            } else {
                                assert_eq!(
                                    got.to_bits(),
                                    original.to_bits(),
                                    "{name}: tail {index}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

type Gains = fn(FadeCurve, &[f32], &mut [f32], &mut [f32]) -> usize;

#[kithara::test]
fn fade_gains_track_the_f64_curves_at_every_level() {
    const CURVES: [FadeCurve; 4] = [
        FadeCurve::EqualPower3dB,
        FadeCurve::EqualPower6dB,
        FadeCurve::SquareRoot,
        FadeCurve::Linear,
    ];

    let fallback: Gains = |curve, positions, outgoing, incoming| dispatch!(Level::fallback(), simd => fade::gains_kernel(simd, curve, positions, outgoing, incoming));
    let positions = fade_positions();
    for (name, gains) in route::table::fade_gains::routes().chain([("fallback", fallback)]) {
        for curve in CURVES {
            for size in SIZES.into_iter().chain([positions.len()]) {
                for offset in OFFSETS {
                    let Some(window) = positions.get(offset..offset.saturating_add(size)) else {
                        continue;
                    };
                    let mut outgoing = vec![UNWRITTEN; size.saturating_add(2)];
                    let mut incoming = outgoing.clone();
                    let count = gains(curve, window, &mut outgoing, &mut incoming);
                    let context = format!("{name}: {curve:?}, size {size}, offset {offset}");
                    for (side, output) in [(true, &outgoing), (false, &incoming)] {
                        assert_prefix(
                            &format!("{context}, outgoing {side}"),
                            count,
                            output,
                            size,
                            |slot, got| {
                                window
                                    .get(slot)
                                    .is_some_and(|u| gain_holds(curve, side, *u, got))
                            },
                        );
                    }
                }
            }
        }
        let mut short = [UNWRITTEN; 3];
        assert_eq!(
            gains(
                FadeCurve::Linear,
                &positions,
                &mut [UNWRITTEN; 8],
                &mut short
            ),
            3,
            "{name}: the shortest side bounds the prefix"
        );
    }
}

#[kithara::test]
fn native_and_fallback_interpolation_keep_scalar_order_and_endpoints() {
    let positions = [
        -f64::INFINITY,
        -1.0,
        -0.0,
        0.0,
        1.0 / 6.0,
        0.25,
        0.5,
        0.75,
        0.9,
        1.0_f64.next_down(),
        1.0,
        1.0_f64.next_up(),
        2.0,
        f64::INFINITY,
    ];
    for shape in [
        Progression::Hold,
        Progression::Linear,
        Progression::Cubic {
            first: 0.0,
            second: 1.0,
        },
        Progression::Cubic {
            first: 0.2,
            second: 0.6,
        },
    ] {
        let routes: Vec<_> = match shape {
            Progression::Hold => route::table::parameter_hold::routes().collect(),
            Progression::Linear => route::table::parameter_linear::routes().collect(),
            Progression::Cubic { .. } => Vec::new(),
        };
        for endpoints in [
            [0.75, 0.25],
            [0.25, 0.75],
            [0.1, 0.9],
            [-12.0, 0.1],
            [-0.0, 0.0],
            [0.0, -0.0],
            [1.0, 1.0],
        ] {
            let expected = positions.map(|time| {
                let progress = match shape {
                    Progression::Hold => 0.0,
                    Progression::Linear => time,
                    Progression::Cubic { first, second } => {
                        let remaining = 1.0 - time;
                        let a = 3.0 * remaining * remaining * time * first;
                        let b = 3.0 * remaining * time * time * second;
                        ((a + b) + time * time * time).clamp(0.0, 1.0)
                    }
                };
                let [left, right] = endpoints;
                if time >= 1.0 {
                    right
                } else if time <= 0.0 || left == right || progress == 0.0 {
                    left
                } else if progress == 1.0 {
                    right
                } else {
                    left + (right - left) * progress
                }
            });
            for length in [
                0_usize, 1, 2, 3, 7, 9, 31, 32, 33, 127, 128, 129, 511, 512, 513,
            ] {
                for offset in [0_usize, 1] {
                    let end = offset.saturating_add(length);
                    let mut native = vec![-91.75; end.saturating_add(3)];
                    for (slot, value) in native
                        .get_mut(offset..end)
                        .expect("prepared prefix")
                        .iter_mut()
                        .zip(positions.iter().cycle())
                    {
                        *slot = *value;
                    }
                    let mut fallback = native.clone();
                    dispatch!(Level::fallback(), simd => curve::parameter::kernel(simd, shape, fallback.get_mut(offset..end).expect("prepared prefix"), endpoints));
                    for &(name, kernel) in &routes {
                        let mut actual = native.clone();
                        kernel(
                            actual.get_mut(offset..end).expect("prepared prefix"),
                            endpoints,
                        );
                        assert!(
                            actual
                                .iter()
                                .zip(&fallback)
                                .all(|(actual, fallback)| actual.to_bits() == fallback.to_bits()),
                            "{name}: endpoints {endpoints:?}, offset {offset}, length {length}"
                        );
                    }
                    if let Progression::Cubic { first, second } = shape {
                        for (name, kernel) in route::table::parameter_cubic::routes() {
                            let mut actual = native.clone();
                            kernel(
                                actual.get_mut(offset..end).expect("prepared prefix"),
                                endpoints,
                                first,
                                second,
                            );
                            assert!(
                                actual.iter().zip(&fallback).all(|(actual, fallback)| actual
                                    .to_bits()
                                    == fallback.to_bits()),
                                "{name}: endpoints {endpoints:?}, offset {offset}, length {length}"
                            );
                        }
                    }
                    curve::interpolate(
                        shape,
                        native.get_mut(offset..end).expect("prepared prefix"),
                        endpoints,
                    );
                    assert!(
                        native
                            .get(offset..end)
                            .expect("prepared prefix")
                            .iter()
                            .zip(expected.iter().cycle())
                            .all(|(actual, expected)| actual.to_bits() == expected.to_bits())
                    );
                    assert!(
                        native
                            .iter()
                            .zip(&fallback)
                            .all(|(actual, fallback)| actual.to_bits() == fallback.to_bits())
                    );
                    assert!(
                        native
                            .iter()
                            .take(offset)
                            .chain(native.iter().skip(end))
                            .all(|value| value.to_bits() == (-91.75_f64).to_bits())
                    );
                }
            }
        }
    }
}

#[kithara::test]
fn every_parameter_route_blends_overflowing_endpoints_like_fallback() {
    let positions = [-1.0, 0.0, 0.1, 0.25, 0.5, 0.75, 0.9, 1.0, 2.0];
    for shape in [
        Progression::Hold,
        Progression::Linear,
        Progression::Cubic {
            first: 0.2,
            second: 0.6,
        },
    ] {
        for endpoints in [[-f64::MAX, f64::MAX], [f64::MAX, -0.75 * f64::MAX]] {
            for length in [1_usize, 3, 7, positions.len()] {
                let input = positions.get(..length).expect("prepared positions");
                let mut fallback = input.to_vec();
                dispatch!(Level::fallback(), simd => curve::parameter::kernel(simd, shape, &mut fallback, endpoints));
                assert!(
                    fallback.iter().all(|value| value.is_finite()),
                    "{shape:?} {endpoints:?}: {fallback:?}"
                );
                let mut outputs = Vec::new();
                let mut run = |name, kernel: &dyn Fn(&mut [f64])| {
                    let mut actual = input.to_vec();
                    kernel(&mut actual);
                    outputs.push((name, actual));
                };
                match shape {
                    Progression::Hold => {
                        for (name, kernel) in route::table::parameter_hold::routes() {
                            run(name, &|values| kernel(values, endpoints));
                        }
                    }
                    Progression::Linear => {
                        for (name, kernel) in route::table::parameter_linear::routes() {
                            run(name, &|values| kernel(values, endpoints));
                        }
                    }
                    Progression::Cubic { first, second } => {
                        for (name, kernel) in route::table::parameter_cubic::routes() {
                            run(name, &|values| kernel(values, endpoints, first, second));
                        }
                    }
                }
                for (name, actual) in outputs {
                    assert_eq!(
                        actual
                            .iter()
                            .map(|value| value.to_bits())
                            .collect::<Vec<_>>(),
                        fallback
                            .iter()
                            .map(|value| value.to_bits())
                            .collect::<Vec<_>>(),
                        "{name}: {shape:?} {endpoints:?} length {length}"
                    );
                }
            }
        }
    }
}

#[kithara::test]
fn native_and_fallback_ratio_and_conversion_keep_integer_precision_and_prefix() {
    for first in [
        0,
        1,
        (1 << 25) + 3,
        (1 << 53) - 3,
        (1 << 53) + 3,
        (1 << 63) - 3,
        (1 << 63) + 3,
        u64::MAX - 3,
    ] {
        for denominator in [1, 6, 997, u64::MAX] {
            for length in [0_usize, 1, 2, 3, 7, 127, 128, 129, 256, 257, 511, 512, 513] {
                let divisor = NonZeroU64::new(denominator).expect("divisor");
                let mut native = vec![0.0; length];
                let mut fallback = native.clone();
                super::ratio_ramp(&mut native, first, divisor);
                dispatch!(Level::fallback(), simd => curve::ratio::ratio_kernel(simd, &mut fallback, first, divisor));
                let expected: Vec<f64> = (0..length)
                    .map(|index| {
                        let numerator: f64 = first.saturating_add(index.as_()).as_();
                        {
                            let divisor: f64 = denominator.as_();
                            numerator / divisor
                        }
                    })
                    .collect();
                assert!(
                    native
                        .iter()
                        .map(|x| x.to_bits())
                        .eq(expected.iter().map(|x| x.to_bits()))
                );
                assert!(
                    native
                        .iter()
                        .map(|x| x.to_bits())
                        .eq(fallback.iter().map(|x| x.to_bits()))
                );
                for (name, kernel) in route::table::ratio_ramp::routes() {
                    let mut actual = vec![0.0; length];
                    assert_eq!(kernel(&mut actual, first, divisor), length, "{name}");
                    assert!(
                        actual
                            .iter()
                            .map(|x| x.to_bits())
                            .eq(expected.iter().map(|x| x.to_bits())),
                        "{name}: first {first}, divisor {divisor}, length {length}"
                    );
                }
                let mut expected_bits = vec![-17.0_f32; length.saturating_add(3)];
                for (out, value) in expected_bits.iter_mut().zip(&expected) {
                    *out = value.as_();
                }
                let expected: Vec<_> = expected_bits.into_iter().map(f32::to_bits).collect();
                let mut fallback_narrow = vec![-17.0; length.saturating_add(3)];
                dispatch!(Level::fallback(), simd => simd::narrow_kernel(simd, &native, &mut fallback_narrow));
                assert_eq!(
                    fallback_narrow
                        .into_iter()
                        .map(f32::to_bits)
                        .collect::<Vec<_>>(),
                    expected
                );
                for (name, narrow_f64) in route::table::narrow_f64::routes() {
                    let mut actual = vec![-17.0; length.saturating_add(3)];
                    assert_eq!(narrow_f64(&native, &mut actual), length, "{name}");
                    assert_eq!(
                        actual.into_iter().map(f32::to_bits).collect::<Vec<_>>(),
                        expected,
                        "{name}"
                    );
                }
            }
        }
    }
}

#[kithara::test]
fn native_and_fallback_narrowing_preserve_ieee_bits_and_untouched_tails() {
    let input = [
        0.0,
        -0.0,
        f64::MIN_POSITIVE,
        f64::from(f32::from_bits(1)),
        f64::from(f32::MIN_POSITIVE),
        1.0 / 6.0,
        5.0 / 6.0,
        f64::MAX,
        f64::NEG_INFINITY,
    ];
    for count in 0..=input.len() {
        let prefix = input.get(..count).expect("bounded input prefix");
        let seed = [17.0; 12];
        let mut expected = seed;
        for (output, value) in expected.iter_mut().zip(prefix) {
            *output = value.as_();
        }
        let mut fallback = seed;
        dispatch!(Level::fallback(), simd => simd::narrow_kernel(simd, prefix, &mut fallback));
        assert_eq!(fallback.map(f32::to_bits), expected.map(f32::to_bits));
        for (name, narrow_f64) in route::table::narrow_f64::routes() {
            let mut actual = seed;
            assert_eq!(narrow_f64(prefix, &mut actual), count, "{name}");
            assert_eq!(
                actual.map(f32::to_bits),
                expected.map(f32::to_bits),
                "{name}"
            );
        }
    }
}

#[kithara::test]
fn native_and_fallback_squared_product_keep_scalar_order_prefix_and_tail() {
    let input = [0.0, -0.0, 0.7, -0.3, f32::MIN_POSITIVE, 1.0e-20, 0.9];
    let square = [0.5, 0.8, 0.7, 0.1, 0.9, 1.0e-20, 0.3];
    let gain = [0.3, 0.1, 0.9, 0.7, 0.8, 0.5, 0.2];
    for count in 0..=input.len() {
        let square = square.get(..count).expect("bounded square prefix");
        let mut expected = input;
        for ((value, square), gain) in expected.iter_mut().zip(square).zip(gain) {
            *value = (*value * (square * square)) * gain;
        }
        let mut fallback = input;
        let written = dispatch!(Level::fallback(), simd => simd::multiply_squared_kernel(simd, &mut fallback, square, &gain));
        assert_eq!(written, count);
        assert_eq!(fallback.map(f32::to_bits), expected.map(f32::to_bits));
        for (name, multiply_squared) in route::table::multiply_squared_in_place::routes() {
            let mut actual = input;
            let written = multiply_squared(&mut actual, square, &gain);
            assert_eq!(written, count, "{name}");
            assert_eq!(
                actual.map(f32::to_bits),
                expected.map(f32::to_bits),
                "{name}"
            );
        }
    }
}

#[kithara::test]
fn every_routed_first_quiet_matches_fallback_bit_for_bit() {
    let limit = crate::consts::SILENT_PEAK;
    for frames in [0_usize, 1, 7, 15, 32, 64, 129, 257] {
        let mut ch0 = vec![0.0_f32; frames];
        let mut ch1 = vec![0.0_f32; frames];
        if frames > 5 {
            if let Some(slot) = ch0.get_mut(frames / 3) {
                *slot = 0.25;
            }
            if let Some(slot) = ch1.get_mut(frames.saturating_sub(2)) {
                *slot = -limit * 2.0;
            }
        }
        let planes: [&[f32]; 2] = [&ch0, &ch1];
        for start in [0_usize, frames.min(3), frames] {
            let range = start..frames;
            let expected = dispatch!(Level::fallback(), simd => simd::first_quiet_kernel(simd, &planes, range.clone(), limit));
            for (name, run) in route::table::first_quiet::routes() {
                assert_eq!(
                    run(&planes, range.clone(), limit),
                    expected,
                    "first_quiet {name}: frames={frames}, start={start}"
                );
            }
        }
    }
}

#[cfg(feature = "spectrum")]
#[kithara::test]
fn every_routed_prediction_difference_matches_fallback() {
    let mut re = vec![0.25_f32; 257];
    let mut im = vec![-0.125_f32; 257];
    for index in 0..re.len() {
        let step = f32::from(u16::try_from(index).expect("small len")) * 0.01;
        *re.get_mut(index).expect("re bin") = (step * 1.3).sin();
        *im.get_mut(index).expect("im bin") = (step * 0.7).cos();
    }
    let init_history: [Vec<f32>; 4] = std::array::from_fn(|lane| {
        vec![0.1 * f32::from(u8::try_from(lane.saturating_add(1)).expect("lane")); 257]
    });
    let [prev_re, prev_im, ..] = &init_history;
    let scale: f64 = re
        .iter()
        .zip(&im)
        .zip(prev_re.iter().zip(prev_im))
        .map(|((x, y), (px, py))| {
            f64::from(*x).hypot(f64::from(*y)) + f64::from(*px).hypot(f64::from(*py))
        })
        .sum();
    let bound = PARITY * scale + f64::from(f32::MIN_POSITIVE);
    let mut baseline_history = init_history.clone();
    let baseline = dispatch!(Level::fallback(), simd => {
        super::bins::prediction_kernel(
            simd,
            [&re, &im],
            baseline_history.each_mut().map(Vec::as_mut_slice),
        )
    });
    for (name, run) in route::table::prediction_difference::routes() {
        let mut history = init_history.clone();
        let got = run([&re, &im], history.each_mut().map(Vec::as_mut_slice));
        let error = (f64::from(got) - f64::from(baseline)).abs();
        assert!(
            error <= bound,
            "prediction_difference {name}: got {got} vs baseline {baseline} (error {error} > bound {bound})"
        );
        for (got_lane, want_lane) in history.iter().zip(&baseline_history) {
            assert_eq!(
                got_lane.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                want_lane.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                "prediction_difference {name}"
            );
        }
    }
}

#[kithara::test]
fn every_routed_delay_read_modulated_matches_fallback_bit_for_bit() {
    type DelayReadModulatedFn = fn(&[f32], usize, &[f64], &mut [f32]) -> usize;
    let fallback: DelayReadModulatedFn = |plane, cursor, delays, out| dispatch!(Level::fallback(), simd => delay::read_modulated_kernel(simd, plane, cursor, delays, out));
    for (name, kernel) in
        route::table::delay_read_modulated::routes().chain([("fallback", fallback)])
    {
        for capacity in [5_usize, 17, 64] {
            let capacity_f = f64::from(u32::try_from(capacity).expect("capacity"));
            let plane: Vec<f32> = (0..capacity)
                .map(|i| f32::from(u8::try_from(i.wrapping_add(1)).expect("plane sample")))
                .collect();
            for cursor in [0_usize, 1, 3, capacity.wrapping_sub(1)] {
                for len in [0_usize, 1, 2, 15, 16, 17, 31, 64, 127, 128] {
                    let delay_values: Vec<f64> = (0..len)
                        .map(|i| {
                            let base = f64::from(u8::try_from(i.wrapping_add(1)).expect("i"));
                            let delay = 1.0 + (base * 0.37) % capacity_f;
                            if i.checked_rem(3) == Some(0) {
                                delay.floor()
                            } else {
                                delay
                            }
                        })
                        .collect();
                    let mut expected = vec![-7.0_f32; len];
                    let mut write_pos = cursor.checked_rem(capacity).unwrap_or(0);
                    for (out, &delay) in expected.iter_mut().zip(&delay_values) {
                        let whole_f = delay.floor();
                        let whole = whole_f.to_usize().unwrap_or(0);
                        let frac = (delay - whole_f).to_f32().unwrap();
                        let step = if whole <= capacity {
                            whole
                        } else {
                            whole.checked_rem(capacity).unwrap_or(0)
                        };
                        let newer_idx = if step <= write_pos {
                            write_pos.wrapping_sub(step)
                        } else {
                            write_pos.wrapping_add(capacity).wrapping_sub(step)
                        };
                        let older_idx = if frac == 0.0 {
                            newer_idx
                        } else if newer_idx == 0 {
                            capacity.wrapping_sub(1)
                        } else {
                            newer_idx.wrapping_sub(1)
                        };
                        let newer = plane.get(newer_idx).copied().unwrap_or(0.0);
                        let older = plane.get(older_idx).copied().unwrap_or(0.0);
                        *out = frac.mul_add(older - newer, newer);
                        write_pos = write_pos.wrapping_add(1);
                        if write_pos >= capacity {
                            write_pos = 0;
                        }
                    }
                    let mut actual = vec![-7.0_f32; len.saturating_add(4)];
                    let written = kernel(
                        &plane,
                        cursor,
                        &delay_values,
                        actual.get_mut(..len).expect("actual prefix"),
                    );
                    assert_eq!(
                        written, len,
                        "{name}: capacity={capacity} cursor={cursor} len={len}"
                    );
                    assert_delay_bits(
                        &format!("{name}: capacity={capacity} cursor={cursor} len={len}"),
                        actual.get(..len).expect("actual prefix"),
                        &expected,
                    );
                    for (i, &v) in actual.get(len..).expect("actual tail").iter().enumerate() {
                        assert_eq!(v.to_bits(), (-7.0_f32).to_bits(), "{name}: tail[{i}]");
                    }
                    let mut untouched = [-7.0_f32; 4];
                    assert_eq!(
                        kernel(&[], 0, &delay_values, &mut untouched),
                        0,
                        "{name}: empty plane"
                    );
                    assert!(
                        untouched
                            .iter()
                            .all(|v| v.to_bits() == (-7.0_f32).to_bits()),
                        "{name}: empty plane untouched"
                    );
                }
            }
        }
    }
}

#[kithara::test]
fn every_routed_sine_f64_preserves_specials_prefix_and_precision() {
    let specials: [f64; 11] = [
        0.0,
        -0.0,
        f64::from_bits(1),
        -f64::from_bits(1),
        1e-100,
        0.1,
        std::f64::consts::FRAC_PI_2,
        std::f64::consts::PI,
        std::f64::consts::TAU,
        f64::NAN,
        f64::INFINITY,
    ];
    let sizes: [usize; 13] = [0, 1, 2, 3, 7, 13, 16, 17, 127, 128, 255, 256, 257];
    for (name, kernel) in route::table::sine_f64::routes() {
        for &len in &sizes {
            for &offset in &OFFSETS {
                let end = offset.saturating_add(len);
                let input: Vec<f64> = specials.into_iter().cycle().take(end).collect();
                let slice = input.get(offset..end).expect("input slice");
                let mut output = vec![-7.0_f64; len.saturating_add(3)];
                let written = kernel(slice, output.get_mut(..len).expect("output prefix"));
                assert_eq!(written, len, "{name}: len={len} offset={offset}");
                for (i, (&actual, &inp)) in output
                    .get(..len)
                    .expect("output prefix")
                    .iter()
                    .zip(slice)
                    .enumerate()
                {
                    if inp.abs() < f64::MIN_POSITIVE {
                        assert_eq!(
                            actual.to_bits(),
                            inp.sin().to_bits(),
                            "{name}: len={len} offset={offset} i={i}: signed zero / subnormal"
                        );
                    } else if inp.sin().is_nan() {
                        assert!(
                            actual.is_nan(),
                            "{name}: len={len} offset={offset} i={i}: expected NaN"
                        );
                    } else {
                        let err = (actual - inp.sin()).abs();
                        assert!(
                            err <= 8.0 * f64::EPSILON,
                            "{name}: len={len} offset={offset} i={i}: err={err}"
                        );
                    }
                }
                for (i, &v) in output.get(len..).expect("output tail").iter().enumerate() {
                    assert_eq!(
                        v.to_bits(),
                        (-7.0_f64).to_bits(),
                        "{name}: tail[{i}] len={len} offset={offset}"
                    );
                }
            }
        }
        let mut short = [-7.0_f64; 8];
        assert_eq!(
            kernel(&specials, short.get_mut(..3).expect("short slice")),
            3,
            "{name}: short output"
        );
        let mut empty = [-7.0_f64; 4];
        assert_eq!(kernel(&[], &mut empty), 0, "{name}: empty input");
        assert!(
            empty.iter().all(|v| v.to_bits() == (-7.0_f64).to_bits()),
            "{name}: empty untouched"
        );
    }
}
