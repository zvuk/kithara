use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{
    HasPool, OverallBudget, Pool, PoolConfig, PoolError, PoolRegion, PoolSlot, VecKey,
};
use kithara_dsp::{
    filter::{Coefficients, Hertz, Type},
    interp::Interpolation,
};
use kithara_sample::{I24, Sample, SampleRepr, U24};
use kithara_test_utils::kithara;

use super::{GlideBackend, GlideConfig, GlideResampler, GlideSample};
use crate::{
    RatioGlide, Resampler, ResamplerBackend, ResamplerBuildError, ResamplerError, ResamplerMode,
    ResamplerOptions, ResamplerSettings, create_resampler,
};

macro_rules! typed_pools {
    ($($name:ident: $ty:ty),+ $(,)?) => {
        #[derive(Pool)]
        struct TypedPools {
            raw: PoolSlot<f32>,
            integer: PoolSlot<VecKey<i128, 8>>,
            double: PoolSlot<VecKey<f64, 8>>,
            $($name: PoolSlot<VecKey<Sample<$ty>, 8>>,)+
        }
        fn pools(bytes: usize) -> PoolRegion<TypedPools> {
            let config = PoolConfig::builder().max_buffers(64).build();
            TypedPools::builder(OverallBudget(bytes))
                .raw(config).integer(config).double(config)
                $(.$name(config))+
                .build().expect("typed pool budget")
        }
    };
}
typed_pools!(
    s8: i8, u8s: u8, s16: i16, u16s: u16, s24: I24, u24s: U24,
    s32: i32, u32s: u32, s64: i64, u64s: u64, f32s: f32, f64s: f64,
);

fn processor<T: GlideSample>(ratio: f64, anti_alias: bool) -> GlideResampler<T>
where
    TypedPools: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
{
    configured_processor(ratio, anti_alias, 1, Interpolation::Linear)
}
fn configured_processor<T: GlideSample>(
    ratio: f64,
    anti_alias: bool,
    channels: usize,
    interpolation: Interpolation,
) -> GlideResampler<T>
where
    TypedPools: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
{
    let backend = GlideBackend::with_config(GlideConfig {
        anti_alias,
        interpolation,
    })
    .for_sample::<T>();
    let config = ResamplerConfig::builder()
        .backend(backend)
        .settings(settings(ratio, channels, 4 * 1024 * 1024))
        .build();
    create_resampler(&config).expect("typed Glide preparation")
}
fn settings(ratio: f64, channels: usize, bytes: usize) -> ResamplerSettings<TypedPools> {
    ResamplerSettings::builder()
        .channels(NonZeroUsize::new(channels).expect("channels"))
        .mode(ResamplerMode::VariableRatio {
            sample_rate: NonZeroU32::new(48_000).expect("rate"),
            initial_ratio: ratio,
            glide: None,
        })
        .options(ResamplerOptions::builder().chunk_size(32).build())
        .pools(pools(bytes))
        .build()
}

#[kithara::test(native)]
fn position_and_output_planes_share_the_region_budget() {
    let backend = GlideBackend::new();
    let typed = backend.for_sample::<Sample<i64>>();
    for error in [
        backend.build(&settings(1.0, 2, 2_700)).err(),
        typed.build(&settings(1.0, 2, 6_000)).err(),
    ] {
        assert!(matches!(
            error,
            Some(ResamplerBuildError::Pool(
                PoolError::OverallBudgetExceeded { .. }
            ))
        ));
    }
}

fn native_control<T>(raw: [T::Raw; 5], midpoint: T::Raw)
where
    T: SampleRepr,
    Sample<T>: GlideSample,
    TypedPools: HasPool<<Sample<T> as GlideSample>::Pool>
        + HasPool<<Sample<T> as GlideSample>::Positions>
        + HasPool<<Sample<T> as GlideSample>::Output>,
    T::Raw: PartialEq,
{
    let input = raw.map(|raw| Sample::<T>::new(raw).expect("native fixture"));
    let mut resampler = processor::<Sample<T>>(1.0, false);
    let mut output = [input[0]; 10];
    let counts = resampler
        .process_into_buffer(&[&input], &mut [&mut output[..3]])
        .expect("identity");
    assert_eq!((counts.first(), counts.second()), (3, 3));
    assert_eq!(
        output[..3].iter().map(|s| s.get()).collect::<Vec<_>>(),
        raw[..3]
    );
    resampler.reset();
    resampler
        .process_exact_span(&[&input[..]], &mut [&mut output[..]])
        .expect("rational span");
    assert_eq!(output[0].get(), raw[0]);
    assert_eq!(output[1].get(), midpoint);
    assert_eq!(output[2].get(), raw[1]);
    assert_eq!(output[9].get(), raw[4]);
    let backend = GlideBackend::new().for_sample::<Sample<T>>();
    backend.validate_format::<T>().expect("native capability");
    assert!(!backend.supports_format::<u8>() || T::BIT_DEPTH == 8);
}

macro_rules! native {
    ($name:ident, $ty:ty, $base:expr) => {
        #[kithara::test(native)]
        fn $name() {
            let base = $base;
            native_control::<$ty>([base, base + 2, base + 4, base + 6, base + 8], base + 1);
        }
    };
}
native!(signed_8, i8, 100_i8);
native!(unsigned_8, u8, 200_u8);
native!(signed_16, i16, 30_000_i16);
native!(unsigned_16, u16, 60_000_u16);
native!(signed_24, I24, 8_000_000_i32);
native!(unsigned_24, U24, 16_000_000_u32);
native!(signed_32, i32, i32::MAX - 16);
native!(unsigned_32, u32, u32::MAX - 16);
native!(signed_64, i64, i64::MAX - 16);
native!(unsigned_64, u64, u64::MAX - 16);
#[kithara::test(native)]
fn float_native_controls() {
    native_control::<f32>([-0.0, 0.5, 1.0, 1.5, 2.0], 0.25);
    let base = 1.0 + 2.0_f64.powi(-40);
    native_control::<f64>(
        [base, base + 0.5, base + 1.0, base + 1.5, base + 2.0],
        base + 0.25,
    );
}

#[kithara::test(native)]
fn typed_unity_preserves_signed_zero_and_subnormal_bits() {
    let input = [-0.0, f64::from_bits(1), 1.0 + 2.0_f64.powi(-40)]
        .map(|x| Sample::<f64>::new(x).expect("finite"));
    let mut output = [Sample::<f64>::new(42.0).expect("sentinel"); 3];
    let counts = processor::<Sample<f64>>(1.0, true)
        .process_into_buffer(&[&input], &mut [&mut output])
        .expect("identity");
    assert_eq!((counts.first(), counts.second()), (3, 3));
    assert_eq!(
        input.map(|s| s.get().to_bits()),
        output.map(|s| s.get().to_bits())
    );
}

#[kithara::test(native)]
fn typed_ramp_capacity_and_reset_preserve_phase() {
    let input: Vec<_> = (0_i64..31)
        .map(|x| Sample::<i64>::new((1_i64 << 60) + x * 16).expect("native"))
        .collect();
    let render = |capacity: usize| {
        let mut resampler = processor::<Sample<i64>>(0.75, false);
        resampler
            .control_mut()
            .expect("control")
            .glide_ratio(RatioGlide::new(NonZeroU32::new(9).expect("ramp"), 1.25))
            .expect("glide");
        let mut result = Vec::new();
        let mut consumed = 0;
        for _ in 0..64 {
            let mut output = vec![input[0]; capacity];
            let counts = resampler
                .process_into_buffer(&[&input[consumed..]], &mut [&mut output])
                .expect("partial");
            consumed += counts.first();
            result.extend(output[..counts.second()].iter().map(|s| s.get()));
            if counts.first() == 0 && counts.second() == 0 {
                break;
            }
        }
        (consumed, result)
    };
    assert_eq!(render(1), render(32));
    let (_, actual) = render(32);
    let mut position = 0.0_f64;
    let mut reference = Vec::new();
    for frame in 0..64_u32 {
        if position >= 30.0 {
            break;
        }
        reference.push(
            (1_i64 << 60)
                + num_traits::ToPrimitive::to_i64(&(position * 16.0).round())
                    .expect("bounded reference"),
        );
        position += if frame < 9 {
            0.75 + f64::from(frame) * (0.5 / 9.0)
        } else {
            1.25
        };
    }
    assert_eq!(actual, reference);
    let mut live = processor::<Sample<i64>>(1.25, true);
    let mut scratch = vec![input[0]; 32];
    live.process_into_buffer(&[&input], &mut [&mut scratch])
        .expect("warm");
    live.reset();
    let mut fresh = processor::<Sample<i64>>(1.25, true);
    let mut expected = scratch.clone();
    let a = live
        .flush_into_buffer(&[&input[..13]], &mut [&mut scratch])
        .expect("reset flush");
    let b = fresh
        .flush_into_buffer(&[&input[..13]], &mut [&mut expected])
        .expect("fresh flush");
    assert_eq!(a, b);
    assert_eq!(scratch[..a.second()], expected[..b.second()]);
    for _ in 0..3 {
        assert_eq!(
            live.drain_into_buffer(&mut [&mut scratch]).expect("drain"),
            0
        );
    }
}

#[kithara::test(native)]
fn typed_final_frame_is_emitted_once_and_bad_capacity_preserves_state() {
    let sample = Sample::<u64>::new(u64::MAX - 3).expect("sample");
    let mut resampler = processor::<Sample<u64>>(0.5, false);
    let sentinel = Sample::<u64>::new(0).expect("sentinel");
    let mut output = [sentinel; 4];
    let empty = resampler
        .flush_into_buffer(&[&[sample]], &mut [&mut []])
        .expect("empty capacity");
    assert_eq!((empty.first(), empty.second()), (0, 0));
    let counts = resampler
        .flush_into_buffer(&[&[sample]], &mut [&mut output])
        .expect("final frame");
    assert_eq!((counts.first(), counts.second()), (1, 2));
    assert!(output[..2].iter().all(|s| s.get() == sample.get()));
    assert_eq!(output[2..], [sentinel; 2]);
    for _ in 0..3 {
        assert_eq!(
            resampler
                .drain_into_buffer(&mut [&mut output])
                .expect("drain"),
            0
        );
    }
    assert!(
        resampler
            .process_into_buffer(&[&[sample]], &mut [&mut output])
            .is_err()
    );
    resampler.reset();
    assert!(
        resampler
            .flush_into_buffer(&[&[sample]], &mut [&mut output])
            .is_ok()
    );
}

#[kithara::test(native)]
fn partitioned_flush_consumes_the_last_frame_without_extra_output() {
    let sample = Sample::<i64>::new(123).expect("sample");
    for (frames, total) in [(1_u16, 6_u16), (1, 7), (3, 21), (3, 7)] {
        let ratio = f64::from(frames) / f64::from(total);
        let (frames, total) = (usize::from(frames), usize::from(total));
        let input = [sample; 3];
        for capacity in 1..=total + 1 {
            let mut resampler = processor::<Sample<i64>>(ratio, false);
            let mut consumed = 0;
            for start in (0..total).step_by(capacity) {
                let mut output = [Sample::<i64>::new(0).expect("sentinel"); 22];
                let counts = resampler
                    .flush_into_buffer(&[&input[consumed..frames]], &mut [&mut output[..capacity]])
                    .expect("partial flush");
                let end = (start + capacity).min(total);
                consumed += counts.first();
                assert_eq!(consumed, end * frames / total);
                assert_eq!(counts.second(), end - start);
                assert_eq!(output[..end - start], [sample; 22][..end - start]);
            }
        }
    }
}

#[kithara::test(native)]
async fn typed_filter_retuning_uses_only_prepared_storage() {
    #[kithara::allow_block]
    fn prepare() -> GlideResampler<Sample<i64>> {
        processor(1.0, true)
    }
    #[kithara::allow_block]
    fn release(resampler: GlideResampler<Sample<i64>>) {
        drop(resampler);
    }
    #[kithara::no_block(budget_ms = 1_000)]
    async fn process(
        resampler: &mut GlideResampler<Sample<i64>>,
        input: &[Sample<i64>],
        output: &mut [Sample<i64>],
    ) {
        resampler
            .process_exact_span(&[input], &mut [output])
            .expect("prepared filter and interpolation storage");
    }
    let mut resampler = prepare();
    let sample = Sample::<i64>::new((1_i64 << 60) + 1).expect("native fixture");
    let input = [sample; 16];
    let mut output = [sample; 16];
    for frames in [8, 4, 16, 8] {
        process(&mut resampler, &input, &mut output[..frames]).await;
    }
    release(resampler);
}

#[kithara::test(native)]
async fn typed_rejection_preserves_all_planes_and_stream_state() {
    #[kithara::allow_block]
    fn build(anti_alias: bool) -> GlideResampler<Sample<f64>> {
        let mut processor = configured_processor(0.75, anti_alias, 2, Interpolation::Hermite);
        processor
            .control_mut()
            .expect("control")
            .glide_ratio(RatioGlide::new(NonZeroU32::new(9).expect("ramp"), 1.25))
            .expect("glide");
        processor
    }
    #[kithara::allow_block]
    fn release(processors: [GlideResampler<Sample<f64>>; 2]) {
        drop(processors);
    }
    #[kithara::no_block(budget_ms = 1_000)]
    async fn check(processors: &mut [GlideResampler<Sample<f64>>; 2], exact: bool) {
        let [live, fresh] = processors;
        let good = [Sample::<f64>::new(0.25).expect("sample"); 16];
        let bad = std::array::from_fn::<_, 16, _>(|frame| {
            Sample::<f64>::new(if frame % 2 == 0 { f64::MAX } else { -f64::MAX }).expect("finite")
        });
        let sentinel = Sample::<f64>::new(42.0).expect("sentinel");
        let mut output = [[sentinel; 10]; 2];
        for ratio in [f64::NAN, 0.0, 9.0] {
            assert!(matches!(
                live.control_mut().expect("control").set_ratio(ratio),
                Err(ResamplerError::InvalidRatio(_))
            ));
        }
        let mut planes = output.each_mut().map(<[_; 10]>::as_mut_slice);
        let failure = if exact {
            live.process_exact_span(&[&good[..], &bad[..]], &mut planes)
        } else {
            live.process_into_buffer(&[&good, &bad], &mut planes)
                .map(|_| ())
        };
        assert!(failure.is_err(), "extreme input must fail");
        assert_eq!(output, [[sentinel; 10]; 2]);
        let retry = |processor: &mut GlideResampler<Sample<f64>>| {
            let mut result = output;
            let mut planes = result.each_mut().map(<[_; 10]>::as_mut_slice);
            let counts = processor
                .process_into_buffer(&[&good, &good], &mut planes)
                .expect("retry");
            (counts, result.map(|plane| plane.map(|s| s.get().to_bits())))
        };
        assert_eq!(retry(live), retry(fresh));
    }
    for anti_alias in [false, true] {
        for exact in [false, true] {
            let mut processors = [build(anti_alias), build(anti_alias)];
            check(&mut processors, exact).await;
            release(processors);
        }
    }
}

#[kithara::test(native)]
fn anti_alias_glide_partitions_match_independent_recurrence() {
    let input: Vec<_> = (0..31)
        .map(|frame| Sample::<f64>::new(if frame % 3 == 0 { 0.75 } else { -0.5 }).expect("sample"))
        .collect();
    for (from, to) in [(0.75_f64, 1.5_f64), (1.5, 0.75)] {
        let c = Coefficients::from_params(
            Type::LowPass,
            Hertz::from_hz(48_000.0).expect("rate"),
            Hertz::from_hz(0.9 * 48_000.0 / (2.0 * from.max(to))).expect("cutoff"),
            std::f64::consts::FRAC_1_SQRT_2,
        )
        .expect("design");
        let mut history = [input[0].get(); 4];
        let filtered: Vec<_> = input
            .iter()
            .map(|s| {
                let x = s.get();
                let [x1, x2, y1, y2] = history;
                let y = [x, x1, x2, y1, y2]
                    .iter()
                    .zip([c.b0, c.b1, c.b2, -c.a1, -c.a2])
                    .fold(0.0_f64, |sum, (x, g)| x.mul_add(g, sum));
                history = [x, x1, y, y1];
                y
            })
            .collect();
        let mut reference = Vec::new();
        let mut position = 0.0_f64;
        for frame in 0..64_u32 {
            if position >= 30.0 {
                break;
            }
            let base = num_traits::ToPrimitive::to_usize(&position.floor()).expect("coordinate");
            reference.push(
                (filtered[base + 1] - filtered[base]).mul_add(position.fract(), filtered[base]),
            );
            position += if frame < 9 {
                from + f64::from(frame) * (to - from) / 9.0
            } else {
                to
            };
        }
        for capacity in [1, 3, 32] {
            let mut resampler = processor::<Sample<f64>>(from, true);
            resampler
                .control_mut()
                .expect("control")
                .glide_ratio(RatioGlide::new(NonZeroU32::new(9).expect("ramp"), to))
                .expect("glide");
            let mut actual = Vec::new();
            let mut consumed = 0;
            for _ in 0..64 {
                let mut output = vec![input[0]; capacity];
                let counts = resampler
                    .process_into_buffer(&[&input[consumed..]], &mut [&mut output])
                    .expect("partition");
                consumed += counts.first();
                actual.extend(output[..counts.second()].iter().map(|s| s.get()));
                if counts.first() == 0 && counts.second() == 0 {
                    break;
                }
            }
            assert_eq!(actual.len(), reference.len());
            for (a, b) in actual.iter().zip(&reference) {
                assert!((a - b).abs() < 1e-12, "capacity {capacity}: {a} versus {b}");
            }
        }
    }
}
