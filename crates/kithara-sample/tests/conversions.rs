#![forbid(unsafe_code)]
use core::{any::type_name, num::NonZeroU128};

use kithara_sample::{
    Bounded, ConvertFrom, FullScale, I24, IntOffset, RatioBound, RoundNearest, Sample,
    SampleDomain, SampleError, SamplePolicy, SampleRepr, Truncate, U24,
};
use kithara_test_utils::kithara;

type E = SampleError;
type S<T, P = <T as SampleRepr>::DefaultPolicy> = Sample<T, P>;
type TightI = Bounded<IntOffset<16>>;
type Unit = Bounded<RatioBound<1>>;

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct I20 {
    raw: i32,
}

impl SampleRepr for I20 {
    type DefaultPolicy = FullScale;
    type Raw = i32;
    type Storage = Self;
    const ALL_RAW_VALID: bool = false;
    const BIT_DEPTH: u16 = 20;
    const DOMAIN: SampleDomain = SampleDomain::SignedInt;
    const EQUILIBRIUM: Self = Self { raw: 0 };

    fn sanitize_raw(raw: i32) -> Self {
        Self {
            raw: raw.clamp(-(1 << 19), (1 << 19) - 1),
        }
    }

    fn to_raw(s: Self) -> i32 {
        s.raw
    }

    fn try_from_raw(raw: i32) -> Result<Self, E> {
        ((-(1 << 19)..=(1 << 19) - 1).contains(&raw))
            .then_some(Self { raw })
            .ok_or(E::InvalidRawCarrier)
    }
}

impl SamplePolicy<I20> for FullScale {
    const IS_FULL_SCALE_COMPATIBLE: bool = true;

    fn check(_: I20) -> Result<(), E> {
        Ok(())
    }

    fn clip(s: I20) -> Result<I20, E> {
        Ok(s)
    }

    fn validate() -> Result<(), E> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Code {
    F(f64),
    I(i128),
}

trait Probe: SampleRepr {
    fn bits_eq(a: Self::Raw, b: Self::Raw) -> bool;
    fn code(raw: Self::Raw) -> Code;
    fn raw(code: Code) -> Self::Raw;
}

macro_rules! probe_i {
    ($t:ty, $raw:ty) => {
        impl Probe for $t {
            fn code(raw: $raw) -> Code {
                Code::I(i128::from(raw))
            }

            fn raw(code: Code) -> $raw {
                match code {
                    Code::I(v) => <$raw>::try_from(v).expect("PCM conversion contract"),
                    Code::F(_) => unreachable!(),
                }
            }

            fn bits_eq(a: $raw, b: $raw) -> bool {
                a == b
            }
        }
    };
}

macro_rules! probe_f {
    ($t:ty) => {
        impl Probe for $t {
            fn code(raw: $t) -> Code {
                Code::F(f64::from(raw))
            }

            fn raw(code: Code) -> $t {
                match code {
                    Code::F(v) => num_traits::cast(v).expect("PCM conversion contract"),
                    Code::I(_) => unreachable!(),
                }
            }

            fn bits_eq(a: $t, b: $t) -> bool {
                a.to_bits() == b.to_bits()
            }
        }
    };
}

probe_f!(f32);
probe_f!(f64);
probe_i!(i8, i8);
probe_i!(u8, u8);
probe_i!(i16, i16);
probe_i!(u16, u16);
probe_i!(i32, i32);
probe_i!(u32, u32);
probe_i!(i64, i64);
probe_i!(u64, u64);
probe_i!(I24, i32);
probe_i!(U24, u32);

fn is_int<T: SampleRepr>() -> bool {
    T::DOMAIN != SampleDomain::Float
}

fn centered<T: SampleRepr>(raw: i128) -> i128 {
    raw - if T::DOMAIN == SampleDomain::UnsignedInt {
        1 << (T::BIT_DEPTH - 1)
    } else {
        0
    }
}

fn rebias<T: SampleRepr>(code: i128) -> i128 {
    code + if T::DOMAIN == SampleDomain::UnsignedInt {
        1 << (T::BIT_DEPTH - 1)
    } else {
        0
    }
}

fn sat(bits: u16, code: i128) -> i128 {
    code.clamp(-(1 << (bits - 1)), (1 << (bits - 1)) - 1)
}

fn round_shift(mag: u128, drop: u32) -> u128 {
    if drop == 0 {
        return mag;
    }
    let kept = mag >> drop;
    let rnd = (mag >> (drop - 1)) & 1;
    let sticky = mag & ((1_u128 << (drop - 1)) - 1);
    kept + u128::from(rnd == 1 && (sticky != 0 || kept & 1 == 1))
}

fn nearest_ieee(code: i128, k: u32, mant: u32, bias: i32, sign_shift: u32) -> u64 {
    if code == 0 {
        return 0;
    }
    let mag = code.unsigned_abs();
    let msb = 127 - mag.leading_zeros();
    let mut exp = i32::try_from(msb).expect("PCM conversion contract")
        - i32::try_from(k).expect("PCM conversion contract");
    let width = mant + 1;
    let mut sig = if msb < width {
        mag << (width - 1 - msb)
    } else {
        round_shift(mag, msb + 1 - width)
    };
    if sig == 1_u128 << width {
        sig >>= 1;
        exp += 1;
    }
    (u64::from(code < 0) << sign_shift)
        | (u64::try_from(exp + bias).expect("PCM conversion contract") << mant)
        | (u64::try_from(sig).expect("PCM conversion contract") & ((1_u64 << mant) - 1))
}

fn oracle<S: Probe, D: Probe>(src: S::Raw, nearest: bool) -> Result<D::Raw, E> {
    let out = match (S::code(src), is_int::<S>(), is_int::<D>()) {
        (Code::I(raw), true, true) => {
            let c0 = centered::<S>(raw);
            let (sb, db) = (S::BIT_DEPTH, D::BIT_DEPTH);
            let c = if db >= sb {
                c0 << (db - sb)
            } else {
                let div = 1_i128 << (sb - db);
                let q = c0 / div;
                let r = c0 % div;
                if nearest && r.abs() * 2 >= div {
                    q + c0.signum()
                } else {
                    q
                }
            };
            Code::I(rebias::<D>(sat(db, c)))
        }
        (Code::F(v), false, true) => {
            let scale = 2.0_f64.powi(i32::from(D::BIT_DEPTH) - 1);
            let scaled = v * scale;
            let q = if nearest {
                scaled.round()
            } else {
                scaled.trunc()
            };
            Code::I(rebias::<D>(sat(
                D::BIT_DEPTH,
                num_traits::cast(q.clamp(-scale, scale)).expect("PCM conversion contract"),
            )))
        }
        (Code::I(raw), true, false) => {
            let c = centered::<S>(raw);
            let k = u32::from(S::BIT_DEPTH) - 1;
            if D::BIT_DEPTH == 32 {
                let bits = u32::try_from(nearest_ieee(c, k, 23, 127, 31))
                    .expect("PCM conversion contract");
                Code::F(f64::from(f32::from_bits(bits)))
            } else {
                Code::F(f64::from_bits(nearest_ieee(c, k, 52, 1023, 63)))
            }
        }
        (Code::F(v), false, false) if D::BIT_DEPTH == 32 => {
            if v.abs() > f64::from(f32::MAX) {
                return Err(E::OutOfRange);
            }
            Code::F(f64::from(
                num_traits::cast::<_, f32>(v).expect("PCM conversion contract"),
            ))
        }
        (Code::F(v), false, false) => Code::F(v),
        _ => unreachable!(),
    };
    Ok(D::raw(out))
}

fn check_near<Src: Probe, Dst: Probe>(raw: Src::Raw)
where
    Sample<Dst>: ConvertFrom<Sample<Src>, RoundNearest>,
{
    let src = Sample::<Src>::new(raw).expect("PCM conversion contract");
    let got: Sample<Dst> = src
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    let expected = oracle::<Src, Dst>(raw, true).expect("PCM conversion contract");
    assert!(
        Dst::bits_eq(got.get(), expected),
        "RoundNearest {}({raw:?}) to {}: expected {expected:?}, got {got:?}",
        type_name::<Src>(),
        type_name::<Dst>()
    );
}

fn check_trunc<Src: Probe, Dst: Probe>(raw: Src::Raw)
where
    Sample<Dst>: ConvertFrom<Sample<Src>, Truncate>,
{
    let got: Sample<Dst> = Sample::<Src>::new(raw)
        .expect("PCM conversion contract")
        .try_convert(Truncate)
        .expect("PCM conversion contract");
    let expected = oracle::<Src, Dst>(raw, false).expect("PCM conversion contract");
    assert!(
        Dst::bits_eq(got.get(), expected),
        "Truncate {}({raw:?}) to {}: expected {expected:?}, got {got:?}",
        type_name::<Src>(),
        type_name::<Dst>()
    );
}

macro_rules! dsts {
    ($src:ty, $raw:expr) => {
        check_near::<$src, f32>($raw);
        check_near::<$src, f64>($raw);
        check_near::<$src, i8>($raw);
        check_near::<$src, u8>($raw);
        check_near::<$src, i16>($raw);
        check_near::<$src, u16>($raw);
        check_near::<$src, I24>($raw);
        check_near::<$src, U24>($raw);
        check_near::<$src, i32>($raw);
        check_near::<$src, u32>($raw);
        check_near::<$src, i64>($raw);
        check_near::<$src, u64>($raw);
        check_trunc::<$src, i8>($raw);
        check_trunc::<$src, u8>($raw);
        check_trunc::<$src, i16>($raw);
        check_trunc::<$src, u16>($raw);
        check_trunc::<$src, I24>($raw);
        check_trunc::<$src, U24>($raw);
        check_trunc::<$src, i32>($raw);
        check_trunc::<$src, u32>($raw);
        check_trunc::<$src, i64>($raw);
        check_trunc::<$src, u64>($raw);
    };
}

trait AmbiguousIfFrom<A, Src> {
    const CHECK: bool = true;
}

impl<Dst, Src> AmbiguousIfFrom<(), Src> for Dst {}
impl<Dst: From<Src>, Src> AmbiguousIfFrom<u8, Src> for Dst {}

trait AmbiguousIfConvert<A, Src, Mode> {
    const CHECK: bool = true;
}

impl<Dst, Src, Mode> AmbiguousIfConvert<(), Src, Mode> for Dst {}
impl<Dst: ConvertFrom<Src, Mode>, Src, Mode> AmbiguousIfConvert<u8, Src, Mode> for Dst {}

macro_rules! not_from {
    ($dst:ty, $src:ty) => {
        const _: bool = <$dst as AmbiguousIfFrom<_, $src>>::CHECK;
    };
}

macro_rules! not_cvt {
    ($dst:ty, $src:ty, $mode:ty) => {
        const _: bool = <$dst as AmbiguousIfConvert<_, $src, $mode>>::CHECK;
    };
}

macro_rules! no_from {
    ($src:ty => $($dst:ty),+) => { $(not_from!(S<$dst>, S<$src>);)+ };
}

no_from!(i16 => i8, u8);
no_from!(u16 => i8, u8);
no_from!(I24 => i8, u8, i16, u16);
no_from!(U24 => i8, u8, i16, u16);
no_from!(i32 => i8, u8, i16, u16, I24, U24, f32);
no_from!(u32 => i8, u8, i16, u16, I24, U24, f32);
no_from!(i64 => i8, u8, i16, u16, I24, U24, i32, u32, f32, f64);
no_from!(u64 => i8, u8, i16, u16, I24, U24, i32, u32, f32, f64);
no_from!(f32 => i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);
no_from!(f64 => f32, i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);
not_from!(S<i32>, S<I20>);
not_from!(S<f32>, S<I20>);
not_from!(S<I20>, S<i16>);
not_from!(S<f32, Unit>, S<i16>);
not_from!(S<f32, Unit>, S<f32>);
not_from!(S<f64, Unit>, S<f32>);
not_from!(S<i16, TightI>, S<i16>);
not_from!(S<f32>, S<i16, TightI>);
not_cvt!(S<f32>, S<f64>, Truncate);
not_cvt!(S<f64>, S<i32>, Truncate);
not_cvt!(S<f32>, S<i64>, Truncate);
not_cvt!(S<i16>, S<I20>, RoundNearest);
not_cvt!(S<I20>, S<i16>, Truncate);

macro_rules! matrix_src {
    ($src:ty, $raws:expr) => {
        for raw in $raws {
            dsts!($src, raw);
        }
    };
}

macro_rules! exact_row {
    ($dst:ty; $($src:ty),+) => {
        $(assert_eq!(
            S::<$dst>::from(S::<$src>::silence().expect("PCM conversion contract")).get(),
            S::<$dst>::silence().expect("PCM conversion contract").get()
        );)+
    };
}

#[kithara::test(native)]
fn exact_matrix_has_infallible_bounds() {
    exact_row!(i8; i8, u8);
    exact_row!(u8; i8, u8);
    exact_row!(i16; i8, u8, i16, u16);
    exact_row!(u16; i8, u8, i16, u16);
    exact_row!(I24; i8, u8, i16, u16, I24, U24);
    exact_row!(U24; i8, u8, i16, u16, I24, U24);
    exact_row!(i32; i8, u8, i16, u16, I24, U24, i32, u32);
    exact_row!(u32; i8, u8, i16, u16, I24, U24, i32, u32);
    exact_row!(i64; i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);
    exact_row!(u64; i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);
    exact_row!(f32; i8, u8, i16, u16, I24, U24, f32);
    exact_row!(f64; i8, u8, i16, u16, I24, U24, i32, u32, f32, f64);
}

#[kithara::test(native)]
fn twelve_by_twelve_default_policy_matrix() {
    let mid24 = 1_u32 << 23;
    let mid32 = 1_u32 << 31;
    let mid64 = 1_u64 << 63;
    matrix_src!(i8, [i8::MIN, -1, 0, 1, i8::MAX]);
    matrix_src!(u8, [0_u8, 1, 127, 128, 129, 255]);
    matrix_src!(i16, [i16::MIN, -1, 0, 1, i16::MAX]);
    matrix_src!(u16, [0_u16, 1, 32767, 32768, 32769, 65535]);
    matrix_src!(I24, [I24::MIN, -1, 0, 1, I24::MAX]);
    matrix_src!(U24, [0, 1, mid24 - 1, mid24, mid24 + 1, U24::MAX]);
    matrix_src!(i32, [i32::MIN, -1, 0, 1, i32::MAX]);
    matrix_src!(u32, [0, 1, mid32 - 1, mid32, mid32 + 1, u32::MAX]);
    matrix_src!(i64, [i64::MIN, -1, 0, 1, i64::MAX]);
    matrix_src!(u64, [0, 1, mid64 - 1, mid64, mid64 + 1, u64::MAX]);
    matrix_src!(f32, [-1.0_f32, -0.0, 0.0, 0.5, 1.0, 1.5]);
    matrix_src!(f64, [-1.0_f64, -0.0, 0.0, 0.5, 1.0, 1.5]);
}

#[kithara::test(native)]
fn pcm64_narrowing_checks_both_sides_of_integer_and_float_ties() {
    let midpoint = 1_u64 << 63;
    let integer_halves = [8, 16, 24, 32].map(|bits| 1_i64 << (63 - bits));
    let float_halves =
        [f32::MANTISSA_DIGITS, f64::MANTISSA_DIGITS].map(|bits| 1_i64 << (62 - bits));
    for half_step in integer_halves.into_iter().chain(float_halves) {
        for tie in [
            half_step,
            (1_i64 << 62) + half_step,
            (1_i64 << 62) + 3 * half_step,
            i64::MAX - half_step + 1,
        ] {
            for magnitude in [tie - 1, tie, tie + 1] {
                matrix_src!(i64, [-magnitude, magnitude]);
                let offset = magnitude.unsigned_abs();
                matrix_src!(u64, [midpoint - offset, midpoint + offset]);
            }
        }
    }
}

#[kithara::test(native)]
fn ratio_rounding_keeps_full_width_for_odd_divisors_and_signed_ties() {
    for (code, divisor, expected) in [
        (i128::MIN, 1, i128::MIN),
        (i128::MIN, u128::MAX, -1),
        (i128::MAX, u128::MAX, 0),
        (i128::MAX - 1, u128::MAX - 1, 0),
        (i128::MAX, u128::MAX - 1, 1),
        (-i128::MAX, u128::MAX - 1, -1),
        (4, 3, 1),
        (5, 3, 2),
        (-4, 3, -1),
        (-5, 3, -2),
    ] {
        let divisor = NonZeroU128::new(divisor).expect("positive divisor");
        assert_eq!(RoundNearest::ratio(code, divisor), expected);
    }
}

#[kithara::test(native)]
fn exhaustive_eight_and_sixteen_bit_codes() {
    for code in i8::MIN..=i8::MAX {
        let src = S::<i8>::new(code).expect("PCM conversion contract");
        assert_eq!(
            S::<u8>::from(src).get(),
            u8::from_ne_bytes(code.to_ne_bytes()) ^ 0x80
        );
        assert_eq!(S::<i8>::from(S::<u8>::from(src)).get(), code);
        assert_eq!(
            S::<f32>::from(src).get().to_bits(),
            (f32::from(code) / 128.0).to_bits()
        );
        assert_eq!(S::<i16>::from(src).get(), i16::from(code) << 8);
    }
    for code in 0_u8..=255 {
        let src = S::<u8>::new(code).expect("PCM conversion contract");
        assert_eq!(
            S::<i8>::from(src).get(),
            i8::from_ne_bytes((code ^ 0x80).to_ne_bytes())
        );
        assert_eq!(S::<u16>::from(src).get(), u16::from(code) << 8);
        let c = i16::from(code) - 128;
        assert_eq!(
            S::<f32>::from(src).get().to_bits(),
            (f32::from(c) / 128.0).to_bits()
        );
    }
    for code in i16::MIN..=i16::MAX {
        let src = S::<i16>::new(code).expect("PCM conversion contract");
        assert_eq!(
            S::<f32>::from(src).get().to_bits(),
            (f32::from(code) / 32768.0).to_bits()
        );
        assert_eq!(
            S::<u16>::from(src).get(),
            u16::from_ne_bytes(code.to_ne_bytes()) ^ 0x8000
        );
        let n: S<i8> = src
            .try_convert(RoundNearest)
            .expect("PCM conversion contract");
        let t: S<i8> = src.try_convert(Truncate).expect("PCM conversion contract");
        let q = i32::from(code) / 256;
        let r = i32::from(code) % 256;
        let near = q + if r.abs() * 2 >= 256 {
            i32::from(code).signum()
        } else {
            0
        };
        assert_eq!(
            i16::from(n.get()),
            i16::try_from(near.clamp(-128, 127)).expect("PCM conversion contract")
        );
        assert_eq!(
            i16::from(t.get()),
            i16::try_from(q.clamp(-128, 127)).expect("PCM conversion contract")
        );
    }
    for code in 0_u16..=u16::MAX {
        let src = S::<u16>::new(code).expect("PCM conversion contract");
        let c = i32::from(code) - 32768;
        assert_eq!(i32::from(S::<i16>::from(src).get()), c);
        assert_eq!(
            S::<f32>::from(src).get().to_bits(),
            (num_traits::cast::<_, f32>(c).expect("PCM conversion contract") / 32768.0).to_bits(),
        );
    }
}

#[kithara::test(native)]
fn pcm24_extremes_midpoint_neighbors_and_wire_sign_extension() {
    for raw in [I24::MIN, -1, 0, 1, I24::MAX] {
        let s = S::<I24>::new(raw).expect("PCM conversion contract");
        assert_eq!(
            S::<U24>::from(s).get(),
            u32::try_from(i64::from(raw) + (1 << 23)).expect("PCM conversion contract")
        );
        assert_eq!(S::<I24>::from(S::<U24>::from(s)).get(), raw);
        assert_eq!(S::<i32>::from(s).get(), raw << 8);
        assert_eq!(
            S::<f32>::from(s).get().to_bits(),
            (num_traits::cast::<_, f32>(raw).expect("PCM conversion contract") / 8_388_608.0)
                .to_bits(),
        );
    }
    assert_eq!(I24::from_le_bytes([0xff, 0xff, 0xff]).get(), -1);
    assert_eq!(
        S::<i32>::from(S::<I24>::new(-1).expect("PCM conversion contract")).get(),
        -256
    );
    for raw in [U24::MIN, (1 << 23) - 1, 1 << 23, (1 << 23) + 1, U24::MAX] {
        let s = S::<U24>::new(raw).expect("PCM conversion contract");
        assert_eq!(
            S::<I24>::from(s).get(),
            i32::try_from(raw).expect("PCM conversion contract") - (1 << 23)
        );
        let c = i32::try_from(raw).expect("PCM conversion contract") - (1 << 23);
        assert_eq!(
            S::<f32>::from(s).get().to_bits(),
            (num_traits::cast::<_, f32>(c).expect("PCM conversion contract") / 8_388_608.0)
                .to_bits(),
        );
    }
}

#[kithara::test(native)]
fn wide_integer_counterexamples_and_equilibrium() {
    let m1: S<i16> = S::<i32>::new(-1)
        .expect("PCM conversion contract")
        .try_convert(Truncate)
        .expect("PCM conversion contract");
    assert_eq!(m1.get(), 0);
    let p: S<i16> = S::<i32>::new(32768)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    let n: S<i16> = S::<i32>::new(-32768)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    assert_eq!((p.get(), n.get()), (1, -1));
    let wide = (1_i64 << 62) + (1 << 31) - 1;
    let r: S<i32> = S::<i64>::new(wide)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    assert_eq!(r.get(), 1 << 30);
    let fsrc = (1_i64 << 62) + (1 << 38) + 1;
    let f: S<f32> = S::<i64>::new(fsrc)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    assert_eq!(f.get().to_bits(), 0.5_f32.next_up().to_bits());
    assert_eq!(
        S::<u16>::from(S::<u8>::new(0).expect("PCM conversion contract")).get(),
        0
    );
    assert_eq!(
        S::<u16>::from(S::<u8>::new(128).expect("PCM conversion contract")).get(),
        32768
    );
    assert_eq!(
        S::<f32>::from(S::<u8>::new(128).expect("PCM conversion contract"))
            .get()
            .to_bits(),
        0
    );
}

#[kithara::test(native)]
fn float_quantization_ties_and_rails() {
    let half = 0.5 / 32768.0;
    let rp: S<i16> = S::<f32>::new(half)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    let rn: S<i16> = S::<f32>::new(-half)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    let tp: S<i16> = S::<f32>::new(half)
        .expect("PCM conversion contract")
        .try_convert(Truncate)
        .expect("PCM conversion contract");
    let tn: S<i16> = S::<f32>::new(-half)
        .expect("PCM conversion contract")
        .try_convert(Truncate)
        .expect("PCM conversion contract");
    assert_eq!((rp.get(), rn.get(), tp.get(), tn.get()), (1, -1, 0, 0));
    let z: S<i16> = S::<f32>::new(0.0)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    assert_eq!(z.get(), 0);
    let hi: S<i16> = S::<f32>::new(1.0)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    let lo: S<i16> = S::<f32>::new(-1.0)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    let ov: S<i16> = S::<f64>::new(2.0)
        .expect("PCM conversion contract")
        .try_convert(Truncate)
        .expect("PCM conversion contract");
    assert_eq!(
        (hi.get(), lo.get(), ov.get()),
        (i16::MAX, i16::MIN, i16::MAX)
    );
}

fn check_pcm64(amplitude: f64, nearest: (i64, u64), truncated: (i64, u64)) {
    let src = S::<f64>::new(amplitude).expect("finite amplitude");
    assert_eq!(
        src.try_convert::<S<i64>, _>(RoundNearest).map(Sample::get),
        Ok(nearest.0)
    );
    assert_eq!(
        src.try_convert::<S<u64>, _>(RoundNearest).map(Sample::get),
        Ok(nearest.1)
    );
    assert_eq!(
        src.try_convert::<S<i64>, _>(Truncate).map(Sample::get),
        Ok(truncated.0)
    );
    assert_eq!(
        src.try_convert::<S<u64>, _>(Truncate).map(Sample::get),
        Ok(truncated.1)
    );
}

#[kithara::test(native)]
fn pcm64_quantizes_half_codes_before_unsigned_rebias() {
    let half = 2.0_f64.powi(-64);
    let midpoint = 1_u64 << 63;
    for (amplitude, signed, unsigned) in [
        (-half.next_up(), -1, midpoint - 1),
        (-half, -1, midpoint - 1),
        (-half.next_down(), 0, midpoint),
        (half.next_down(), 0, midpoint),
        (half, 1, midpoint + 1),
        (half.next_up(), 1, midpoint + 1),
    ] {
        check_pcm64(amplitude, (signed, unsigned), (0, midpoint));
    }
}

#[kithara::test(native)]
fn finite_extremes_and_inner_neighbors_keep_all_pcm64_bits() {
    for (amplitude, signed, unsigned) in [
        (f64::MIN, i64::MIN, 0),
        (-1.0, i64::MIN, 0),
        ((-1.0_f64).next_up(), i64::MIN + 1024, 1024),
        (1.0_f64.next_down(), i64::MAX - 1023, u64::MAX - 1023),
        (1.0, i64::MAX, u64::MAX),
        (f64::MAX, i64::MAX, u64::MAX),
    ] {
        check_pcm64(amplitude, (signed, unsigned), (signed, unsigned));
    }
}

#[kithara::test(native)]
fn float_widening_narrowing_headroom_and_zero() {
    assert_eq!(
        S::<f64>::from(S::<f32>::new(-0.0).expect("PCM conversion contract"))
            .get()
            .to_bits(),
        (-0.0_f64).to_bits()
    );
    let back: S<f32> = S::<f64>::new(-0.0)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    assert_eq!(back.get().to_bits(), (-0.0_f32).to_bits());
    let sub = S::<f32>::new(f32::from_bits(1)).expect("PCM conversion contract");
    assert_eq!(
        S::<f64>::from(sub).get().to_bits(),
        f64::from(f32::from_bits(1)).to_bits()
    );
    let tiny: S<f32> = S::<f64>::new(f64::from_bits(1))
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    assert_eq!(tiny.get().to_bits(), 0);
    assert_eq!(
        S::<f64>::from(S::<f32>::new(1.5).expect("PCM conversion contract")).get(),
        1.5
    );
    let head: S<f32> = S::<f64>::new(1.5)
        .expect("PCM conversion contract")
        .try_convert(RoundNearest)
        .expect("PCM conversion contract");
    assert_eq!(head.get(), 1.5);
    for bound in [f32::MIN, f32::MAX] {
        let limit = f64::from(bound);
        let edge = S::<f64>::new(limit).expect("finite boundary");
        assert_eq!(
            edge.try_convert::<S<f32>, _>(RoundNearest).map(Sample::get),
            Ok(bound)
        );
        let outside = limit.abs().next_up().copysign(limit);
        let over = S::<f64>::new(outside).expect("finite neighbor");
        assert_eq!(
            over.try_convert::<S<f32>, _>(RoundNearest),
            Err(E::OutOfRange)
        );
    }
    assert_eq!(
        S::<f64>::new(f64::MAX)
            .expect("PCM conversion contract")
            .try_convert::<S<f32>, _>(RoundNearest),
        Err(E::OutOfRange)
    );
}

#[kithara::test(native)]
fn bounded_pcm16_checks_quantized_offsets_from_equilibrium() {
    for (units, signed, unsigned) in [(16.5, 16, 32_784), (-16.5, -16, 32_752)] {
        let input = S::<f64>::new(units / 32768.0).expect("finite amplitude");
        assert_eq!(
            input
                .try_convert::<S<i16, TightI>, _>(Truncate)
                .map(Sample::get),
            Ok(signed)
        );
        assert_eq!(
            input
                .try_convert::<S<u16, TightI>, _>(Truncate)
                .map(Sample::get),
            Ok(unsigned)
        );
        assert_eq!(
            input.try_convert::<S<i16, TightI>, _>(RoundNearest),
            Err(E::OutOfRange)
        );
        assert_eq!(
            input.try_convert::<S<u16, TightI>, _>(RoundNearest),
            Err(E::OutOfRange)
        );
    }
}

#[kithara::test(native)]
fn strict_destination_policy_rejects_without_clipping() {
    assert_eq!(
        S::<i16>::new(1000)
            .expect("PCM conversion contract")
            .try_convert::<S<i16, TightI>, _>(RoundNearest),
        Err(E::OutOfRange)
    );
    let wide8 = S::<i8>::new(127).expect("PCM conversion contract");
    assert_eq!(S::<i16>::from(wide8).get(), 32512);
    assert_eq!(
        wide8.try_convert::<S<i16, TightI>, _>(RoundNearest),
        Err(E::OutOfRange)
    );
    assert_eq!(
        S::<f32>::new(1.5)
            .expect("PCM conversion contract")
            .try_convert::<S<f32, Unit>, _>(RoundNearest),
        Err(E::OutOfRange)
    );
}

#[kithara::test(native)]
fn float_narrowing_ties_gradual_underflow_and_invalid_policy() {
    for (input, expected) in [
        (1.0 + 2.0_f64.powi(-24), 1.0_f32),
        (
            1.0 + 3.0 * 2.0_f64.powi(-24),
            f32::from_bits(1.0_f32.to_bits() + 2),
        ),
        (f64::from(f32::from_bits(1)) * 0.5, 0.0),
        (f64::from(f32::from_bits(1)) * 1.5, f32::from_bits(2)),
        (-f64::from_bits(1), -0.0),
    ] {
        let output: Sample<f32> = Sample::<f64>::new(input)
            .expect("PCM conversion contract")
            .try_convert(RoundNearest)
            .expect("PCM conversion contract");
        assert_eq!(output.get().to_bits(), expected.to_bits());
    }
    assert_eq!(
        Sample::<i16>::new(0)
            .expect("PCM conversion contract")
            .try_convert::<Sample<i32, Bounded<IntOffset<0>>>, _>(RoundNearest),
        Err(E::InvalidPolicy)
    );
    assert_eq!(
        Sample::<f32>::new(0.0)
            .expect("PCM conversion contract")
            .try_convert::<Sample<f64, Bounded<RatioBound<0>>>, _>(RoundNearest),
        Err(E::InvalidPolicy)
    );
}
