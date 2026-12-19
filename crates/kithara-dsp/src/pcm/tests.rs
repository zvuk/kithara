use std::num::{NonZeroU128, NonZeroUsize};

use fearless_simd::{Level, Simd, SimdBase, dispatch};
use kithara_sample::{
    Bounded, I24, IntOffset, IntSample, RatioBound, RoundNearest, Sample, SampleError,
    SamplePolicy, SampleRepr, U24,
};
use kithara_test_utils::kithara;

use super::{
    BinaryGain, Kernel, PcmError, Route, Store, Working, add, downmix, routes, scale_add,
    scale_in_place,
};

fn sample<T: SampleRepr>(raw: T::Raw) -> Sample<T> {
    Sample::new(raw).expect("valid fixture")
}

fn gain(mantissa: i64, bits: u32) -> BinaryGain {
    BinaryGain::try_new(mantissa, bits).expect("admitted gain")
}

fn raws<T: SampleRepr, P: SamplePolicy<T>>(samples: &[Sample<T, P>]) -> Vec<T::Raw> {
    samples.iter().map(|s| s.get()).collect()
}

fn raw<T: IntSample>(centered: i128) -> T::Raw {
    T::to_raw(T::from_i128_checked(centered + T::EQUILIBRIUM_I128).expect("fixture code"))
}

fn integer_routes<T: IntSample + Kernel<Gain = BinaryGain>>(lanes: usize, available: bool)
where
    T::Raw: PartialEq,
{
    let (lo, hi) = (
        T::MIN_I128 - T::EQUILIBRIUM_I128,
        T::MAX_I128 - T::EQUILIBRIUM_I128,
    );
    for len in [0, 1, lanes - 1, lanes, lanes + 1, 2 * lanes + 1] {
        let codes: Vec<_> = [lo, hi, -1, 0, 1].into_iter().cycle().take(len).collect();
        for g in [
            gain(3, 1),
            gain(-3, 1),
            gain(40_001, 1),
            gain(2_147_483_649, 1),
        ] {
            let unsigned = T::DOMAIN == kithara_sample::SampleDomain::UnsignedInt;
            let limit = if T::BIT_DEPTH == 16 {
                i64::from(i16::MAX)
            } else {
                i64::from(i32::MAX)
            };
            let ready = available && (unsigned || g.mantissa() <= limit);
            let expected: Vec<_> = codes
                .iter()
                .map(|c| {
                    let p = c * i128::from(g.mantissa());
                    // Independent half-away law, followed by the explicit saturating store.
                    let q = p / 2 + if p % 2 == 0 { 0 } else { p.signum() };
                    raw::<T>(q.clamp(lo, hi))
                })
                .collect();
            for route in [Route::Scalar, Route::Simd, Route::Default] {
                let mut samples: Vec<_> = codes.iter().map(|&c| sample::<T>(raw::<T>(c))).collect();
                let result = routes::scale_in_place(&mut samples, g, Store::Saturating, route);
                if route == Route::Simd && (!ready || Level::new().is_fallback()) {
                    assert_eq!(result, Err(PcmError::SimdUnavailable));
                } else {
                    let (count, meta) = result.expect("supported route");
                    assert_eq!((count, meta.working), (len, Working::I128));
                    assert_eq!(raws(&samples), expected);
                    if meta.form == Route::Simd {
                        assert_ne!(meta.target, "none");
                    }
                }
            }
        }
    }
}

#[kithara::test]
fn integer_gain_routes_match_independent_codes_in_bodies_and_tails() {
    macro_rules! check {
        ($ty:ty, $vec:ident, $ready:expr) => {{
            fn width<S: Simd>(_: S) -> usize { S::$vec::LEN }
            let lanes = dispatch!(Level::new(), simd => width(simd));
            integer_routes::<$ty>(lanes, $ready);
        }};
    }
    check!(i8, i8s, false);
    check!(u8, u8s, false);
    check!(i16, i16s, crate::backend::route::simd_target() != "sse2");
    check!(u16, u16s, true);
    check!(I24, i32s, !cfg!(target_arch = "aarch64"));
    check!(U24, u32s, true);
    check!(i32, i32s, !cfg!(target_arch = "aarch64"));
    check!(u32, u32s, true);
    check!(i64, i64s, false);
    check!(u64, u64s, false);
}

#[kithara::test]
fn wide_codes_keep_low_bits_cancellation_and_one_final_round() {
    let mut signed = [sample::<i64>(9_007_199_254_740_993)];
    scale_in_place(&mut signed, gain(3, 1), Store::Checked).unwrap();
    assert_eq!(raws(&signed), [13_510_798_882_111_490]);
    let mut acc = [sample::<i64>(9_007_199_254_740_993)];
    scale_add(&[sample::<i64>(1)], gain(1, 1), &mut acc, Store::Checked).unwrap();
    assert_eq!(raws(&acc), [9_007_199_254_740_994]);
    let mut unsigned = [sample::<u64>((1 << 63) + 3)];
    scale_in_place(&mut unsigned, gain(3, 1), Store::Checked).unwrap();
    assert_eq!(raws(&unsigned), [(1 << 63) + 5]);
    scale_add(
        &[sample::<u64>((1 << 63) - 5)],
        BinaryGain::unity(),
        &mut unsigned,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(raws(&unsigned), [1 << 63]);
    let mut pair = [sample::<i64>(i64::MIN)];
    add(&[sample::<i64>(i64::MAX)], &mut pair, Store::Checked).unwrap();
    assert_eq!(raws(&pair), [-1]);
    let three = NonZeroUsize::new(3).unwrap();
    downmix(
        &[i64::MAX, i64::MAX, i64::MIN].map(sample::<i64>),
        three,
        &mut pair,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(raws(&pair), [3_074_457_345_618_258_602]);
    let before = pair;
    assert_eq!(
        scale_add(&[sample::<i64>(1)], gain(1, 126), &mut pair, Store::Checked),
        Err(PcmError::BoundExceeded)
    );
    assert_eq!(pair, before);
    let mut endpoints = [i64::MIN, 1, i64::MAX].map(sample::<i64>);
    let before = endpoints;
    scale_add(
        &[sample::<i64>(0); 3],
        gain(0, 64),
        &mut endpoints,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(endpoints, before);
    assert_eq!(gain(2, 1), BinaryGain::unity());
    assert_eq!(BinaryGain::try_new(1, 127), Err(PcmError::InvalidGain));
    assert_eq!(RoundNearest::ratio(i128::MIN, NonZeroU128::MIN), i128::MIN);
    assert_eq!(RoundNearest::ratio(i128::MIN, NonZeroU128::MAX), -1);
    assert_eq!(RoundNearest::ratio(i128::MAX, NonZeroU128::MAX), 0);
}

#[kithara::test]
fn checked_failures_preserve_body_tail_and_poisoned_suffix() {
    type P = Bounded<IntOffset<100>>;
    for route in [Route::Scalar, Route::Simd] {
        for failure in [7, 32] {
            let mut samples = [Sample::<i16, P>::new(10).unwrap(); 34];
            *samples.get_mut(failure).unwrap() = Sample::new(80).unwrap();
            let before = samples;
            let result = routes::scale_in_place(
                samples.get_mut(..33).unwrap(),
                gain(2, 0),
                Store::Checked,
                route,
            );
            if route == Route::Simd && Level::new().is_fallback() {
                assert_eq!(result, Err(PcmError::SimdUnavailable));
            } else {
                assert!(
                    matches!(result, Err(PcmError::Sample { index, source: SampleError::OutOfRange }) if index == failure)
                );
            }
            assert_eq!(samples, before);
        }
    }
    let mut acc = [Sample::<i16, P>::new(10).unwrap(); 3];
    let input = [10, 10, 95].map(|v| Sample::<i16, P>::new(v).unwrap());
    let before = acc;
    assert!(add(&input, &mut acc, Store::Checked).is_err());
    assert_eq!(acc, before);
    assert!(scale_add(&input, gain(1, 0), &mut acc, Store::Checked).is_err());
    assert_eq!(acc, before);
    let mut bounded = [0.25, 0.75].map(|v| Sample::<f64, Bounded<RatioBound<1>>>::new(v).unwrap());
    let before = bounded;
    assert!(scale_in_place(&mut bounded, 2.0, Store::Checked).is_err());
    assert_eq!(bounded, before);
}

#[derive(Clone, Copy)]
struct Reject;
impl SamplePolicy<i16> for Reject {
    const IS_FULL_SCALE_COMPATIBLE: bool = false;
    fn validate() -> Result<(), SampleError> {
        Ok(())
    }
    fn check(value: i16) -> Result<(), SampleError> {
        if value.unsigned_abs() > 50 || value == 30 {
            Err(SampleError::OutOfRange)
        } else {
            Ok(())
        }
    }
    fn clip(value: i16) -> Result<i16, SampleError> {
        Self::check(value).map(|()| value)
    }
}

#[kithara::test]
fn saturating_policy_rejection_is_atomic_for_every_expression() {
    let s = |v| Sample::<i16, Reject>::new(v).unwrap();
    let mut acc = [s(10), s(10), s(40)];
    let before = raws(&acc);
    assert!(scale_in_place(&mut acc, gain(2, 0), Store::Saturating).is_err());
    assert_eq!(raws(&acc), before);
    assert!(add(&[s(1), s(1), s(20)], &mut acc, Store::Saturating).is_err());
    assert_eq!(raws(&acc), before);
    assert!(
        scale_add(
            &[s(1), s(1), s(20)],
            gain(1, 0),
            &mut acc,
            Store::Saturating
        )
        .is_err()
    );
    assert_eq!(raws(&acc), before);
    assert!(
        downmix(
            &[s(10), s(10), s(10), s(10), s(20), s(40)],
            NonZeroUsize::new(2).unwrap(),
            &mut acc,
            Store::Saturating
        )
        .is_err()
    );
    assert_eq!(raws(&acc), before);
}

#[kithara::test]
fn native_float_routes_keep_precision_fusion_and_signed_zero() {
    macro_rules! check {
        ($ty:ty, $working:expr) => {{
            let x = 1.0 + <$ty>::EPSILON;
            let g = 1.0 - <$ty>::EPSILON;
            let input: Vec<_> = [-0.0, <$ty>::from_bits(1), x, -1.0]
                .into_iter()
                .cycle()
                .take(33)
                .map(sample::<$ty>)
                .collect();
            for route in [Route::Scalar, Route::Simd] {
                let mut output = input.clone();
                let result = routes::scale_in_place(&mut output, g, Store::Checked, route);
                if route == Route::Simd && Level::new().is_fallback() {
                    assert_eq!(result, Err(PcmError::SimdUnavailable));
                    continue;
                }
                let (_, meta) = result.unwrap();
                assert_eq!(meta.working, $working);
                assert!(
                    output
                        .iter()
                        .zip(&input)
                        .all(|(a, b)| a.get().to_bits() == (b.get() * g).to_bits())
                );
                routes::add(&input, &mut output, Store::Checked, route).unwrap();
                assert!(
                    output
                        .iter()
                        .zip(&input)
                        .all(|(a, b)| a.get().to_bits() == ((b.get() * g) + b.get()).to_bits())
                );
                output.fill(sample::<$ty>(-1.0));
                let result = routes::scale_add(&input, g, &mut output, Store::Checked, route);
                if matches!(result, Err(PcmError::SimdUnavailable)) {
                    assert_eq!(route, Route::Simd);
                    continue;
                }
                result.unwrap();
                assert!(
                    output
                        .iter()
                        .zip(&input)
                        .all(|(a, b)| a.get().to_bits() == b.get().mul_add(g, -1.0).to_bits())
                );
                assert_ne!(x.mul_add(g, -1.0).to_bits(), (x * g - 1.0).to_bits());
            }
            let mut mono = [sample::<$ty>(0.0)];
            downmix(
                &[sample::<$ty>(-0.0)],
                NonZeroUsize::MIN,
                &mut mono,
                Store::Checked,
            )
            .unwrap();
            assert_eq!(
                mono.first().unwrap().get().to_bits(),
                (-0.0 as $ty).to_bits()
            );
        }};
    }
    check!(f32, Working::F32);
    check!(f64, Working::F64);
}
