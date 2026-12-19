use std::num::NonZeroUsize;

use fearless_simd::Level;
use kithara_sample::{I24, Sample, SampleError, U24};
use kithara_test_utils::kithara;

use super::{
    BinaryGain, PcmError, Route, Store, Working, add, downmix,
    run::{add_kernel, scale_kernel},
    scale_add, scale_in_place,
};

const POISON: i16 = 1234;
const THREE: NonZeroUsize = NonZeroUsize::MIN.saturating_add(2);
const TWO: NonZeroUsize = NonZeroUsize::MIN.saturating_add(1);

fn sample<T: kithara_sample::SampleRepr>(raw: T::Raw) -> Sample<T> {
    Sample::new(raw).expect("valid fixture")
}

fn gain(mantissa: i64, bits: u32) -> BinaryGain {
    BinaryGain::new(mantissa, bits).expect("admitted gain")
}

fn first<T: kithara_sample::SampleRepr>(samples: &[Sample<T>]) -> T::Raw {
    samples.first().copied().map(Sample::get).expect("sample")
}

fn raws<T: kithara_sample::SampleRepr>(samples: &[Sample<T>]) -> Vec<T::Raw> {
    samples.iter().copied().map(Sample::get).collect()
}

fn round_div(code: i128, divisor: i128) -> i128 {
    let q = code.checked_div(divisor).expect("div");
    let r = code.checked_rem(divisor).expect("rem");
    if r.unsigned_abs().saturating_mul(2) >= divisor.unsigned_abs() {
        q.saturating_add(code.signum())
    } else {
        q
    }
}

fn oracle_scale(centered: i128, g: BinaryGain) -> i128 {
    let product = centered.checked_mul(i128::from(g.mantissa())).expect("product");
    if g.fractional_bits() == 0 {
        product
    } else {
        round_div(product, 1_i128.checked_shl(g.fractional_bits()).expect("shift"))
    }
}

fn scaled<T: kithara_sample::SampleRepr + super::gain::TypedPcm<Gain = BinaryGain>>(
    raw: T::Raw,
    g: BinaryGain,
) -> T::Raw {
    let mut s = [sample::<T>(raw)];
    scale_in_place(&mut s, g, Store::Checked).expect("scale");
    first(&s)
}

#[kithara::test]
fn integer_oracles_cover_all_integer_formats() {
    assert_eq!(BinaryGain::new(1, 127), Err(PcmError::InvalidGain));
    let g = gain(3, 1);
    assert_eq!(i128::from(scaled::<i8>(-5, g)), oracle_scale(-5, g));
    assert_eq!(i128::from(scaled::<u8>(130, g)), oracle_scale(2, g).saturating_add(128));
    assert_eq!(i128::from(scaled::<i16>(5, g)), oracle_scale(5, g));
    assert_eq!(scaled::<u16>(32_770, gain(1, 1)), 32_769);
    assert_eq!(i128::from(scaled::<I24>(-9, g)), oracle_scale(-9, g));
    assert_eq!(
        i128::from(scaled::<U24>(8_388_613, g)),
        oracle_scale(5, g).saturating_add(8_388_608)
    );
    let u = BinaryGain::unity();
    assert_eq!(scaled::<i32>(16_777_217, u), 16_777_217);
    assert_eq!(scaled::<u32>(2_147_483_657, u), 2_147_483_657);
    assert_eq!(scaled::<i64>(9_007_199_254_740_993, u), 9_007_199_254_740_993);
    assert_eq!(scaled::<u64>(9_223_372_036_854_775_811, u), 9_223_372_036_854_775_811);
}

#[kithara::test]
fn float_cancel_atomic_unity_and_routes() {
    let mut f32s = [sample::<f32>(0.5)];
    let (_, meta32) = scale_kernel(&mut f32s, 0.5, Store::Checked, Route::Scalar).expect("f32");
    assert_eq!(meta32.working(), Working::F32);
    assert_eq!(first(&f32s).to_bits(), 0.25_f32.to_bits());
    let x = 1.0 + f64::from_bits(1);
    let mut f64s = [sample::<f64>(x)];
    let (_, meta64) = scale_kernel(&mut f64s, x, Store::Checked, Route::Scalar).expect("f64");
    assert_eq!(meta64.working(), Working::F64);
    let n32 = num_traits::cast::<f64, f32>(x).expect("narrow");
    assert_ne!(first(&f64s).to_bits(), f64::from(n32 * n32).to_bits());
    let input = [sample::<i16>(30_000), sample::<i16>(30_000), sample::<i16>(-30_000)];
    let mut output = [sample::<i16>(0)];
    downmix(&input, THREE, &mut output, Store::Checked).expect("mix");
    assert_eq!(first(&output), 10_000);
    let unsigned = [sample::<u8>(200), sample::<u8>(200), sample::<u8>(56)];
    let mut out_u = [sample::<u8>(0)];
    downmix(&unsigned, THREE, &mut out_u, Store::Checked).expect("u8");
    assert_eq!(first(&out_u), 152);
    let mut storage = [10, 10, 10, 30_000, POISON].map(sample::<i16>);
    let before = raws(&storage);
    let (active, _) = storage.split_at_mut(4);
    assert!(matches!(
        scale_in_place(active, gain(2, 0), Store::Checked),
        Err(PcmError::Sample {
            index: 3,
            source: SampleError::ArithmeticOverflow | SampleError::OutOfRange
        })
    ));
    assert_eq!(raws(&storage), before);
    let mut sat = [sample::<i16>(30_000), sample::<i16>(-30_000), sample::<i16>(POISON)];
    let (active, tail) = sat.split_at_mut(2);
    scale_in_place(active, gain(2, 0), Store::Saturating).expect("sat");
    assert_eq!(first(active), i16::MAX);
    assert!(tail.iter().all(|s| s.get() == POISON));
    let mut floats = [sample::<f32>(0.5), sample::<f32>(f32::MAX)];
    let kept = raws(&floats);
    assert!(scale_in_place(&mut floats, 2.0, Store::Checked).is_err());
    assert_eq!(raws(&floats), kept);
    let mut acc = [sample::<i16>(1)];
    add(&[sample::<i16>(4)], &mut acc, Store::Checked).expect("add");
    scale_add(&[sample::<i16>(1)], gain(1, 1), &mut acc, Store::Checked).expect("madd");
    assert_eq!(first(&acc), 6);
    let mix = [sample::<i16>(10), sample::<i16>(20), sample::<i16>(-4), sample::<i16>(6)];
    let mut outs = [sample::<i16>(0), sample::<i16>(0)];
    downmix(&mix, TWO, &mut outs, Store::Checked).expect("dm");
    assert_eq!(outs.first().map(Sample::get), Some(15));
    scale_in_place(&mut [sample::<f32>(0.25)], 1.0, Store::Checked).expect("f32u");
    scale_in_place(&mut [sample::<f64>(0.25)], 1.0, Store::Checked).expect("f64u");
    macro_rules! unity {
        ($t:ty, $v:expr) => {{
            let mut s = [sample::<$t>($v)];
            scale_in_place(&mut s, BinaryGain::unity(), Store::Checked).expect(stringify!($t));
            assert_eq!(first(&s), $v);
        }};
    }
    unity!(i8, -3); unity!(u8, 200); unity!(i16, -3); unity!(u16, 40_000); unity!(I24, -9);
    unity!(U24, 9); unity!(i32, -11); unity!(u32, 11); unity!(i64, -13); unity!(u64, 13);
    let mut scalar = [sample::<f32>(0.5)];
    let (_, meta) = scale_kernel(&mut scalar, 2.0, Store::Checked, Route::Scalar).expect("sc");
    assert_eq!((meta.form(), meta.working(), meta.target()), (Route::Scalar, Working::F32, "none"));
    let mut simd = [sample::<f32>(0.5), sample::<f32>(0.25), sample::<f32>(-0.5)];
    if Level::new().is_fallback() {
        assert_eq!(
            scale_kernel(&mut simd, 2.0, Store::Checked, Route::Simd),
            Err(PcmError::SimdUnavailable)
        );
    } else {
        let mut control = simd;
        scale_kernel(&mut control, 2.0, Store::Checked, Route::Scalar).expect("ctl");
        let (_, meta) = scale_kernel(&mut simd, 2.0, Store::Checked, Route::Simd).expect("sd");
        assert_eq!((meta.form(), meta.working()), (Route::Simd, Working::F32));
        assert_ne!(meta.target(), "none");
        assert_eq!(first(&simd).to_bits(), first(&control).to_bits());
    }
    let mut i8s = [sample::<i8>(4)];
    assert_eq!(
        scale_kernel(&mut i8s, BinaryGain::unity(), Store::Checked, Route::Simd),
        Err(PcmError::SimdUnavailable)
    );
    let g = gain(3, 1);
    let mut a = [100, -200, 300, 500, -7].map(sample::<i16>);
    let mut b = a;
    scale_kernel(&mut a, g, Store::Checked, Route::Scalar).expect("i16s");
    if !Level::new().is_fallback() {
        scale_kernel(&mut b, g, Store::Checked, Route::Simd).expect("i16v");
        assert_eq!(raws(&a), raws(&b));
    }
    let mut iacc = [sample::<i32>(4)];
    let (_, meta) =
        add_kernel(&[sample::<i32>(5)], &mut iacc, Store::Checked, Route::Scalar).expect("add");
    assert_eq!(meta.working(), Working::I128);
    let mut mismatch = [sample::<i16>(1)];
    assert_eq!(
        add(&[sample::<i16>(1), sample::<i16>(2)], &mut mismatch, Store::Checked),
        Err(PcmError::LengthMismatch { left: 1, right: 2 })
    );
    let mut samples = [sample::<i8>(-8)];
    scale_in_place(&mut samples, gain(-1, 0), Store::Checked).expect("neg");
    assert_eq!(first(&samples), 8);
}
