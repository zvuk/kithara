use core::mem::{align_of, size_of};

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara_sample::{
    Bounded, Finite, FullScale, I24, IntOffset, RatioBound, RawLayoutRepr, RoundNearest, Sample,
    SampleError, SamplePolicy, SampleRepr, SampleSlice, SampleSliceMut, SliceError, TpdfDither,
    U24,
};
use kithara_test_utils::kithara;

type E = SampleError;
type SE = SliceError;
type Sl<'buf, T, P = <T as SampleRepr>::DefaultPolicy> = SampleSlice<'buf, T, P>;
type SlM<'buf, T, P = <T as SampleRepr>::DefaultPolicy> = SampleSliceMut<'buf, T, P>;

#[global_allocator]
static ALLOC: AllocDisabler = AllocDisabler;

fn assert_layout<T: SampleRepr>(expected: usize) {
    assert_eq!(size_of::<Sample<T>>(), expected);
    assert_eq!(size_of::<Sample<T>>(), size_of::<T::Raw>());
    assert_eq!(align_of::<Sample<T>>(), align_of::<T::Raw>());
}

#[kithara::test(native)]
fn layout_invariants_across_1_2_4_8_byte_elements() {
    macro_rules! chk { ($($t:ty => $n:expr),+) => { $(assert_layout::<$t>($n);)+ }; }
    chk!(i8 => 1, u8 => 1, i16 => 2, u16 => 2, f32 => 4, i32 => 4);
    chk!(u32 => 4, I24 => 4, U24 => 4, f64 => 8, i64 => 8, u64 => 8);
}

fn prepared_copy<T: RawLayoutRepr>()
where
    T::Raw: PartialEq,
{
    let silence = Sample::<T>::silence().expect("valid default policy");
    let source = [silence; 17];
    let mut target = [silence; 17];
    let target_ptr = target.as_ptr().cast::<u8>();
    assert_no_alloc(|| {
        let src = Sl::<T>::try_from_samples(&source).expect("valid samples");
        let mut dst = SlM::<T>::try_from_samples_mut(&mut target).expect("valid samples");
        dst.copy_from(src).expect("equal lengths");
        dst.fill_silence().expect("valid equilibrium");
        assert_eq!(dst.as_raw(), src.as_raw());
        assert_eq!(dst.as_raw().as_ptr().cast::<u8>(), target_ptr);
    });
}

#[kithara::test(native)]
fn prepared_copy_and_silence_allocate_nothing_for_all_builtin_widths() {
    prepared_copy::<i8>();
    prepared_copy::<u8>();
    prepared_copy::<i16>();
    prepared_copy::<u16>();
    prepared_copy::<f32>();
    prepared_copy::<i32>();
    prepared_copy::<u32>();
    prepared_copy::<I24>();
    prepared_copy::<U24>();
    prepared_copy::<f64>();
    prepared_copy::<i64>();
    prepared_copy::<u64>();
}

fn inv<T>(index: usize, source: E) -> Result<T, SE> {
    Err(SE::InvalidElement { index, source })
}

#[kithara::test(native)]
fn raw_admission_first_failing_index_and_zero_copy_views() {
    let raw_u8 = [0_u8, 128, 255];
    let v = Sl::<u8, FullScale>::try_from_raw(&raw_u8).expect("valid");
    assert_eq!(
        (v.as_raw().as_ptr(), v.as_raw()),
        (raw_u8.as_ptr(), raw_u8.as_slice())
    );
    assert_eq!(
        Sl::<f32, Finite>::try_from_raw(&[0.25, -0.5, f32::NAN, f32::INFINITY]),
        inv(2, E::NonFinite)
    );
    assert_eq!(
        Sl::<I24, FullScale>::try_from_raw(&[0, I24::MAX, I24::MAX + 1, I24::MIN - 1]),
        inv(2, E::InvalidRawCarrier)
    );
    assert_eq!(
        Sl::<u8, Bounded<IntOffset<20>>>::try_from_raw(&[128, 138, 250]),
        inv(2, E::OutOfRange)
    );
    let empty = Sl::<f32, Finite>::try_from_raw(&[]).expect("empty");
    assert!(empty.is_empty() && empty.split_at(0) == Some((empty, empty)));
    let mut raw = [10_i16, 20, 30, 40, 50];
    let mut m = SlM::<i16, FullScale>::try_from_raw_mut(&mut raw).expect("valid");
    let (mut left, mut right) = m.split_at_mut(2).expect("split");
    left.fill_silence().expect("silence");
    assert_eq!(right.subslice_mut(1..3).expect("sub").as_raw(), &[40, 50]);
    assert_eq!(raw, [0, 0, 30, 40, 50]);
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct NonZeroU8;

impl SamplePolicy<u8> for NonZeroU8 {
    const IS_FULL_SCALE_COMPATIBLE: bool = false;

    fn check(v: u8) -> Result<(), E> {
        if v == u8::EQUILIBRIUM {
            Err(E::OutOfRange)
        } else {
            Ok(())
        }
    }

    fn clip(v: u8) -> Result<u8, E> {
        Ok(if v == u8::EQUILIBRIUM { v + 1 } else { v })
    }

    fn validate() -> Result<(), E> {
        Ok(())
    }
}

#[kithara::test(native)]
fn block_math_atomicity_parity_odd_tails_and_guard_regions() {
    type Unit = Bounded<RatioBound<1>>;
    let mut backing = [0.25_f32, 0.2, 0.3, 0.4, 0.8, 0.99];
    let rhs = Sl::<f32, Unit>::try_from_raw(&[0.1, 0.1, 0.5]).expect("rhs");
    let err = SlM::<f32, Unit>::try_from_raw_mut(&mut backing[2..5])
        .expect("m")
        .checked_add(rhs);
    assert_eq!(err, inv(2, E::OutOfRange));
    assert_eq!(backing, [0.25_f32, 0.2, 0.3, 0.4, 0.8, 0.99]);
    let mut dst_raw = [0.0_f32; 5];
    let dirty = [f32::NAN, -0.0, f32::from_bits(1), 0.5, 2.5];
    let add = Sl::<f32, Unit>::try_from_raw(&[0.1, -0.2, 0.3, 0.4, 0.5]).expect("add");
    let mut dst = SlM::<f32, Unit>::try_from_raw_mut(&mut dst_raw).expect("dst");
    dst.sanitize_from(&dirty).expect("sanitize");
    assert!(dst.as_raw()[..3].iter().all(|x| x.to_bits() == 0));
    assert_eq!((dst.as_raw()[3], dst.as_raw()[4]), (0.5, 1.0));
    let before: [Sample<f32, Unit>; 5] = (*dst).try_into().expect("len 5");
    dst.saturating_mul_add(0.5, add).expect("fma");
    for (i, &s) in before.iter().enumerate() {
        assert_eq!(dst[i], s.saturating_mul_add(0.5, add[i]).expect("scalar"));
    }
    let mut int_buf = [10_i16, -20, 30, i16::MIN];
    let mut iv = SlM::<i16, FullScale>::try_from_raw_mut(&mut int_buf).expect("i16");
    assert_eq!(iv.checked_neg(), inv(3, E::ArithmeticOverflow));
    assert_eq!(iv.as_raw(), &[10, -20, 30, i16::MIN]);
    iv.saturating_neg().expect("sat neg");
    assert_eq!(iv.as_raw(), &[-10, 20, -30, i16::MAX]);
    let short = Sl::<i16, FullScale>::try_from_raw(&[0, 0]).expect("short");
    assert_eq!(
        iv.checked_add(short),
        Err(SE::LengthMismatch { dst: 4, src: 2 })
    );
    let nz = Sample::<f32, Finite>::new(-0.0_f32).expect("nz");
    let nzb = (-0.0_f32).to_bits();
    assert_eq!(nz.checked_scale(1.0).expect("s").get().to_bits(), nzb);
    assert_eq!(nz.saturating_scale(1.0).expect("s").get().to_bits(), nzb);
    let mut nz_b = [-0.0_f32; 2];
    let mut nz_v = SlM::<f32, Finite>::try_from_raw_mut(&mut nz_b).expect("nz");
    nz_v.checked_scale(1.0).expect("c");
    nz_v.saturating_scale(1.0).expect("s");
    assert_eq!((nz_b[0].to_bits(), nz_b[1].to_bits()), (nzb, nzb));
    assert_eq!(Sample::<u8, NonZeroU8>::silence(), Err(E::OutOfRange));
    let mut nz_u8 = [129_u8; 2];
    let mut nz_u8_v = SlM::<u8, NonZeroU8>::try_from_raw_mut(&mut nz_u8).expect("admit");
    assert_eq!(nz_u8_v.fill_silence(), Err(E::OutOfRange));
    assert_eq!(nz_u8, [129_u8; 2]);
}

#[kithara::test(native)]
fn pcm16_round_trip_and_seeded_dither_allocate_nothing() {
    let codes = [0, 1, -1, i16::MIN];
    let mut dither = TpdfDither::new(0);
    let mut output = [i16::MAX; 4];
    assert_no_alloc(|| {
        let input = Sl::<i16>::try_from_raw(&codes).expect("valid PCM16");
        for (&code, slot) in input.iter().zip(&mut output) {
            let amplitude = Sample::<f32>::from(code);
            let restored: Sample<i16> = amplitude.try_convert(RoundNearest).expect("full scale");
            assert_eq!(restored, code);
            *slot = dither.quantize(amplitude.get());
        }
    });
    assert_eq!(output, [0, 0, -1, i16::MIN]);
    assert_eq!(dither.state(), 0xf1bb_cdcb_fa53_e0a8);
}

#[kithara::test(native)]
fn prepared_paths_perform_zero_heap_allocations() {
    let (mut f32_buf, f32_rhs) = ([0.25_f32; 16], [0.5_f32; 16]);
    let (mut u8_buf, u8_rhs) = ([128_u8; 16], [138_u8; 16]);
    let mut i24_buf = [100_i32; 16];
    assert_no_alloc(|| {
        let rhs = Sl::<f32, Finite>::try_from_raw(&f32_rhs).expect("f32 rhs");
        let mut dst = SlM::<f32, Finite>::try_from_raw_mut(&mut f32_buf).expect("dst");
        dst.checked_add(rhs).expect("f32 add");
        dst.saturating_scale(0.5).expect("f32 scale");
        let urhs = Sl::<u8, FullScale>::try_from_raw(&u8_rhs).expect("u8 rhs");
        let mut udst = SlM::<u8, FullScale>::try_from_raw_mut(&mut u8_buf).expect("dst");
        udst.checked_add(urhs).expect("u8 add");
        udst.fill_silence().expect("silence");
        SlM::<I24, FullScale>::try_from_raw_mut(&mut i24_buf)
            .expect("i24")
            .saturating_neg()
            .expect("n");
    });
    assert_eq!((u8_buf, i24_buf), ([128_u8; 16], [-100_i32; 16]));
}
