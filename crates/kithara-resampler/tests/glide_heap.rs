#![cfg(all(feature = "resample-glide", not(target_arch = "wasm32")))]

use std::{
    fmt::Debug,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::{HasPool, OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_dsp::interp::Interpolation;
use kithara_resampler::{
    BackendDither, DitherRoute, RatioGlide, Resampler, ResamplerBackend, ResamplerBuildError,
    ResamplerCapabilities, ResamplerMode, ResamplerOptions, ResamplerSettings,
    glide::{GlideBackend, GlideConfig, GlideSample},
};
use kithara_sample::{Sample, SampleDomain};
use kithara_test_utils::{
    kithara,
    memory::{Counting, measure},
};
use num_traits::ToPrimitive;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Pool)]
struct GlidePools {
    raw: PoolSlot<f32>,
    history: PoolSlot<VecKey<i128, 8>>,
    double_history: PoolSlot<VecKey<f64, 8>>,
    positions: PoolSlot<VecKey<(usize, f64), 8>>,
    i16_output: PoolSlot<VecKey<Sample<i16>, 8>>,
    output: PoolSlot<VecKey<Sample<i64>, 8>>,
    f64_output: PoolSlot<VecKey<Sample<f64>, 8>>,
}

fn glide_pools() -> PoolRegion<GlidePools> {
    let config = PoolConfig::builder().max_buffers(64).build();
    GlidePools::builder(OverallBudget(8 * 1024 * 1024))
        .raw(config)
        .history(config)
        .double_history(config)
        .positions(config)
        .i16_output(config)
        .output(config)
        .f64_output(config)
        .build()
        .expect("Glide pools")
}

#[kithara::test(native)]
fn typed_exact_span_reuses_storage_across_cutoff_changes() {
    let settings = ResamplerSettings::builder()
        .channels(NonZeroUsize::new(2).expect("stereo"))
        .mode(ResamplerMode::VariableRatio {
            sample_rate: NonZeroU32::new(48_000).expect("rate"),
            initial_ratio: 1.0,
            glide: None,
        })
        .options(ResamplerOptions::builder().chunk_size(128).build())
        .pools(glide_pools())
        .build();
    let backend = GlideBackend::new().for_sample::<Sample<i64>>();
    let mut stream = backend.build(&settings).expect("typed stream");
    let inputs = [1_i64 << 60, (1_i64 << 60) + 1]
        .map(|code| [Sample::<i64>::new(code).expect("level"); 128]);
    let mut outputs = [[Sample::<i64>::new(0).expect("silence"); 128]; 2];
    for frames in [128, 97, 64, 32, 127, 128] {
        let mut dst = outputs.each_mut().map(|plane| &mut plane[..frames]);
        let (result, heap) = measure(|| {
            stream.process_exact_span(
                &inputs.each_ref().map(<[Sample<i64>; 128]>::as_slice),
                &mut dst,
            )
        });
        result.expect("exact span");
        assert_eq!(heap.peak, 0);
        let [left, right] = dst;
        for (a, b) in left.iter().zip(right.iter()) {
            assert_eq!(b.get() - a.get(), 1, "adjacent levels at {frames} frames");
        }
    }
    stream.reset();
    assert_eq!(stream.output_delay(), 0);
    let scale = 2.0_f64.powi(60);
    let tones = [1_500.0, 18_000.0].map(|hz| {
        std::array::from_fn::<_, 128, _>(|i| {
            let time = i.to_f64().expect("frame") / 48_000.0;
            let value = (std::f64::consts::TAU * hz * time).sin() * scale;
            Sample::<i64>::new(value.round().to_i64().expect("bounded tone")).expect("sample")
        })
    });
    let src = tones.each_ref().map(<[Sample<i64>; 128]>::as_slice);
    for _ in 0..2 {
        let mut dst = outputs.each_mut().map(|plane| &mut plane[..64]);
        let (result, heap) = measure(|| stream.process_exact_span(&src, &mut dst));
        result.expect("downsample");
        assert_eq!(heap.peak, 0);
    }
    let [pass, stop] = outputs.map(|plane| {
        plane[..64]
            .iter()
            .map(|x| (x.get().to_f64().expect("level") / scale).powi(2))
            .sum::<f64>()
            / 64.0
    });
    assert!((0.49..0.51).contains(&pass), "1.5 kHz power {pass}");
    assert!(stop < pass * 0.02, "18 kHz power {stop}");
}

fn stream_partitioned<T, R>(
    stream: &mut R,
    input: &[T],
    zero: T,
    in_sizes: &[usize],
    out_sizes: &[usize],
) -> Vec<T>
where
    T: Copy,
    R: Resampler<T>,
{
    let mut scratch = vec![zero; stream.output_frames_max()];
    let mut rendered = Vec::with_capacity(input.len() * 2);
    let (_, heap) = measure(|| {
        let mut offset = 0;
        let mut steps = 0;
        let mut in_iter = in_sizes.iter().cycle();
        let mut out_iter = out_sizes.iter().cycle();
        while offset < input.len() {
            steps += 1;
            assert!(steps <= input.len() * 8, "stream made no progress");
            let take = (input.len() - offset)
                .min(stream.input_frames_next())
                .min(*in_iter.next().expect("input partition"));
            let cap = scratch
                .len()
                .min(*out_iter.next().expect("output partition"));
            let slice = &input[offset..offset + take];
            let done = if offset + take == input.len() {
                stream.flush_into_buffer(&[slice], &mut [&mut scratch[..cap]])
            } else {
                stream.process_into_buffer(&[slice], &mut [&mut scratch[..cap]])
            }
            .expect("glide stream");
            assert!(
                done.first() > 0 || done.second() > 0,
                "partitioned stream stalled at offset {offset}"
            );
            offset += done.first();
            rendered.extend_from_slice(&scratch[..done.second()]);
        }
        assert_eq!(offset, input.len(), "all input frames must be consumed");
        for _ in 0..3 {
            assert_eq!(
                stream
                    .drain_into_buffer(&mut [&mut scratch])
                    .expect("glide drain"),
                0
            );
        }
    });
    assert_eq!(heap.peak, 0, "typed Glide heap during partitioned stream");
    rendered
}

trait NormalizedLevel {
    fn normalized(self) -> f64;
    fn filtered_partition_tolerance() -> f64;
}

impl NormalizedLevel for f32 {
    fn normalized(self) -> f64 {
        f64::from(self)
    }

    fn filtered_partition_tolerance() -> f64 {
        1.0e-4
    }
}

impl NormalizedLevel for Sample<i16> {
    fn normalized(self) -> f64 {
        f64::from(self.get()) / 32_768.0
    }

    fn filtered_partition_tolerance() -> f64 {
        1.0 / 16_384.0
    }
}

impl NormalizedLevel for Sample<i64> {
    fn normalized(self) -> f64 {
        self.get().to_f64().expect("i64 level") / 2.0_f64.powi(63)
    }

    fn filtered_partition_tolerance() -> f64 {
        1.0e-12
    }
}

impl NormalizedLevel for Sample<f64> {
    fn normalized(self) -> f64 {
        self.get()
    }

    fn filtered_partition_tolerance() -> f64 {
        1.0e-12
    }
}

fn check_typed_streaming_heap<T>(input: &[T], zero: T)
where
    T: GlideSample + NormalizedLevel + PartialEq + Debug,
    GlidePools: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
{
    let backend = GlideBackend::new().for_sample::<T>();
    let expected_caps = ResamplerCapabilities::FIXED_RATIO
        | ResamplerCapabilities::VARIABLE_RATIO
        | ResamplerCapabilities::RATIO_GLIDE
        | ResamplerCapabilities::REALTIME_SAFE
        | ResamplerCapabilities::STANDALONE;
    assert_eq!(backend.capabilities(), expected_caps);
    assert!(backend.supports_format::<T::Repr>());
    assert!(backend.supports_precision::<T::Repr>());
    assert_eq!(backend.dither_state::<T::Repr>(), BackendDither::Disabled);
    backend
        .validate_route::<T::Repr>(DitherRoute::Forbidden)
        .expect("forbidden dither route");
    backend
        .validate_route::<T::Repr>(DitherRoute::DeviceEdge)
        .expect("device-edge dither route");
    assert!(matches!(
        backend.validate_format::<u8>(),
        Err(ResamplerBuildError::UnsupportedFormat {
            backend: "glide",
            domain: SampleDomain::UnsignedInt,
            bits: 8,
        })
    ));

    let settings = ResamplerSettings::builder()
        .channels(NonZeroUsize::MIN)
        .mode(ResamplerMode::VariableRatio {
            sample_rate: NonZeroU32::new(48_000).expect("rate"),
            initial_ratio: 1.0,
            glide: Some(RatioGlide::new(NonZeroU32::new(16).expect("ramp"), 1.5)),
        })
        .options(ResamplerOptions::builder().chunk_size(128).build())
        .pools(glide_pools())
        .build();
    let mut live = backend.build(&settings).expect("live glide");
    assert_eq!(live.output_delay(), 0);
    let first = stream_partitioned(&mut live, input, zero, &[13, 29, 7, 19], &[5, 11, 3, 17]);
    let mut reference_filtered = backend.build(&settings).expect("reference filtered");
    let full_cap = reference_filtered.output_frames_max();
    let unpartitioned_filtered = stream_partitioned(
        &mut reference_filtered,
        input,
        zero,
        &[input.len()],
        &[full_cap],
    );
    assert!(!first.is_empty());
    assert_eq!(first.len(), unpartitioned_filtered.len());
    let tolerance = T::filtered_partition_tolerance();
    for (idx, (&actual, &expected)) in first.iter().zip(&unpartitioned_filtered).enumerate() {
        let diff = (actual.normalized() - expected.normalized()).abs();
        assert!(
            diff <= tolerance,
            "filtered partition drift at frame {idx}: {diff} > {tolerance}"
        );
    }

    let linear_backend = GlideBackend::with_config(
        GlideConfig::builder()
            .interpolation(Interpolation::Linear)
            .anti_alias(false)
            .build(),
    )
    .for_sample::<T>();
    let mut linear_part = linear_backend.build(&settings).expect("linear partitioned");
    let mut linear_whole = linear_backend.build(&settings).expect("linear whole");
    let linear_cap = linear_whole.output_frames_max();
    let partitioned_linear = stream_partitioned(
        &mut linear_part,
        input,
        zero,
        &[13, 29, 7, 19],
        &[5, 11, 3, 17],
    );
    let whole_linear = stream_partitioned(
        &mut linear_whole,
        input,
        zero,
        &[input.len()],
        &[linear_cap],
    );
    assert_eq!(partitioned_linear, whole_linear);

    live.reset();
    let mut fresh = backend.build(&settings).expect("fresh glide");
    let replay = stream_partitioned(&mut live, input, zero, &[13, 29, 7, 19], &[5, 11, 3, 17]);
    let expected = stream_partitioned(&mut fresh, input, zero, &[13, 29, 7, 19], &[5, 11, 3, 17]);
    assert_eq!(replay, expected);

    live.reset();
    let silence = vec![zero; input.len()];
    let quiet = stream_partitioned(&mut live, &silence, zero, &[13, 29, 7, 19], &[5, 11, 3, 17]);
    assert!(!quiet.is_empty());
    assert!(quiet.iter().all(|&sample| sample == zero));
}

#[kithara::test(native)]
fn typed_glide_streaming_partitions_and_capabilities_allocate_nothing() {
    let raw: Vec<f32> = (0..128_u16)
        .map(|i| (std::f32::consts::TAU * f32::from(i) / 32.0).sin() * 0.5)
        .collect();
    let pcm16: Vec<Sample<i16>> = (0..128_u16)
        .map(|i| {
            let v = (std::f64::consts::TAU * f64::from(i) / 32.0).sin() * 16_000.0;
            Sample::<i16>::new(v.round().to_i16().expect("i16")).expect("i16 sample")
        })
        .collect();
    let pcm64: Vec<Sample<i64>> = (0..128_u16)
        .map(|i| {
            let v = (std::f64::consts::TAU * f64::from(i) / 32.0).sin() * 2.0_f64.powi(58);
            Sample::<i64>::new(v.round().to_i64().expect("i64")).expect("i64 sample")
        })
        .collect();
    let double: Vec<Sample<f64>> = (0..128_u16)
        .map(|i| {
            let v = (std::f64::consts::TAU * f64::from(i) / 32.0).sin() * 0.5 + 2.0_f64.powi(-40);
            Sample::<f64>::new(v).expect("f64 sample")
        })
        .collect();

    check_typed_streaming_heap(&raw, 0.0_f32);
    check_typed_streaming_heap(&pcm16, Sample::<i16>::new(0).expect("zero i16"));
    check_typed_streaming_heap(&pcm64, Sample::<i64>::new(0).expect("zero i64"));
    check_typed_streaming_heap(&double, Sample::<f64>::new(0.0).expect("zero f64"));
}
