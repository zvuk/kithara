use kithara_sample::{
    FloatSample, FullScale, I24, IntSample, Sample, SampleError, SamplePolicy, U24,
};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::{
    InterpError,
    Interpolation::{Hermite, Linear, Quadratic, Watte},
    interpolate_frame, interpolate_working, weighted_frames, weighted_run,
};
use crate::{
    pcm::Store,
    stateful::{StatefulError, StatefulSample},
};

fn from_code<T: IntSample>(code: i128) -> Sample<T> {
    let storage = T::from_i128_checked(code).expect("code");
    Sample::new(T::to_raw(storage)).expect("sample")
}

fn integer_contract<T>()
where
    T: IntSample + StatefulSample<History = i128>,
    T::Raw: PartialEq + core::fmt::Debug,
{
    let hi = from_code::<T>(T::MAX_I128);
    let lo = from_code::<T>(T::MAX_I128.checked_sub(2).expect("low"));
    let min = from_code::<T>(T::MIN_I128);
    let mid = from_code::<T>(T::MAX_I128.checked_sub(1).expect("mid"));
    let opposite = from_code::<T>(T::EQUILIBRIUM_I128.checked_sub(1).expect("eq"));
    for fraction in [0.0, -0.0] {
        let mut output = [min];
        let count =
            T::interpolate_typed_frame(&[lo], &[hi], fraction, &mut output).expect("zero phase");
        assert_eq!(count, 1);
        assert_eq!(output.map(Sample::get), [lo.get()]);
    }
    let mut output = [min];
    T::interpolate_typed_frame(&[lo], &[hi], 0.5, &mut output).expect("low bits");
    assert_eq!(output.map(Sample::get), [mid.get()]);
    T::interpolate_typed_frame(&[min], &[hi], 0.5, &mut output).expect("extremes");
    assert_eq!(output.map(Sample::get), [opposite.get()]);
    let taps = [lo, hi, lo, hi].map(|s| T::input(s).expect("unpacked"));
    for method in [Linear, Quadratic, Hermite, Watte] {
        let value = interpolate_working::<T>(method, taps, 0.0).expect("zero phase");
        assert_eq!(
            T::output::<FullScale>(value, Store::Checked)
                .expect("store")
                .get(),
            hi.get()
        );
    }
    let linear_taps = [lo, lo, hi, hi].map(|s| T::input(s).expect("unpacked"));
    let linear = interpolate_working::<T>(Linear, linear_taps, 0.5).expect("linear");
    assert_eq!(
        T::output::<FullScale>(linear, Store::Checked)
            .expect("store")
            .get(),
        mid.get()
    );
    let mut sums = [T::ZERO];
    T::weighted_typed_frames(&[lo, hi], &[0, 1], &[0.5, 0.5], 1, &mut sums).expect("ordered sum");
    assert_eq!(
        T::output::<FullScale>(sums[0], Store::Checked)
            .expect("store")
            .get(),
        mid.get()
    );
    T::weighted_typed_frames(&[min, hi, min, hi], &[0, 1, 2, 3], &[0.25; 4], 1, &mut sums)
        .expect("alternating extremes");
    assert_eq!(
        T::output::<FullScale>(sums[0], Store::Checked)
            .expect("store")
            .get(),
        opposite.get()
    );
    let positive = from_code::<T>(T::EQUILIBRIUM_I128.checked_add(1).expect("positive"));
    let pair = [opposite, positive];
    let weights = [2.0_f64.powi(-17); 2];
    for (offsets, expected) in [([0, 1], -1), ([1, 0], 1)] {
        T::weighted_typed_frames(&pair, &offsets, &weights, 1, &mut sums)
            .expect("ordered rounding");
        assert_eq!(sums, [expected]);
    }
    let saved = sums;
    assert!(T::weighted_typed_frames(&[lo], &[usize::MAX], &[1.0], 1, &mut sums).is_err());
    assert_eq!(sums, saved);
}

fn float_contract<T>([min, max]: [T; 2], neg_zero: T, one: T, two_ulp: T, ulp: T)
where
    T: FloatSample + StatefulSample + PartialEq + core::fmt::Debug,
    T::History: PartialEq + core::fmt::Debug,
{
    let hi = Sample::<T>::new(max).expect("max");
    let lo = Sample::<T>::new(min).expect("min");
    let current = Sample::<T>::new(neg_zero).expect("neg zero");
    let next = Sample::<T>::new(one).expect("one");
    for fraction in [0.0, -0.0] {
        let mut output = [hi];
        let count = T::interpolate_typed_frame(&[current], &[next], fraction, &mut output)
            .expect("zero phase");
        assert_eq!(count, 1);
        assert_eq!(
            output[0].get().to_f64().to_bits(),
            neg_zero.to_f64().to_bits()
        );
    }
    let mut output = [hi];
    T::interpolate_typed_frame(&[lo], &[hi], 0.5, &mut output).expect("extremes");
    assert_eq!(output.map(Sample::get), [T::from_ratio(0, 1)]);
    let start = Sample::<T>::new(one).expect("one");
    let end = Sample::<T>::new(two_ulp).expect("two ulp");
    T::interpolate_typed_frame(&[start], &[end], 0.5, &mut output).expect("low bits");
    assert_eq!(output.map(Sample::get), [ulp]);
    let taps = [start, end, start, end].map(|s| T::input(s).expect("unpacked"));
    for method in [Linear, Quadratic, Hermite, Watte] {
        let value = interpolate_working::<T>(method, taps, 0.0).expect("zero phase");
        assert_eq!(value, T::input(end).expect("end"));
    }
    let linear_taps = [start, start, end, end].map(|s| T::input(s).expect("unpacked"));
    let linear = interpolate_working::<T>(Linear, linear_taps, 0.5).expect("linear");
    assert_eq!(
        linear,
        T::input(Sample::<T>::new(ulp).expect("ulp")).expect("ulp")
    );
    let mut sums = [T::ZERO];
    T::weighted_typed_frames(&[start, end], &[0, 1], &[0.5, 0.5], 1, &mut sums)
        .expect("ordered sum");
    assert_eq!(
        sums[0],
        T::input(Sample::<T>::new(ulp).expect("ulp")).expect("ulp")
    );
    let samples = [hi, lo, start];
    T::weighted_typed_frames(&samples, &[0, 2, 1], &[1.0; 3], 1, &mut sums)
        .expect("small term between extremes");
    assert_eq!(sums[0], T::ZERO);
    T::weighted_typed_frames(&samples, &[0, 1, 2], &[1.0; 3], 1, &mut sums)
        .expect("small term after cancellation");
    assert_eq!(sums[0], T::input(start).expect("one"));
    let saved = sums;
    assert!(T::weighted_typed_frames(&[start], &[usize::MAX], &[1.0], 1, &mut sums).is_err());
    assert_eq!(sums, saved);
}

#[kithara::test]
fn frame_interpolation_preserves_f64_phase_and_common_prefix() {
    let current = [-0.0, -1.0, 0.75, f32::from_bits(1), f32::MAX, -0.5];
    let next = [1.0, 0.999_969_5, -0.75, -f32::from_bits(1), -f32::MAX, 0.25];
    for channels in [1, 2, 4, 6] {
        let current = current.get(..channels).expect("current prefix");
        let next = next.get(..channels).expect("next prefix");
        for fraction in [
            0.0,
            -0.0,
            0.25,
            0.531_589_7,
            1.0 - 2.0_f64.powi(-24),
            1.0_f64.next_down(),
        ] {
            let mut output = [7.0; 7];
            let count = interpolate_frame(current, next, fraction, &mut output);
            assert_eq!(count, channels);
            let pairs = current.iter().zip(next).zip(&output);
            for (channel, ((&current, &next), &actual)) in pairs.enumerate() {
                let expected = if fraction == 0.0 {
                    current
                } else {
                    (f64::from(next) - f64::from(current))
                        .mul_add(fraction, f64::from(current))
                        .to_f32()
                        .expect("float conversion")
                };
                assert_eq!(
                    actual.to_bits(),
                    expected.to_bits(),
                    "channel {channel}, phase {fraction}"
                );
            }
            assert_eq!(
                output.get(channels..).expect("output tail"),
                [7.0; 7].get(channels..).expect("sentinel tail")
            );
        }
    }
    for (current_len, next_len, output_len) in
        [(0, 6, 7), (6, 0, 7), (6, 6, 0), (4, 2, 7), (6, 4, 1)]
    {
        let mut output = [7.0; 7];
        let count = interpolate_frame(
            current.get(..current_len).expect("fixture current prefix"),
            next.get(..next_len).expect("fixture next prefix"),
            0.25,
            output.get_mut(..output_len).expect("fixture output prefix"),
        );
        assert_eq!(count, current_len.min(next_len).min(output_len));
        assert_eq!(
            output.get(count..).expect("output tail"),
            [7.0; 7].get(count..).expect("sentinel tail")
        );
    }
    let fraction = 1.0 - 2.0_f64.powi(-24);
    let mut output = [7.0];
    interpolate_frame(&[1.0], &[-1.0], fraction, &mut output);
    let rounded = (1.0_f32 + fraction.to_f32().expect("phase")).fract();
    let mutated = (-2.0_f64)
        .mul_add(f64::from(rounded), 1.0)
        .to_f32()
        .expect("float");
    assert_ne!(
        output[0].to_bits(),
        mutated.to_bits(),
        "absolute f32 coordinates lose the phase"
    );
}

#[kithara::test]
fn frame_interpolation_preserves_special_value_semantics() {
    let current = [
        -0.0,
        f32::from_bits(0x7fc0_1234),
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];
    let next = [0.0, 1.0, f32::INFINITY, 1.0];
    let mut output = [7.0; 4];
    interpolate_frame(&current, &next, 0.0, &mut output);
    assert_eq!(output.map(f32::to_bits), current.map(f32::to_bits));
    for fraction in [0.5, f64::NAN, f64::INFINITY] {
        interpolate_frame(&current, &next, fraction, &mut output);
        for ((&current, &next), &actual) in current.iter().zip(&next).zip(&output) {
            let expected = (f64::from(next) - f64::from(current))
                .mul_add(fraction, f64::from(current))
                .to_f32()
                .expect("float conversion");
            if expected.is_nan() {
                assert!(actual.is_nan());
            } else {
                assert_eq!(actual.to_bits(), expected.to_bits());
            }
        }
    }
}

#[kithara::test]
fn weighted_frames_match_ordered_scalar_channels() {
    let samples = [
        0.25,
        -0.5,
        0.75,
        -0.0,
        f32::from_bits(1),
        -1.0,
        -0.75,
        0.5,
        1.0,
        0.0,
        -f32::from_bits(1),
        0.25,
    ];
    let offsets = [6, 0, 6, 0];
    let weights = [1.0e16, 0.25, -1.0e16, 1.0_f64.next_up()];
    for channels in [1, 2, 4, 6] {
        let mut output = [7.0; 7];
        assert_eq!(
            weighted_frames(&samples, &offsets, &weights, channels, &mut output),
            Ok(())
        );
        for (channel, &actual) in output.iter().take(channels).enumerate() {
            let mut expected = 0.0;
            for (&offset, &weight) in offsets.iter().zip(&weights) {
                let index = offset.checked_add(channel).expect("fixture sample offset");
                expected += f64::from(*samples.get(index).expect("fixture sample")) * weight;
            }
            assert_eq!(actual.to_bits(), expected.to_bits());
        }
        assert_eq!(
            output.get(channels..).expect("output tail"),
            [7.0; 7].get(channels..).expect("sentinel tail")
        );
    }
    let mut output = [7.0];
    let large = 2.0_f64.powi(54);
    weighted_frames(&[1.0; 3], &[0, 1, 2], &[large, 1.0, -large], 1, &mut output)
        .expect("ordered taps");
    assert_eq!(output[0], 0.0);
    assert_ne!(output[0], (large - large) + 1.0, "tap-order mutation");
    weighted_frames(&[1.0; 3], &[0, 1, 2], &[large, -large, 1.0], 1, &mut output)
        .expect("ordered cancellation");
    assert_eq!(output[0], 1.0);
    assert_ne!(
        output[0],
        (1.0 - large) + large,
        "reversed tap-order mutation"
    );
    let value = 1.0_f32.next_up();
    let weight = 1.0_f64.next_up();
    let product = f64::from(value) * weight;
    weighted_frames(&[-1.0, value], &[0, 1], &[product, weight], 1, &mut output)
        .expect("separate multiply and add");
    assert_eq!(output[0].to_bits(), 0.0_f64.to_bits());
    assert_ne!(
        output[0].to_bits(),
        f64::from(value).mul_add(weight, -product).to_bits(),
        "FMA mutation"
    );
    for value in [f32::INFINITY, f32::NEG_INFINITY, f32::NAN] {
        weighted_frames(&[value], &[0], &[0.0], 1, &mut output)
            .expect("non-finite samples are not sanitized");
        assert!(output[0].is_nan());
    }
}

#[kithara::test]
fn weighted_shape_refusal_precedes_all_writes() {
    let samples = [0.25; 12];
    for (offsets, weights, channels, output_len) in [
        (&[][..], &[][..], 1, 7),
        (&[0][..], &[][..], 1, 7),
        (&[0][..], &[1.0, 2.0][..], 1, 7),
        (&[0][..], &[1.0][..], 6, 5),
        (&[0, 11][..], &[1.0, 1.0][..], 2, 7),
        (&[0, usize::MAX][..], &[1.0, 1.0][..], 1, 7),
        (&[0][..], &[1.0][..], usize::MAX, 7),
    ] {
        let mut output = [7.0; 7];
        assert_eq!(
            weighted_frames(
                &samples,
                offsets,
                weights,
                channels,
                output.get_mut(..output_len).expect("fixture output prefix")
            ),
            Err(InterpError::InvalidShape)
        );
        assert_eq!(output, [7.0; 7]);
    }
    let mut output = [7.0; 7];
    assert_eq!(
        weighted_frames(&[0.25], &[0], &[1.0], 2, &mut output),
        Err(InterpError::InvalidShape)
    );
    assert_eq!(output, [7.0; 7]);
    assert_eq!(
        weighted_frames(&[], &[usize::MAX], &[], 0, &mut output),
        Ok(())
    );
    assert_eq!(output, [7.0; 7]);
}

#[kithara::test]
fn a_consecutive_run_sums_like_its_offsets() {
    let weights: Vec<f64> = (0..33).map(|tap| (f64::from(tap) * 0.37).sin()).collect();
    for (stride, channels) in [
        (1_usize, 1_usize),
        (2, 2),
        (3, 3),
        (4, 4),
        (8, 8),
        (9, 1),
        (9, 8),
    ] {
        let samples: Vec<f32> = [0.25, -0.5, 0.75, -0.125, 0.5, -0.75, 1.0, -1.0, 0.375]
            .into_iter()
            .cycle()
            .take(320)
            .collect();
        let offsets: Vec<usize> =
            std::iter::successors(Some(0), |offset: &usize| offset.checked_add(stride))
                .take(33)
                .collect();
        let mut expected = [0.0; 8];
        let mut actual = [0.0; 8];
        weighted_frames(&samples, &offsets, &weights, channels, &mut expected).expect("offsets");
        weighted_run(&samples, &weights, stride, channels, &mut actual).expect("run");
        assert_eq!(
            actual
                .iter()
                .take(channels)
                .map(|sum| sum.to_bits())
                .collect::<Vec<_>>(),
            expected
                .iter()
                .take(channels)
                .map(|sum| sum.to_bits())
                .collect::<Vec<_>>(),
            "{channels} of {stride} channels"
        );
    }
    assert_eq!(
        weighted_run(&[0.0; 3], &weights, 1, 1, &mut [0.0; 1]),
        Err(InterpError::InvalidShape)
    );
}

#[kithara::test]
fn typed_interpolation_keeps_wide_low_bits_and_zero_coordinates() {
    let a = Sample::<i64>::new(i64::MAX - 2).expect("fixture");
    let b = Sample::<i64>::new(i64::MAX).expect("fixture");
    let mut output = [a];
    i64::interpolate_typed_frame(&[a], &[b], 0.5, &mut output).expect("linear");
    assert_eq!(output.map(Sample::get), [i64::MAX - 1]);
    let taps = [a, b, a, b].map(|s| i64::input(s).expect("unpacked"));
    for method in [Linear, Quadratic, Hermite, Watte] {
        let value = interpolate_working::<i64>(method, taps, 0.0).expect("zero phase");
        assert_eq!(i64::output::<FullScale>(value, Store::Checked), Ok(b));
    }
    let min = Sample::<i64>::new(i64::MIN).expect("min");
    i64::interpolate_typed_frame(&[min], &[b], 0.5, &mut output).expect("opposite extremes");
    assert_eq!(output.map(Sample::get), [-1]);
    let mut sums = [0_i128];
    i64::weighted_typed_frames(&[a, b], &[0, 1], &[0.5, 0.5], 1, &mut sums).expect("ordered sum");
    let stored = i64::output::<FullScale>(sums[0], Store::Checked).expect("store");
    assert_eq!(stored.get(), i64::MAX - 1);
    let saved = sums;
    assert!(i64::weighted_typed_frames(&[a], &[usize::MAX], &[1.0], 1, &mut sums).is_err());
    assert_eq!(sums, saved);
    let value = 1.0 + 2.0_f64.powi(-40);
    let sample = Sample::<f64>::new(value).expect("double");
    let next = Sample::<f64>::new(value + 2.0_f64.powi(-42)).expect("double");
    let mut result = [sample];
    f64::interpolate_typed_frame(&[sample], &[next], 0.5, &mut result).expect("double phase");
    assert_eq!(result.map(Sample::get), [value + 2.0_f64.powi(-43)]);
}

#[kithara::test]
fn typed_double_linear_midpoint_does_not_overflow_the_difference() {
    let a = Sample::<f64>::new(-f64::MAX).expect("finite");
    let b = Sample::<f64>::new(f64::MAX).expect("finite");
    let mut output = [a];
    f64::interpolate_typed_frame(&[a], &[b], 0.5, &mut output).expect("finite midpoint");
    assert_eq!(output.map(Sample::get), [0.0]);
}

#[kithara::test]
fn typed_frames_reject_invalid_phase_and_late_overflow() {
    let b = Sample::<f64>::new(f64::MAX).expect("finite");
    for fraction in [-0.5, 1.0, f64::NAN] {
        let result = f64::interpolate_typed_frame(&[], &[b], fraction, &mut [b]);
        assert_eq!(result, Err(StatefulError::Parameters));
    }
    let mut sums = [7.0; 3];
    let samples = [Sample::<f64>::silence().expect("zero"), b];
    let result = f64::weighted_typed_frames(&samples, &[0], &[2.0], 2, &mut sums);
    assert_eq!(result, Err(SampleError::ArithmeticOverflow.into()));
    assert_eq!(sums, [7.0; 3]);
}

#[derive(Clone, Copy)]
struct RejectMidpoint;

impl SamplePolicy<i16> for RejectMidpoint {
    const IS_FULL_SCALE_COMPATIBLE: bool = false;

    fn check(value: i16) -> Result<(), SampleError> {
        (value != 1).then_some(()).ok_or(SampleError::OutOfRange)
    }

    fn clip(value: i16) -> Result<i16, SampleError> {
        Self::check(value).map(|()| value)
    }

    fn validate() -> Result<(), SampleError> {
        Ok(())
    }
}

#[kithara::test]
fn typed_frame_preserves_output_on_late_policy_error() {
    let [a, b] = [0, 2].map(|v| Sample::<i16, RejectMidpoint>::new(v).expect("endpoint"));
    let mut output = [b; 3];
    let result = i16::interpolate_typed_frame(&[a, a], &[a, b], 0.5, &mut output);
    assert_eq!(result, Err(SampleError::OutOfRange.into()));
    assert_eq!(output.map(Sample::get), [2; 3]);
}

#[kithara::test]
fn typed_interpolation_covers_every_integer_format() {
    integer_contract::<i8>();
    integer_contract::<u8>();
    integer_contract::<i16>();
    integer_contract::<u16>();
    integer_contract::<I24>();
    integer_contract::<U24>();
    integer_contract::<i32>();
    integer_contract::<u32>();
    integer_contract::<i64>();
    integer_contract::<u64>();
}

#[kithara::test]
fn typed_interpolation_covers_every_float_format() {
    float_contract(
        [f32::MIN, f32::MAX],
        -0.0,
        1.0,
        1.0 + 2.0 * f32::EPSILON,
        1.0 + f32::EPSILON,
    );
    float_contract(
        [f64::MIN, f64::MAX],
        -0.0,
        1.0,
        1.0 + 2.0 * f64::EPSILON,
        1.0 + f64::EPSILON,
    );
}
