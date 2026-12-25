use std::num::NonZeroUsize;

use kithara_sample::{I24, IntSample, Sample, SampleRepr, U24};
use kithara_test_utils::kithara;

use crate::{
    delay::TypedDelay,
    filter::{Coefficients, TypedFilter},
    pcm::Store,
    stateful::StatefulSample,
};

fn n(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).expect("nonzero fixture")
}

fn s<T: SampleRepr>(raw: T::Raw) -> Sample<T> {
    Sample::new(raw).expect("valid fixture")
}

fn codes<T: IntSample>(values: &[i128]) -> Vec<Sample<T>> {
    values
        .iter()
        .map(|v| {
            s::<T>(T::to_raw(
                T::from_i128_checked(*v + T::EQUILIBRIUM_I128).unwrap(),
            ))
        })
        .collect()
}

fn identity(gain: f64) -> Coefficients<f64> {
    Coefficients {
        b0: gain,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    }
}

fn integers<T: IntSample + StatefulSample>()
where
    T::Raw: PartialEq,
{
    let input = codes::<T>(&[64, 0, 0, 0, 0, 0, 0]);
    let mut whole = [input.clone()];
    let mut split = whole.clone();
    let mut a = TypedFilter::<T>::one_pole(n(1), n(7), 0.5).unwrap();
    let mut b = TypedFilter::<T>::one_pole(n(1), n(7), 0.5).unwrap();
    a.process(&mut whole, 0..7, Store::Checked).unwrap();
    for range in [0..1, 1..4, 4..7] {
        b.process(&mut split, range, Store::Checked).unwrap();
    }
    let expected = codes::<T>(&[32, 16, 8, 4, 2, 1, 1]);
    for ((x, y), z) in whole[0].iter().zip(&split[0]).zip(expected) {
        assert_eq!(x.get(), y.get());
        assert_eq!(x.get(), z.get());
    }
    let mut allpass = TypedFilter::<T>::all_pass(n(1), n(7), 0.5).unwrap();
    let mut passed = [input.clone()];
    allpass.process(&mut passed, 0..7, Store::Checked).unwrap();
    for (x, y) in passed[0]
        .iter()
        .zip(codes::<T>(&[-32, 48, 24, 12, 6, 3, 2]))
    {
        assert_eq!(x.get(), y.get());
    }
    let mut delay = TypedDelay::<T>::new(n(1), n(3), n(7)).unwrap();
    let mut delayed = [input];
    delay
        .process(&mut delayed, 0..7, 2.0, 0.5, Store::Checked)
        .unwrap();
    for (x, y) in delayed[0].iter().zip(codes::<T>(&[0, 0, 64, 0, 32, 0, 16])) {
        assert_eq!(x.get(), y.get());
    }
}

#[kithara::test]
fn every_integer_keeps_fractional_history_and_wraps() {
    integers::<i8>();
    integers::<u8>();
    integers::<i16>();
    integers::<u16>();
    integers::<I24>();
    integers::<U24>();
    integers::<i32>();
    integers::<u32>();
    integers::<i64>();
    integers::<u64>();
}

#[kithara::test]
fn final_plane_failure_preserves_filter_output_history_and_controls() {
    let mut a = TypedFilter::<i8>::new(
        n(2),
        n(4),
        Coefficients {
            a1: -0.5,
            ..identity(2.0)
        },
    )
    .unwrap();
    let mut b = TypedFilter::<i8>::new(
        n(2),
        n(4),
        Coefficients {
            a1: -0.5,
            ..identity(2.0)
        },
    )
    .unwrap();
    let mut bad = [codes::<i8>(&[1, 2, 3, 4]), codes::<i8>(&[1, 2, 3, 127])];
    let saved = bad.clone();
    assert!(a.process(&mut bad, 0..4, Store::Checked).is_err());
    assert_eq!(bad, saved);
    assert!(
        a.retune(Coefficients {
            a2: 1.0,
            ..identity(1.0)
        })
        .is_err()
    );
    for _ in 0..2 {
        let mut left: [_; 2] = std::array::from_fn(|_| codes::<i8>(&[1, 2, 3, 4]));
        let mut right = left.clone();
        a.process(&mut left, 0..4, Store::Checked).unwrap();
        b.process(&mut right, 0..4, Store::Checked).unwrap();
        assert_eq!(left, right);
    }
}

#[kithara::test]
fn final_delay_failure_rolls_back_multiple_wraps_and_next_block() {
    let mut a = TypedDelay::<i8>::new(n(2), n(2), n(7)).unwrap();
    let mut b = TypedDelay::<i8>::new(n(2), n(2), n(7)).unwrap();
    let mut bad = [
        codes::<i8>(&[1, 1, 1, 1, 1, 1, 1]),
        codes::<i8>(&[1, 1, 1, 1, 1, 127, 1]),
    ];
    let saved = bad.clone();
    assert!(a.process(&mut bad, 0..7, 1.0, 0.9, Store::Checked).is_err());
    assert_eq!(bad, saved);
    for _ in 0..2 {
        let mut left = [
            codes::<i8>(&[1, 2, 3, 4, 5, 6, 7]),
            codes::<i8>(&[-1, -2, 0, 1, 0, 0, 0]),
        ];
        let mut right = left.clone();
        a.process(&mut left, 0..7, 1.5, 0.5, Store::Checked)
            .unwrap();
        b.process(&mut right, 0..7, 1.5, 0.5, Store::Checked)
            .unwrap();
        assert_eq!(left, right);
    }
}

#[kithara::test]
fn wide_codes_do_not_pass_through_float() {
    let value = 9_007_199_254_740_993_i64;
    let mut filter = TypedFilter::<i64>::new(n(1), n(2), identity(1.0)).unwrap();
    let mut plane = [vec![s::<i64>(value), s::<i64>(i64::MAX)]];
    filter.process(&mut plane, 0..2, Store::Checked).unwrap();
    assert_eq!(plane[0][0].get(), value);
    assert_eq!(plane[0][1].get(), i64::MAX);
    let mut delay = TypedDelay::<u64>::new(n(1), n(1), n(2)).unwrap();
    let mut plane = [vec![s::<u64>(u64::MAX), s::<u64>(1 << 63)]];
    delay
        .process(&mut plane, 0..2, 1.0, 0.0, Store::Checked)
        .unwrap();
    assert_eq!(plane[0][1].get(), u64::MAX);
}

#[kithara::test]
fn float64_decay_dc_and_allpass_match_independent_recurrences() {
    for a in [0.0, 0.5, 0.999_999, -0.999_999] {
        let mut filter = TypedFilter::<f64>::all_pass(n(1), n(4096), a).unwrap();
        let mut plane = [vec![s::<f64>(0.0); 4096]];
        plane[0][0] = s::<f64>(1.0 + f64::EPSILON);
        let (mut x1, mut y1) = (0.0, 0.0);
        let expected: Vec<_> = plane[0]
            .iter()
            .map(|x| {
                let y = -a * x.get() + x1 + a * y1;
                x1 = x.get();
                y1 = y;
                y
            })
            .collect();
        filter.process(&mut plane, 0..4096, Store::Checked).unwrap();
        for (x, y) in plane[0].iter().zip(expected) {
            assert!((x.get() - y).abs() < 1e-12);
        }
    }
    let mut filter = TypedFilter::<f64>::one_pole(n(1), n(4096), 0.99).unwrap();
    let mut plane = [vec![s::<f64>(0.5); 4096]];
    filter.process(&mut plane, 0..4096, Store::Checked).unwrap();
    assert!((plane[0][4095].get() - 0.5).abs() < 1e-14);
}

#[kithara::test]
fn fractional_delay_matches_independent_unbounded_history() {
    let mut line = TypedDelay::<f64>::new(n(1), n(5), n(257)).unwrap();
    let mut plane = [vec![s::<f64>(0.0); 257]];
    plane[0][0] = s::<f64>(1.0 + f64::EPSILON);
    let mut history = vec![0.0; 257];
    let mut expected = Vec::new();
    for i in 0_usize..257 {
        let newer = i.checked_sub(3).map_or(0.0, |j| history[j]);
        let older = i.checked_sub(4).map_or(0.0, |j| history[j]);
        let y = newer + 0.25 * (older - newer);
        history[i] = plane[0][i].get() + 0.75 * y;
        expected.push(y);
    }
    for range in [0..1, 1..13, 13..80, 80..257] {
        line.process(&mut plane, range, 3.25, 0.75, Store::Checked)
            .unwrap();
    }
    for (x, y) in plane[0].iter().zip(expected) {
        assert!((x.get() - y).abs() < 1e-14);
    }
}

#[kithara::test]
fn quantized_poles_and_bad_shapes_are_rejected_without_state_changes() {
    assert!(
        TypedFilter::<i64>::new(
            n(1),
            n(8),
            Coefficients {
                a1: 1.0,
                a2: 2.0_f64.powi(-58),
                ..identity(1.0)
            }
        )
        .is_err()
    );
    assert!(TypedFilter::<i16>::new(n(1), n(8), identity(8.01)).is_err());
    let mut filter = TypedFilter::<f64>::one_pole(n(1), n(8), 0.75).unwrap();
    let mut control = TypedFilter::<f64>::one_pole(n(1), n(8), 0.75).unwrap();
    let mut bad = [vec![s::<f64>(0.5); 9]];
    let saved = bad.clone();
    assert!(filter.process(&mut bad, 0..9, Store::Checked).is_err());
    assert_eq!(bad, saved);
    assert!(filter.retune(identity(f64::NAN)).is_err());
    filter.process(&mut bad, 0..8, Store::Checked).unwrap();
    let mut expected = saved;
    control
        .process(&mut expected, 0..8, Store::Checked)
        .unwrap();
    assert_eq!(bad, expected);
}

#[kithara::test]
fn clipped_outputs_do_not_clip_recursive_history() {
    let c = Coefficients {
        a1: -0.5,
        ..identity(2.0)
    };
    let mut filter = TypedFilter::<i8>::new(n(1), n(4), c).unwrap();
    let mut plane = [codes::<i8>(&[127, 0, 0, 0])];
    filter.process(&mut plane, 0..4, Store::Saturating).unwrap();
    assert_eq!(plane[0], codes::<i8>(&[127, 127, 64, 32]));
    let mut delay = TypedDelay::<i8>::new(n(1), n(1), n(5)).unwrap();
    let mut plane = [codes::<i8>(&[127, 127, 0, 0, 0])];
    delay
        .process(&mut plane, 0..5, 1.0, 0.5, Store::Saturating)
        .unwrap();
    assert_eq!(plane[0], codes::<i8>(&[0, 127, 127, 95, 48]));
}

#[kithara::test]
fn floating_overflow_and_policy_failure_preserve_next_block() {
    use kithara_sample::{Bounded, RatioBound};
    type Narrow = Bounded<RatioBound<1, 1>>;
    let mut a = TypedFilter::<f64, Narrow>::new(n(2), n(3), identity(2.0)).unwrap();
    let mut b = TypedFilter::<f64, Narrow>::new(n(2), n(3), identity(2.0)).unwrap();
    let small = Sample::<f64, Narrow>::new(0.125).unwrap();
    let mut bad = [
        vec![small; 3],
        vec![small, small, Sample::new(1.0).unwrap()],
    ];
    let saved = bad.clone();
    assert!(a.process(&mut bad, 0..3, Store::Checked).is_err());
    assert_eq!(bad, saved);
    for _ in 0..2 {
        let mut left = [vec![small; 3], vec![small; 3]];
        let mut right = left.clone();
        a.process(&mut left, 0..3, Store::Checked).unwrap();
        b.process(&mut right, 0..3, Store::Checked).unwrap();
        assert_eq!(left, right);
    }
    let mut delay = TypedDelay::<f64>::new(n(1), n(1), n(4)).unwrap();
    let mut bad = [vec![s::<f64>(f64::MAX); 4]];
    let saved = bad.clone();
    assert!(
        delay
            .process(&mut bad, 0..4, 1.0, 0.9, Store::Saturating)
            .is_err()
    );
    assert_eq!(bad, saved);
    let mut valid = [vec![s::<f64>(0.0); 4]];
    delay
        .process(&mut valid, 0..4, 1.0, 0.9, Store::Checked)
        .unwrap();
    assert!(valid[0].iter().all(|v| v.get() == 0.0));
}

#[kithara::test]
fn biquad_retune_impulse_dc_and_nyquist_match_scalar_and_raw_float() {
    use num_traits::ToPrimitive;

    use crate::filter::{Biquad, Hertz, Type};
    for cutoff in [20.0, 1000.0, 23_900.0] {
        let coefficients = Coefficients::from_params(
            Type::LowPass,
            Hertz::from_hz(48_000.0).unwrap(),
            Hertz::from_hz(cutoff).unwrap(),
            std::f64::consts::FRAC_1_SQRT_2,
        )
        .unwrap();
        let mut typed = TypedFilter::<f64>::new(n(1), n(4096), coefficients).unwrap();
        let mut integer = TypedFilter::<i32>::new(n(1), n(4096), coefficients).unwrap();
        let mut single = TypedFilter::<f32>::new(n(1), n(4096), coefficients).unwrap();
        let mut raw = Biquad::new(n(1), n(1)).unwrap();
        raw.retune(0, coefficients).unwrap();
        let input: Vec<f64> = (0..4096)
            .map(|i| match i {
                0 => 0.5,
                1..1024 => 0.0,
                1024..2048 => 0.25,
                _ => {
                    if i % 2 == 0 {
                        0.125
                    } else {
                        -0.125
                    }
                }
            })
            .collect();
        let mut actual = [input.iter().copied().map(s::<f64>).collect::<Vec<_>>()];
        let mut narrow = [input
            .iter()
            .map(|x| s::<f32>(x.to_f32().unwrap()))
            .collect::<Vec<_>>()];
        let mut packed = [input
            .iter()
            .map(|x| (x * 1_000_000.0).to_i32().unwrap())
            .map(s::<i32>)
            .collect::<Vec<_>>()];
        let mut raw_plane = [input
            .iter()
            .map(|x| x.to_f32().unwrap())
            .collect::<Vec<_>>()];
        let mut history = [0.0; 4];
        for range in [0..31, 31..1024, 1024..4096] {
            typed
                .process(&mut actual, range.clone(), Store::Checked)
                .unwrap();
            single
                .process(&mut narrow, range.clone(), Store::Checked)
                .unwrap();
            integer
                .process(&mut packed, range.clone(), Store::Checked)
                .unwrap();
            raw.process(&mut raw_plane, range.clone()).unwrap();
            for i in range {
                let c = coefficients;
                let [x1, x2, y1, y2] = history;
                let x = input[i];
                let y = c.b0 * x + c.b1 * x1 + c.b2 * x2 - c.a1 * y1 - c.a2 * y2;
                history = [x, x1, y, y1];
                assert!((actual[0][i].get() - y).abs() < 1e-9, "cutoff {cutoff}");
                assert!((f64::from(packed[0][i].get()) / 1_000_000.0 - y).abs() < 2e-6);
                assert!((f64::from(narrow[0][i].get()) - y).abs() < 1e-7);
                assert!((f64::from(raw_plane[0][i]) - y).abs() < 0.003);
            }
        }
        let retuned = Coefficients {
            a1: -0.25,
            ..identity(0.5)
        };
        typed.retune(retuned).unwrap();
        let mut tail = [vec![s::<f64>(0.25); 32]];
        typed.process(&mut tail, 0..32, Store::Checked).unwrap();
        let mut previous = history[2];
        for x in &tail[0] {
            previous = 0.125 + 0.25 * previous;
            assert!((x.get() - previous).abs() < 1e-10);
        }
    }
}

#[kithara::test]
fn denormal_tails_flush_and_f64_low_bits_survive() {
    let mut filter = TypedFilter::<f64>::new(n(1), n(2), identity(1.0)).unwrap();
    let mut plane = [vec![
        s::<f64>(1.0 + f64::EPSILON),
        s::<f64>(f64::MIN_POSITIVE / 2.0),
    ]];
    filter.process(&mut plane, 0..2, Store::Checked).unwrap();
    assert_eq!(plane[0][0].get(), 1.0 + f64::EPSILON);
    assert_eq!(plane[0][1].get(), 0.0);
}

#[kithara::test]
fn split_products_keep_wide_fractional_cancellation_and_signed_ties() {
    use super::integer::integer_dot;
    use crate::consts::{COEFFICIENT_BITS, STATE_LIMIT};
    let unity = 1_i128 << COEFFICIENT_BITS;
    assert_eq!(integer_dot(&[STATE_LIMIT], &[unity]).unwrap(), STATE_LIMIT);
    assert_eq!(
        integer_dot(&[-STATE_LIMIT], &[unity]).unwrap(),
        -STATE_LIMIT
    );
    assert_eq!(
        integer_dot(&[STATE_LIMIT, -STATE_LIMIT, 1], &[unity, unity, unity / 2]).unwrap(),
        1
    );
    assert_eq!(
        integer_dot(&[STATE_LIMIT, -STATE_LIMIT, -1], &[unity, unity, unity / 2]).unwrap(),
        -1
    );
    assert!(integer_dot(&[STATE_LIMIT], &[unity + 1]).is_err());
    let a = 1.0 - f64::EPSILON;
    assert_eq!(i64::coefficient_value(i64::coefficient(a).unwrap()), a);
}

#[kithara::test]
fn state_range_failure_is_atomic_even_with_saturating_output() {
    let c = Coefficients {
        a1: -0.999,
        ..identity(8.0)
    };
    let mut filter = TypedFilter::<i64>::new(n(1), n(1024), c).unwrap();
    let mut plane = [vec![s::<i64>(i64::MAX); 1024]];
    let saved = plane.clone();
    assert!(
        filter
            .process(&mut plane, 0..1024, Store::Saturating)
            .is_err()
    );
    assert_eq!(plane, saved);
    plane[0].fill(s::<i64>(0));
    filter.process(&mut plane, 0..1024, Store::Checked).unwrap();
    assert!(plane[0].iter().all(|v| v.get() == 0));
}

#[kithara::test]
fn one_pole_quantized_complement_preserves_full_scale_dc() {
    let mut filter = TypedFilter::<i64>::one_pole(n(1), n(64), 0.1).unwrap();
    let mut plane = [vec![s::<i64>(i64::MAX); 64]];
    filter.process(&mut plane, 0..64, Store::Checked).unwrap();
    assert_eq!(plane[0][63].get(), i64::MAX);
    plane[0].fill(s::<i64>(i64::MAX));
    filter.process(&mut plane, 0..64, Store::Checked).unwrap();
    assert!(plane[0].iter().all(|sample| sample.get() == i64::MAX));
}

#[kithara::test]
fn pole_stability_uses_exact_quantized_coefficients() {
    let mut filter = TypedFilter::<i64>::new(
        n(1),
        n(4),
        Coefficients {
            a1: 1.0,
            a2: 2.0_f64.powi(-56),
            ..identity(1.0)
        },
    )
    .unwrap();
    let mut impulse = [vec![s::<i64>(1), s::<i64>(0), s::<i64>(0), s::<i64>(0)]];
    filter.process(&mut impulse, 0..4, Store::Checked).unwrap();
    assert_eq!(impulse[0], codes::<i64>(&[1, -1, 1, -1]));
    assert!(
        filter
            .retune(Coefficients {
                a1: 1.0,
                a2: 2.0_f64.powi(-58),
                ..identity(1.0)
            })
            .is_err()
    );
}

#[kithara::test]
fn filter_preparation_rejects_allocation_layout_overflow() {
    use super::StatefulError;
    for (channels, block) in [(1, usize::MAX), (usize::MAX, 1)] {
        assert!(matches!(
            TypedFilter::<i64>::new(n(channels), n(block), identity(1.0)),
            Err(StatefulError::Shape)
        ));
    }
}

#[kithara::test]
fn delay_preparation_rejects_allocation_layout_overflow() {
    use super::StatefulError;
    for (channels, capacity, block) in [(1, 1, usize::MAX), (1, usize::MAX, 1), (usize::MAX, 1, 1)]
    {
        assert!(matches!(
            TypedDelay::<i64>::new(n(channels), n(capacity), n(block)),
            Err(StatefulError::Shape)
        ));
    }
}

#[kithara::test]
fn stateful_quadratic_ignores_zero_weight_extreme_tap() {
    let taps = [f64::MAX, f64::MAX, f64::MAX, -f64::MAX];
    let value = crate::interp::interpolate_working::<f64>(
        crate::interp::Interpolation::Quadratic,
        taps,
        0.5,
    )
    .expect("finite quadratic with an unused opposite extreme");
    assert_eq!(value, f64::MAX);
}
