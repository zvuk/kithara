#![forbid(unsafe_code)]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{HasPool, OverallBudget, PoolConfig, PoolKey, PoolRegion, PoolSlot};
use kithara_dsp::{
    append_interleaved_typed, deinterleave_typed_into_at, interleave_typed_into,
    pcm::{self, BinaryGain, PcmError, Store},
    permute_typed_channels,
};
use kithara_sample::{
    Bounded, Finite, FullScale, I24, IntOffset, RatioBound, Sample, SampleError, SamplePolicy,
    SampleRepr, SampleSlice, U24,
};
use kithara_signal::{AudioSpec, ChannelLayout, FrameCount, Interleaved, Planar};
use kithara_test_utils::kithara;

struct TypedPools<K: PoolKey>(PoolSlot<K>);

impl<K: PoolKey> HasPool<K> for TypedPools<K> {
    fn __slot(&self) -> &PoolSlot<K> {
        &self.0
    }
}

fn pools<K: PoolKey>() -> PoolRegion<TypedPools<K>> {
    PoolRegion::__build(OverallBudget(64 * 1024), |c| {
        Ok(TypedPools(
            c.slot(PoolConfig::builder().max_buffers(8).build())?,
        ))
    })
    .expect("pool")
}

fn spec(channels: u16) -> AudioSpec {
    AudioSpec::new(ChannelLayout::unspecified(channels), NonZeroU32::MIN)
}

fn nz(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).expect("positive count")
}

fn check_padded_stride_layout<T: SampleRepr, P: SamplePolicy<T>>(
    raw: fn(usize, usize) -> T::Raw,
    mark_raw: T::Raw,
) where
    T::Raw: PartialEq,
    Sample<T, P>: Send + PartialEq,
{
    const CHANNELS: usize = 3;
    const ALLOC_FRAMES: usize = 6;
    const LOGICAL_FRAMES: usize = 4;
    const OFFSET: usize = 1;
    const RANGE_FRAMES: usize = LOGICAL_FRAMES - OFFSET;

    let sample = |ch, frame| Sample::<T, P>::new(raw(ch, frame)).expect("valid fixture");
    let mark = Sample::<T, P>::new(mark_raw).expect("valid mark");
    let region = pools();
    let mut planar =
        Planar::<T, P>::new(&region, spec(3), FrameCount::new(ALLOC_FRAMES)).expect("planar");
    for ch in 0..CHANNELS {
        let plane = planar.channel_mut(ch).expect("channel");
        for (frame, slot) in plane.iter_mut().enumerate() {
            *slot = sample(ch, frame);
        }
    }
    planar
        .resize_frames(FrameCount::new(LOGICAL_FRAMES))
        .expect("shrink");
    let stride = planar.stride().get();
    assert!(stride >= ALLOC_FRAMES);
    let padding_before: Vec<_> = (0..CHANNELS)
        .map(|ch| planar.as_samples()[ch * stride + LOGICAL_FRAMES..ch * stride + stride].to_vec())
        .collect();

    let view = planar.view().range(OFFSET..LOGICAL_FRAMES).expect("range");
    let mut interleaved = [mark; CHANNELS * RANGE_FRAMES + 2];
    let written = interleave_typed_into(view, &mut interleaved).expect("interleave");
    assert_eq!(written.frames().get(), RANGE_FRAMES);
    for frame in 0..RANGE_FRAMES {
        for ch in 0..CHANNELS {
            assert_eq!(
                interleaved[frame * CHANNELS + ch].get(),
                raw(ch, OFFSET + frame)
            );
        }
    }
    assert_eq!(&interleaved[CHANNELS * RANGE_FRAMES..], &[mark; 2]);

    let mut short_out = [mark; CHANNELS * RANGE_FRAMES - 1];
    let short_before = short_out;
    assert!(interleave_typed_into(view, &mut short_out).is_err());
    assert_eq!(short_out, short_before);

    let slice = SampleSlice::try_from_samples(&interleaved[..CHANNELS * RANGE_FRAMES])
        .expect("interleaved slice");
    let source = Interleaved::new(slice, spec(3), FrameCount::new(RANGE_FRAMES)).expect("view");
    let mut planes = [[mark; RANGE_FRAMES + 3]; CHANNELS];
    {
        let mut dest = planes
            .each_mut()
            .map(<[Sample<T, P>; RANGE_FRAMES + 3]>::as_mut_slice);
        deinterleave_typed_into_at(source, &mut dest, 2).expect("deinterleave");
    }
    for (ch, plane) in planes.iter().enumerate() {
        assert_eq!(&plane[..2], &[mark; 2]);
        for frame in 0..RANGE_FRAMES {
            assert_eq!(plane[2 + frame].get(), raw(ch, OFFSET + frame));
        }
        assert_eq!(plane[2 + RANGE_FRAMES], mark);
    }

    let mut short_planes = [[mark; RANGE_FRAMES + 1]; CHANNELS];
    let short_planes_before = short_planes;
    {
        let mut dest = short_planes
            .each_mut()
            .map(<[Sample<T, P>; RANGE_FRAMES + 1]>::as_mut_slice);
        assert!(deinterleave_typed_into_at(source, &mut dest, 2).is_err());
    }
    assert_eq!(short_planes, short_planes_before);

    permute_typed_channels(&mut planar, &[2, 0, 1]).expect("permute");
    for (dst, src) in [2_usize, 0, 1].into_iter().enumerate() {
        let plane = planar.channel(dst).expect("permuted channel");
        for (frame, slot) in plane.iter().enumerate() {
            assert_eq!(slot.get(), raw(src, frame));
        }
    }
    for (ch, expected_pad) in padding_before.iter().enumerate() {
        assert_eq!(
            &planar.as_samples()[ch * stride + LOGICAL_FRAMES..ch * stride + stride],
            expected_pad.as_slice()
        );
    }

    let snapshot = planar.as_samples().to_vec();
    assert!(permute_typed_channels(&mut planar, &[1, 1, 0]).is_err());
    assert_eq!(planar.as_samples(), snapshot.as_slice());

    let foreign_slice =
        SampleSlice::try_from_samples(&interleaved[..2 * RANGE_FRAMES]).expect("stereo slice");
    let foreign =
        Interleaved::new(foreign_slice, spec(2), FrameCount::new(RANGE_FRAMES)).expect("stereo");
    assert!(append_interleaved_typed(&mut planar, foreign).is_err());
    assert_eq!(planar.as_samples(), snapshot.as_slice());
}

#[kithara::test]
fn padded_stride_offset_layout_and_short_retry_preserve_codes_and_padding() {
    check_padded_stride_layout::<i16, Bounded<IntOffset<64>>>(
        |ch, frame| i16::try_from(ch * 10 + frame).expect("i16") - 20,
        -64,
    );
    check_padded_stride_layout::<U24, FullScale>(
        |ch, frame| (1_u32 << 23) + u32::try_from(ch * 16 + frame).expect("u24"),
        (1_u32 << 23) - 7,
    );
    check_padded_stride_layout::<f64, Finite>(
        |ch, frame| {
            let offset = f64::from(u16::try_from(ch * 8 + frame).expect("f64"));
            (offset - 12.0) * 0.125 + f64::EPSILON
        },
        -3.5,
    );
}

#[kithara::test]
fn cancellation_before_clipping_retains_sum_across_signed_unsigned_and_wide_pcm() {
    let double = BinaryGain::try_new(2, 0).expect("double");
    let two_and_half = BinaryGain::try_new(5, 1).expect("5/2");

    let mut i16_acc = [Sample::<i16>::new(-10_000).unwrap()];
    pcm::scale_add(
        &[Sample::<i16>::new(20_000).unwrap()],
        double,
        &mut i16_acc,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(i16_acc[0].get(), 30_000);

    let mut u16_acc = [Sample::<u16>::new(32_768 - 10_000).unwrap()];
    pcm::scale_add(
        &[Sample::<u16>::new(32_768 + 20_000).unwrap()],
        double,
        &mut u16_acc,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(u16_acc[0].get(), 32_768 + 30_000);

    let mut i24_acc = [Sample::<I24>::new(-4_000_000).unwrap()];
    pcm::scale_add(
        &[Sample::<I24>::new(6_000_000).unwrap()],
        double,
        &mut i24_acc,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(i24_acc[0].get(), 8_000_000);

    let mut u24_acc = [Sample::<U24>::new((1 << 23) - 4_000_000).unwrap()];
    pcm::scale_add(
        &[Sample::<U24>::new((1 << 23) + 6_000_000).unwrap()],
        double,
        &mut u24_acc,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(u24_acc[0].get(), (1 << 23) + 8_000_000);

    let mut i32_acc = [Sample::<i32>::new(-1_000_000_000).unwrap()];
    pcm::scale_add(
        &[Sample::<i32>::new(1_500_000_000).unwrap()],
        double,
        &mut i32_acc,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(i32_acc[0].get(), 2_000_000_000);

    let mut u32_acc = [Sample::<u32>::new(0x8000_0000 - 1_000_000_000).unwrap()];
    pcm::scale_add(
        &[Sample::<u32>::new(0x8000_0000 + 1_500_000_000).unwrap()],
        double,
        &mut u32_acc,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(u32_acc[0].get(), 0x8000_0000 + 2_000_000_000);

    let mut i64_acc = [Sample::<i64>::new(i64::MIN + 1).unwrap()];
    pcm::scale_add(
        &[Sample::<i64>::new((1_i64 << 62) + 1).unwrap()],
        two_and_half,
        &mut i64_acc,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(i64_acc[0].get(), (1_i64 << 61) + 4);

    let mut u64_acc = [Sample::<u64>::new(1).unwrap()];
    pcm::scale_add(
        &[Sample::<u64>::new((1_u64 << 63) + (1_u64 << 62) + 1).unwrap()],
        two_and_half,
        &mut u64_acc,
        Store::Checked,
    )
    .unwrap();
    assert_eq!(u64_acc[0].get(), (1_u64 << 63) + (1_u64 << 61) + 4);

    macro_rules! check_unsigned_downmix {
        ($ty:ty, $eq:expr, $max:expr, $three_expected:expr) => {{
            let mut mono = [Sample::<$ty>::new(0).unwrap()];
            let four = [$max, $max, 1, 1].map(|raw| Sample::<$ty>::new(raw).unwrap());
            pcm::downmix(&four, nz(4), &mut mono, Store::Checked).unwrap();
            assert_eq!(mono[0].get(), $eq);

            let three = [$max, $max, 0].map(|raw| Sample::<$ty>::new(raw).unwrap());
            pcm::downmix(&three, nz(3), &mut mono, Store::Checked).unwrap();
            assert_eq!(mono[0].get(), $three_expected);
        }};
    }
    check_unsigned_downmix!(u8, 128_u8, u8::MAX, 170_u8);
    check_unsigned_downmix!(u16, 32_768_u16, u16::MAX, 43_690_u16);
    check_unsigned_downmix!(U24, 1_u32 << 23, U24::MAX, 11_184_810_u32);
    check_unsigned_downmix!(u32, 0x8000_0000_u32, u32::MAX, 2_863_311_530_u32);
    check_unsigned_downmix!(
        u64,
        1_u64 << 63,
        u64::MAX,
        (1_u64 << 63) + 3_074_457_345_618_258_602
    );
}

#[kithara::test]
fn checked_failure_on_final_partial_vector_element_preserves_body_and_suffix() {
    type IntP = Bounded<IntOffset<100>>;
    type FloatP = Bounded<RatioBound<1>>;

    let double = BinaryGain::try_new(2, 0).expect("double");
    for len in [17_usize, 33] {
        let mut i32_buf = vec![Sample::<i32, IntP>::new(10).unwrap(); len + 3];
        i32_buf[len - 1] = Sample::<i32, IntP>::new(80).unwrap();
        let before = i32_buf.clone();
        assert_eq!(
            pcm::scale_in_place(&mut i32_buf[..len], double, Store::Checked),
            Err(PcmError::Sample {
                index: len - 1,
                source: SampleError::OutOfRange,
            })
        );
        assert_eq!(i32_buf, before);

        let mut u32_buf = vec![Sample::<u32, IntP>::new(0x8000_0000 + 10).unwrap(); len + 3];
        let mut u32_in = vec![Sample::<u32, IntP>::new(0x8000_0000 + 10).unwrap(); len];
        u32_in[len - 1] = Sample::<u32, IntP>::new(0x8000_0000 + 95).unwrap();
        let before = u32_buf.clone();
        assert_eq!(
            pcm::add(&u32_in, &mut u32_buf[..len], Store::Checked),
            Err(PcmError::Sample {
                index: len - 1,
                source: SampleError::OutOfRange,
            })
        );
        assert_eq!(u32_buf, before);
        assert_eq!(
            pcm::scale_add(
                &u32_in,
                BinaryGain::unity(),
                &mut u32_buf[..len],
                Store::Checked
            ),
            Err(PcmError::Sample {
                index: len - 1,
                source: SampleError::OutOfRange,
            })
        );
        assert_eq!(u32_buf, before);

        let mut f32_buf = vec![Sample::<f32, FloatP>::new(0.25).unwrap(); len + 3];
        f32_buf[len - 1] = Sample::<f32, FloatP>::new(0.75).unwrap();
        let before = f32_buf.clone();
        assert_eq!(
            pcm::scale_in_place(&mut f32_buf[..len], 2.0, Store::Checked),
            Err(PcmError::Sample {
                index: len - 1,
                source: SampleError::OutOfRange,
            })
        );
        assert_eq!(f32_buf, before);

        let mut stereo = vec![Sample::<f64>::new(0.25).unwrap(); len * 2];
        stereo[(len - 1) * 2] = Sample::<f64>::new(f64::MAX).unwrap();
        stereo[(len - 1) * 2 + 1] = Sample::<f64>::new(f64::MAX).unwrap();
        let mut mono = vec![Sample::<f64>::new(-3.5).unwrap(); len + 3];
        let mono_before = mono.clone();
        assert_eq!(
            pcm::downmix(&stereo, nz(2), &mut mono[..len], Store::Checked),
            Err(PcmError::Sample {
                index: len - 1,
                source: SampleError::ArithmeticOverflow,
            })
        );
        assert_eq!(mono, mono_before);
    }
}

#[kithara::test]
fn f64_arithmetic_preserves_53_bit_precision_without_f32_narrowing() {
    let fine = 1.0_f64 + f64::EPSILON;
    let delta = 2.0_f64 * f64::EPSILON;
    assert_ne!(fine.to_bits(), 1.0_f64.to_bits());

    let mut scaled = [Sample::<f64>::new(fine).unwrap(); 17];
    pcm::scale_in_place(&mut scaled, 0.5, Store::Checked).unwrap();
    let expected_scaled = fine * 0.5;
    assert!(
        scaled
            .iter()
            .all(|s| s.get().to_bits() == expected_scaled.to_bits())
    );

    let addend = [Sample::<f64>::new(delta).unwrap(); 17];
    let mut summed = [Sample::<f64>::new(fine).unwrap(); 17];
    pcm::add(&addend, &mut summed, Store::Checked).unwrap();
    let expected_sum = fine + delta;
    assert!(
        summed
            .iter()
            .all(|s| s.get().to_bits() == expected_sum.to_bits())
    );

    let mut fma_acc = [Sample::<f64>::new(-1.0).unwrap(); 17];
    let fma_in = [Sample::<f64>::new(fine).unwrap(); 17];
    let g = 1.0_f64 - f64::EPSILON;
    pcm::scale_add(&fma_in, g, &mut fma_acc, Store::Checked).unwrap();
    let expected_fma = fine.mul_add(g, -1.0);
    assert!(
        fma_acc
            .iter()
            .all(|s| s.get().to_bits() == expected_fma.to_bits())
    );

    let stereo = [
        Sample::<f64>::new(fine).unwrap(),
        Sample::<f64>::new(fine + delta).unwrap(),
    ];
    let mut mono = [Sample::<f64>::new(0.0).unwrap()];
    pcm::downmix(&stereo, nz(2), &mut mono, Store::Checked).unwrap();
    let expected_mix = (fine + (fine + delta)) * 0.5;
    assert_eq!(mono[0].get().to_bits(), expected_mix.to_bits());
}

#[cfg(feature = "routes")]
mod route_contracts {
    use fearless_simd::Level;
    use kithara_dsp::{
        pcm::{Route, Working, routes as pcm_routes},
        routes as float_routes,
    };
    use kithara_signal::{InterleavedView, PlanarBuffer};
    use kithara_test_utils::bufpool::pools as float_pools;

    use super::*;

    #[kithara::test]
    fn route_metadata_tracks_working_domain_and_rejects_unavailable_simd() {
        let half = BinaryGain::try_new(1, 1).expect("half");
        let f64_buf = [Sample::<f64>::new(1.0 + f64::EPSILON).unwrap(); 17];
        for route in [Route::Scalar, Route::Simd, Route::Default] {
            let mut copy = f64_buf;
            let result = pcm_routes::scale_in_place(&mut copy, 0.5, Store::Checked, route);
            if route == Route::Simd && Level::new().is_fallback() {
                assert_eq!(result, Err(PcmError::SimdUnavailable));
                continue;
            }
            let (count, meta) = result.expect("f64 route");
            assert_eq!((count, meta.working), (17, Working::F64));
            if route == Route::Simd {
                assert_eq!(meta.form, Route::Simd);
                assert_ne!(meta.target, "none");
            } else {
                assert_eq!(meta.target, "none");
            }
            let expected = (1.0_f64 + f64::EPSILON) * 0.5;
            assert!(copy.iter().all(|s| s.get().to_bits() == expected.to_bits()));
        }

        macro_rules! check_scalar_only {
            ($ty:ty, $raw:expr) => {{
                let mut buf = [Sample::<$ty>::new($raw).unwrap(); 9];
                assert_eq!(
                    pcm_routes::scale_in_place(&mut buf, half, Store::Checked, Route::Simd),
                    Err(PcmError::SimdUnavailable)
                );
                let (count, meta) =
                    pcm_routes::scale_in_place(&mut buf, half, Store::Checked, Route::Scalar)
                        .unwrap();
                assert_eq!(
                    (count, meta.working, meta.target),
                    (9, Working::I128, "none")
                );
            }};
        }
        check_scalar_only!(i8, 16);
        check_scalar_only!(u8, 144);
        check_scalar_only!(i64, 16);
        check_scalar_only!(u64, (1_u64 << 63) + 16);
    }

    #[kithara::test]
    fn simd_and_scalar_routes_fail_atomically_on_final_partial_vector_element() {
        type IntP = Bounded<IntOffset<100>>;
        type FloatP = Bounded<RatioBound<1>>;
        let double = BinaryGain::try_new(2, 0).expect("double");

        macro_rules! check_int_route_failure {
            ($ty:ty, $ok:expr, $bad:expr) => {{
                for route in [Route::Scalar, Route::Simd] {
                    let mut buf = [Sample::<$ty, IntP>::new($ok).unwrap(); 36];
                    buf[32] = Sample::<$ty, IntP>::new($bad).unwrap();
                    let before = buf;
                    let result =
                        pcm_routes::scale_in_place(&mut buf[..33], double, Store::Checked, route);
                    if matches!(result, Err(PcmError::SimdUnavailable)) {
                        assert_eq!(route, Route::Simd);
                    } else {
                        assert_eq!(
                            result,
                            Err(PcmError::Sample {
                                index: 32,
                                source: SampleError::OutOfRange,
                            })
                        );
                    }
                    assert_eq!(buf, before);
                }
            }};
        }
        check_int_route_failure!(i16, 10, 80);
        check_int_route_failure!(u16, 32_778, 32_848);
        check_int_route_failure!(I24, 10, 80);
        check_int_route_failure!(U24, (1 << 23) + 10, (1 << 23) + 80);
        check_int_route_failure!(i32, 10, 80);
        check_int_route_failure!(u32, 0x8000_0000 + 10, 0x8000_0000 + 80);

        macro_rules! check_float_route_failure {
            ($ty:ty) => {{
                for route in [Route::Scalar, Route::Simd] {
                    let mut buf = [Sample::<$ty, FloatP>::new(0.25).unwrap(); 36];
                    buf[32] = Sample::<$ty, FloatP>::new(0.75).unwrap();
                    let before = buf;
                    let result =
                        pcm_routes::scale_in_place(&mut buf[..33], 2.0, Store::Checked, route);
                    if matches!(result, Err(PcmError::SimdUnavailable)) {
                        assert_eq!(route, Route::Simd);
                    } else {
                        assert_eq!(
                            result,
                            Err(PcmError::Sample {
                                index: 32,
                                source: SampleError::OutOfRange,
                            })
                        );
                    }
                    assert_eq!(buf, before);
                }
            }};
        }
        check_float_route_failure!(f32);
        check_float_route_failure!(f64);
    }

    #[kithara::test]
    fn unchanged_float_arithmetic_routes_match_typed_f32() {
        let len = 33_usize;
        let raw_x: Vec<f32> = (0..len)
            .map(|i| (f32::from(u8::try_from(i % 17).unwrap()) - 8.0) / 16.0)
            .collect();
        let raw_a: Vec<f32> = (0..len)
            .map(|i| (f32::from(u8::try_from((i + 5) % 17).unwrap()) - 8.0) / 16.0)
            .collect();
        let typed_x: Vec<_> = raw_x
            .iter()
            .map(|&v| Sample::<f32>::new(v).unwrap())
            .collect();
        let typed_a: Vec<_> = raw_a
            .iter()
            .map(|&v| Sample::<f32>::new(v).unwrap())
            .collect();

        let mut typed_scaled = typed_x.clone();
        pcm::scale_in_place(&mut typed_scaled, 0.5, Store::Checked).unwrap();
        for (_, kernel) in float_routes::scale_in_place::routes() {
            let mut buf = raw_x.clone();
            assert_eq!(kernel(&mut buf, 0.5), len);
            assert!(
                buf.iter()
                    .zip(&typed_scaled)
                    .all(|(a, b)| a.to_bits() == b.get().to_bits())
            );
        }

        let mut typed_sum = typed_a.clone();
        pcm::add(&typed_x, &mut typed_sum, Store::Checked).unwrap();
        for (_, kernel) in float_routes::add::routes() {
            let mut buf = raw_a.clone();
            assert_eq!(kernel(&raw_x, &mut buf), len);
            assert!(
                buf.iter()
                    .zip(&typed_sum)
                    .all(|(a, b)| a.to_bits() == b.get().to_bits())
            );
        }

        let mut typed_fma = typed_a;
        pcm::scale_add(&typed_x, 0.5, &mut typed_fma, Store::Checked).unwrap();
        for (_, kernel) in float_routes::scale_add::routes() {
            let mut buf = raw_a.clone();
            assert_eq!(kernel(&raw_x, 0.5, &mut buf), len);
            assert!(
                buf.iter()
                    .zip(&typed_fma)
                    .all(|(a, b)| a.to_bits() == b.get().to_bits())
            );
        }
    }

    #[kithara::test]
    fn unchanged_float_layout_routes_match_typed_f32() {
        let stereo_frames = 16_usize;
        let interleaved: Vec<f32> = (0..stereo_frames * 2)
            .map(|i| (f32::from(u8::try_from(i % 17).unwrap()) - 8.0) / 16.0)
            .collect();
        let typed_interleaved: Vec<_> = interleaved
            .iter()
            .map(|&v| Sample::<f32>::new(v).unwrap())
            .collect();
        let mut typed_mono = vec![Sample::<f32>::new(0.0).unwrap(); stereo_frames];
        pcm::downmix(&typed_interleaved, nz(2), &mut typed_mono, Store::Checked).unwrap();
        for (_, kernel) in float_routes::layout_downmix::routes() {
            let mut mono = vec![0.0_f32; stereo_frames];
            assert_eq!(kernel(&interleaved, nz(2), &mut mono), stereo_frames);
            assert!(
                mono.iter()
                    .zip(&typed_mono)
                    .all(|(a, b)| a.to_bits() == b.get().to_bits())
            );
        }

        let stereo = spec(2);
        let mut raw_planar =
            PlanarBuffer::new(&float_pools(), stereo, FrameCount::new(stereo_frames)).unwrap();
        let typed_region = pools();
        let mut typed_planar =
            Planar::<f32>::new(&typed_region, stereo, FrameCount::new(stereo_frames)).unwrap();
        for ch in 0..2 {
            raw_planar
                .channel_mut(ch)
                .unwrap()
                .copy_from_slice(&interleaved[ch * stereo_frames..(ch + 1) * stereo_frames]);
            typed_planar
                .channel_mut(ch)
                .unwrap()
                .copy_from_slice(&typed_interleaved[ch * stereo_frames..(ch + 1) * stereo_frames]);
        }
        let mut typed_joined = vec![Sample::<f32>::new(0.0).unwrap(); stereo_frames * 2];
        interleave_typed_into(typed_planar.view(), &mut typed_joined).unwrap();
        for (_, kernel) in float_routes::layout_interleave::routes() {
            let mut joined = vec![0.0_f32; stereo_frames * 2];
            assert_eq!(kernel(raw_planar.view(), &mut joined), stereo_frames);
            assert!(
                joined
                    .iter()
                    .zip(&typed_joined)
                    .all(|(a, b)| a.to_bits() == b.get().to_bits())
            );
        }

        let typed_slice = SampleSlice::try_from_samples(&typed_interleaved).unwrap();
        let typed_view =
            Interleaved::new(typed_slice, stereo, FrameCount::new(stereo_frames)).unwrap();
        let mut typed_left = vec![Sample::<f32>::new(0.0).unwrap(); stereo_frames];
        let mut typed_right = vec![Sample::<f32>::new(0.0).unwrap(); stereo_frames];
        deinterleave_typed_into_at(
            typed_view,
            &mut [typed_left.as_mut_slice(), typed_right.as_mut_slice()],
            0,
        )
        .unwrap();
        for (_, kernel) in float_routes::layout_deinterleave::routes() {
            let mut raw_left = vec![0.0_f32; stereo_frames];
            let mut raw_right = vec![0.0_f32; stereo_frames];
            let mut slices = [raw_left.as_mut_slice(), raw_right.as_mut_slice()];
            assert_eq!(
                kernel(&interleaved, nz(2), &mut slices, 0..stereo_frames),
                stereo_frames
            );
            assert!(
                raw_left
                    .iter()
                    .zip(&typed_left)
                    .all(|(a, b)| a.to_bits() == b.get().to_bits())
            );
            assert!(
                raw_right
                    .iter()
                    .zip(&typed_right)
                    .all(|(a, b)| a.to_bits() == b.get().to_bits())
            );
        }
        let raw_view =
            InterleavedView::new(&interleaved, stereo, FrameCount::new(stereo_frames)).unwrap();
        let mut raw_left = vec![0.0_f32; stereo_frames];
        let mut raw_right = vec![0.0_f32; stereo_frames];
        kithara_dsp::deinterleave_channels_into_at(
            raw_view,
            &mut [raw_left.as_mut_slice(), raw_right.as_mut_slice()],
            0,
        )
        .unwrap();
        assert!(
            raw_left
                .iter()
                .zip(&typed_left)
                .all(|(a, b)| a.to_bits() == b.get().to_bits())
        );
        assert!(
            raw_right
                .iter()
                .zip(&typed_right)
                .all(|(a, b)| a.to_bits() == b.get().to_bits())
        );
    }
}
