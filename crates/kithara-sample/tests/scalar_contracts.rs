#![forbid(unsafe_code)]

use kithara_sample::{
    Bounded, FullScale, I24, IntOffset, RatioBound, Sample, SampleDomain, SampleError,
    SamplePolicy, SampleRepr, SampleSlice, SampleSliceMut, U24, sanitize,
};
use kithara_test_utils::kithara;

type E = SampleError;
type S<T, P = <T as SampleRepr>::DefaultPolicy> = Sample<T, P>;
type H8 = Bounded<RatioBound<8>>;
type Unit = Bounded<RatioBound<1>>;
type U8B50 = Bounded<IntOffset<50>>;

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct I20 {
    raw: i32,
}

impl I20 {
    const MIN: i32 = -(1 << 19);
    const MAX: i32 = (1 << 19) - 1;
}

impl SampleRepr for I20 {
    type Raw = i32;
    type Storage = Self;
    type DefaultPolicy = FullScale;
    const DOMAIN: SampleDomain = SampleDomain::SignedInt;
    const BIT_DEPTH: u16 = 20;
    const EQUILIBRIUM: Self = Self { raw: 0 };
    const ALL_RAW_VALID: bool = false;

    fn try_from_raw(raw: i32) -> Result<Self, E> {
        let ok = (Self::MIN..=Self::MAX).contains(&raw);
        ok.then_some(Self { raw }).ok_or(E::InvalidRawCarrier)
    }

    fn to_raw(s: Self) -> i32 {
        s.raw
    }

    fn sanitize_raw(raw: i32) -> Self {
        Self {
            raw: raw.clamp(Self::MIN, Self::MAX),
        }
    }
}

impl SamplePolicy<I20> for FullScale {
    const IS_FULL_SCALE_COMPATIBLE: bool = true;

    fn validate() -> Result<(), E> {
        Ok(())
    }

    fn check(_: I20) -> Result<(), E> {
        Ok(())
    }

    fn clip(s: I20) -> Result<I20, E> {
        Ok(s)
    }
}

fn eq_sil<T: SampleRepr>(expected: T::Raw)
where
    T::Raw: PartialEq,
{
    assert_eq!(S::<T>::silence().map(Sample::get), Ok(expected));
}

fn bad_pol<T: SampleRepr + PartialEq, P: SamplePolicy<T> + PartialEq>()
where
    T::Storage: PartialEq,
{
    assert_eq!(S::<T, P>::silence(), Err(E::InvalidPolicy));
}

#[kithara::test(native)]
fn all_twelve_builtin_reprs_silence_and_metadata() {
    macro_rules! sil { ($($t:ty => $v:expr),+) => { $(eq_sil::<$t>($v);)+ }; }
    sil!(f32 => 0.0, f64 => 0.0, i8 => 0, i16 => 0, i32 => 0, i64 => 0);
    sil!(u8 => 128, u16 => 32_768, u32 => 1_u32 << 31, u64 => 1_u64 << 63, I24 => 0, U24 => 1 << 23);
    const {
        assert!(
            i16::ALL_RAW_VALID && u8::ALL_RAW_VALID && i64::ALL_RAW_VALID && u64::ALL_RAW_VALID
        );
        assert!(
            !f32::ALL_RAW_VALID
                && !f64::ALL_RAW_VALID
                && !I24::ALL_RAW_VALID
                && !U24::ALL_RAW_VALID
        );
    }
}

#[kithara::test(native)]
fn float_strict_admission_and_invalid_policy_bounds() {
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(S::<f32>::new(bad), Err(E::NonFinite));
    }
    assert_eq!(S::<f64>::new(f64::NEG_INFINITY), Err(E::NonFinite));
    assert_eq!(
        S::<f32>::new(-0.0).map(|s| s.get().to_bits()),
        Ok((-0.0_f32).to_bits())
    );
    assert_eq!(
        S::<f32>::new(f32::from_bits(1)).map(|s| s.get().to_bits()),
        Ok(1)
    );
    bad_pol::<f32, Bounded<RatioBound<0>>>();
    bad_pol::<f32, Bounded<RatioBound<1, 0>>>();
    bad_pol::<i8, Bounded<IntOffset<0>>>();
    bad_pol::<i8, Bounded<IntOffset<128>>>();
    bad_pol::<u8, Bounded<IntOffset<128>>>();
    bad_pol::<I24, Bounded<IntOffset<{ 1 << 23 }>>>();
    bad_pol::<U24, Bounded<IntOffset<{ 1 << 23 }>>>();
}

#[kithara::test(native)]
fn pcm24_upper_bit_rejection_and_wire_roundtrips() {
    for bad in [I24::MIN - 1, I24::MAX + 1, 0x0080_0000] {
        assert_eq!(S::<I24>::new(bad), Err(E::InvalidRawCarrier));
    }
    for bad in [U24::MAX + 1, 0x0100_0000] {
        assert_eq!(S::<U24>::new(bad), Err(E::InvalidRawCarrier));
    }
    for raw in [I24::MIN, -1, 0, 1, 0x12_3456, -0x12_3456, I24::MAX] {
        let v = I24::try_new(raw).expect("valid");
        assert_eq!(I24::from_le_bytes(v.to_le_bytes()), v);
        assert_eq!(I24::from_be_bytes(v.to_be_bytes()), v);
    }
    assert_eq!(I24::try_new(-1).expect("v").to_le_bytes(), [0xff; 3]);
    assert_eq!(
        I24::try_new(I24::MIN).expect("v").to_be_bytes(),
        [0x80, 0, 0]
    );
    for raw in [U24::MIN, 1, 1 << 23, 0xab_cdef, U24::MAX] {
        let v = U24::try_new(raw).expect("valid");
        assert_eq!(U24::from_le_bytes(v.to_le_bytes()), v);
        assert_eq!(U24::from_be_bytes(v.to_be_bytes()), v);
    }
    let u = U24::try_new(0x12_3456).expect("v");
    assert_eq!(
        (u.to_le_bytes(), u.to_be_bytes()),
        ([0x56, 0x34, 0x12], [0x12, 0x34, 0x56])
    );
}

#[kithara::test(native)]
fn float_sanitation_clipping_and_headroom_bits() {
    let (z32, z64) = (0.0_f32.to_bits(), 0.0_f64.to_bits());
    let b32 = [
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        -0.0,
        f32::from_bits(1),
        -f32::from_bits(1),
    ];
    for bad in b32 {
        assert_eq!(sanitize::<f32>(bad).to_bits(), z32);
        assert_eq!(S::<f32>::sanitize(bad).expect("f").get().to_bits(), z32);
    }
    for bad in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -0.0,
        f64::from_bits(1),
    ] {
        assert_eq!(sanitize::<f64>(bad).to_bits(), z64);
    }
    let mp = f32::MIN_POSITIVE;
    assert_eq!(sanitize::<f32>(mp).to_bits(), mp.to_bits());
    assert_eq!(sanitize::<f32>(-0.25_f32).to_bits(), (-0.25_f32).to_bits());
    assert_eq!(
        (sanitize::<I24>(I24::MAX + 10), sanitize::<u8>(200)),
        (I24::MAX, 200)
    );
    assert_eq!(S::<f32, H8>::new(7.5).map(Sample::get), Ok(7.5));
    assert_eq!(S::<f32, H8>::new(8.5), Err(E::OutOfRange));
    assert_eq!(S::<f32, H8>::clipped(12.0).map(Sample::get), Ok(8.0));
    assert_eq!(S::<f32, H8>::clipped(f32::INFINITY), Err(E::NonFinite));
    let loud = S::<f32>::new(-12.0).expect("f");
    assert_eq!(loud.try_into_policy::<H8>(), Err(E::OutOfRange));
    assert_eq!(loud.clip_into_policy::<H8>().map(Sample::get), Ok(-8.0));
    let hi = S::<u8>::new(240).expect("u8");
    assert_eq!(hi.try_into_policy::<U8B50>(), Err(E::OutOfRange));
    assert_eq!(hi.clip_into_policy::<U8B50>().map(Sample::get), Ok(178));
}

#[kithara::test(native)]
fn float_checked_and_saturating_arithmetic() {
    let a = S::<f32, Unit>::new(0.9).expect("a");
    let b = S::<f32, Unit>::new(-1.0).expect("b");
    assert!((a.checked_mul_add(2.0, b).expect("fma").get() - 0.8).abs() < 1e-6);
    assert_eq!(a.checked_div(0.0), Err(E::DivideByZero));
    assert_eq!(a.checked_div(-0.0), Err(E::DivideByZero));
    assert_eq!(a.checked_scale(f32::NAN), Err(E::NonFinite));
    assert_eq!(a.checked_scale(f32::INFINITY), Err(E::NonFinite));
    let max_f = S::<f32>::new(f32::MAX).expect("max");
    assert_eq!(max_f.checked_add(max_f), Err(E::ArithmeticOverflow));
    assert_eq!(max_f.saturating_add(max_f).map(Sample::get), Ok(f32::MAX));
    assert_eq!(a.saturating_scale(f32::MAX).map(Sample::get), Ok(1.0));
    assert_eq!(b.saturating_mul_add(10.0, a).map(Sample::get), Ok(-1.0));
    assert_eq!(a.checked_neg().map(Sample::get), Ok(-0.9));
    assert_eq!(b.saturating_neg().map(Sample::get), Ok(1.0));
}

#[kithara::test(native)]
fn integer_equilibrium_centered_arithmetic_and_custom_i20() {
    let eq8 = S::<u8>::silence().expect("eq8");
    assert_eq!(eq8.checked_add(eq8), Ok(eq8));
    assert_eq!(eq8.checked_sub(eq8), Ok(eq8));
    assert_eq!(eq8.checked_neg(), Ok(eq8));
    let u8_min = S::<u8>::new(0).expect("min");
    assert_eq!(u8_min.checked_neg(), Err(E::ArithmeticOverflow));
    assert_eq!(u8_min.saturating_neg().map(Sample::get), Ok(255));
    let min16 = S::<i16>::new(i16::MIN).expect("min");
    assert_eq!(min16.checked_neg(), Err(E::ArithmeticOverflow));
    assert_eq!(min16.saturating_neg().map(Sample::get), Ok(i16::MAX));
    let (i24_m, i24_1) = (
        S::<I24>::new(I24::MAX).expect("m"),
        S::<I24>::new(1).expect("1"),
    );
    assert_eq!(i24_m.checked_add(i24_1), Err(E::ArithmeticOverflow));
    assert_eq!(i24_m.saturating_add(i24_1).map(Sample::get), Ok(I24::MAX));
    let (u24_e, u24_m) = (
        S::<U24>::silence().expect("e"),
        S::<U24>::new(U24::MAX).expect("m"),
    );
    assert_eq!(u24_e.checked_add(u24_e), Ok(u24_e));
    assert_eq!(u24_m.checked_add(u24_m), Err(E::ArithmeticOverflow));
    assert_eq!(u24_m.saturating_add(u24_m).map(Sample::get), Ok(U24::MAX));
    let mut storage = [S::<I20>::new(10).expect("i20"); 3];
    let mut view = SampleSliceMut::try_from_samples_mut(&mut storage).expect("valid");
    view.fill_silence().expect("silence");
    assert_eq!(view.first().copied().map(Sample::get), Some(0));
    let src = [
        S::<I20>::new(I20::MAX).expect("m"),
        S::<I20>::new(-5).expect("n"),
        S::<I20>::new(5).expect("p"),
    ];
    let sv = SampleSlice::try_from_samples(&src).expect("s");
    view.copy_from(sv).expect("len");
    assert_eq!(&*view, &src);
}
