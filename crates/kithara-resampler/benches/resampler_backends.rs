use std::num::{NonZeroU32, NonZeroUsize};

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, measurement::Measurement};
use kithara_bufpool::{HasPool, OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_dsp::interp::{Interpolation, sinc_hann_weights, weighted_frames, weighted_run};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use kithara_resampler::apple::AppleAudioConverterBackend;
#[cfg(feature = "resample-rubato")]
use kithara_resampler::rubato::{
    RubatoAlgorithm, RubatoBackend, RubatoConfig, RubatoResampler, RubatoSample,
};
use kithara_resampler::{
    MonoStream, MonoStreamConfig, Resampler, ResamplerBackend, ResamplerConfig, ResamplerMode,
    ResamplerOptions, ResamplerQuality, ResamplerSettings, create_resampler, glide::GlideSample,
};
#[cfg(feature = "resample-glide")]
use kithara_resampler::{
    RatioGlide,
    glide::{GlideBackend, GlideResampler},
};
use kithara_sample::{ConvertFrom, RoundNearest, Sample, SampleRepr};
use num_traits::cast::ToPrimitive;
#[cfg(feature = "resample-rubato")]
use rubato::{
    WindowFunction,
    interpolation::{get_nearest_times_4, interp_cubic},
    sinc_interpolator::{
        AvxSample, NeonSample, ScalarInterpolator, SincInterpolator, SseSample, make_interpolator,
    },
};

#[derive(Pool)]
pub(crate) struct BenchPools {
    samples: PoolSlot<f32>,
}

fn pools() -> PoolRegion<BenchPools> {
    BenchPools::builder(OverallBudget(64 * 1024 * 1024))
        .samples(PoolConfig::builder().max_buffers(64).build())
        .build()
        .unwrap_or_else(|error| panic!("bench pool region: {error}"))
}

fn resampler_backends(c: &mut Criterion) {
    const RATIOS: &[(u32, u32)] = &[
        (44_100, 48_000),
        (48_000, 44_100),
        (44_100, 22_050),
        (48_000, 48_000),
    ];

    const CHANNELS: &[usize] = &[1, 2];
    const BLOCKS: &[usize] = &[1_024, 4_096];

    let mut group = c.benchmark_group("resampler_backends");
    for &(source_rate, target_rate) in RATIOS {
        for &channels in CHANNELS {
            for &block in BLOCKS {
                group.throughput(Throughput::Elements(block.to_u64().unwrap_or(u64::MAX)));
                bench_compiled_backends(&mut group, source_rate, target_rate, channels, block);
            }
        }
    }
    group.finish();
}

#[cfg(feature = "resample-glide")]
fn resampler_glide_paths(c: &mut Criterion) {
    const BLOCK: usize = 1_024;
    const CHANNELS: usize = 2;
    const EXACT_OUTPUT: usize = 819;
    const STEADY: &[(&str, f64)] = &[("up", 1.25), ("down", 0.8)];
    const RAMP_BLOCKS: &[usize] = &[64, 128, 1_024];
    const RAMPS: &[(&str, f64, f64)] = &[("up", 1.0, 1.5), ("down", 1.5, 0.8)];

    let mut group = c.benchmark_group("resampler_glide_paths");
    group.throughput(Throughput::Elements(BLOCK.to_u64().unwrap_or(u64::MAX)));
    let input = input_buffers(CHANNELS, BLOCK);
    for &(name, ratio) in STEADY {
        let mut resampler = build_glide(ratio, BLOCK);
        let mut output = output_buffers(CHANNELS, resampler.output_frames_next());
        group.bench_function(format!("steady/{name}"), |b| {
            b.iter(|| {
                let process = process_once(&mut resampler, CHANNELS, &input, &mut output);
                std::hint::black_box(process);
            });
        });
    }
    let mut resampler = build_glide(1.0, BLOCK);
    let mut output = output_buffers(CHANNELS, EXACT_OUTPUT);
    group.bench_function("exact_span/exact", |b| {
        b.iter(|| {
            let (left, right) = output.split_at_mut(1);
            resampler
                .process_exact_span(
                    &[&input[0][..], &input[1][..]],
                    &mut [&mut left[0][..], &mut right[0][..]],
                )
                .unwrap_or_else(|err| panic!("exact span should render: {err}"));
        });
    });
    for &block in RAMP_BLOCKS {
        group.throughput(Throughput::Elements(block.to_u64().unwrap_or(u64::MAX)));
        let input = input_buffers(CHANNELS, block);
        for &(name, initial, target) in RAMPS {
            let mut resampler = build_glide(initial, block);
            restart_glide_ramp(&mut resampler, target);
            let mut output = output_buffers(CHANNELS, resampler.output_frames_next());
            group.bench_function(format!("ramp/{name}_{block}"), |b| {
                b.iter(|| {
                    restart_glide_ramp(&mut resampler, target);
                    let process = process_once(&mut resampler, CHANNELS, &input, &mut output);
                    std::hint::black_box(process);
                });
            });
        }
    }
    group.finish();
}

fn bench_compiled_backends<M>(
    group: &mut criterion::BenchmarkGroup<'_, M>,
    source_rate: u32,
    target_rate: u32,
    channels: usize,
    block: usize,
) where
    M: Measurement,
{
    #[cfg(feature = "resample-rubato")]
    bench_backend(
        group,
        "rubato-async",
        RubatoBackend::with_config(
            RubatoConfig::builder()
                .algorithm(RubatoAlgorithm::Async)
                .build(),
        ),
        source_rate,
        target_rate,
        channels,
        block,
    );
    #[cfg(feature = "resample-rubato")]
    bench_backend(
        group,
        "rubato/config-fft",
        RubatoBackend::with_config(
            RubatoConfig::builder()
                .algorithm(RubatoAlgorithm::Fft)
                .build(),
        ),
        source_rate,
        target_rate,
        channels,
        block,
    );
    #[cfg(feature = "resample-glide")]
    bench_backend(
        group,
        "glide",
        GlideBackend::new(),
        source_rate,
        target_rate,
        channels,
        block,
    );
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    bench_backend(
        group,
        "apple-audio-converter",
        AppleAudioConverterBackend::new(),
        source_rate,
        target_rate,
        channels,
        block,
    );
}

fn bench_backend<M, B>(
    group: &mut criterion::BenchmarkGroup<'_, M>,
    backend_name: &'static str,
    backend: B,
    source_rate: u32,
    target_rate: u32,
    channels: usize,
    block: usize,
) where
    M: Measurement,
    B: ResamplerBackend,
{
    let mut resampler = build_resampler(backend, source_rate, target_rate, channels, block);
    let input = input_buffers(channels, block);
    let mut output = output_buffers(channels, resampler.output_frames_next());
    let id = BenchmarkId::new(
        backend_name,
        format!("r{source_rate}_{target_rate}_c{channels}_f{block}"),
    );
    group.bench_with_input(id, &block, |b, _| {
        b.iter(|| {
            resampler.reset();
            let process = process_once(&mut resampler, channels, &input, &mut output);
            std::hint::black_box(process);
        });
    });
}

fn build_resampler<B>(
    backend: B,
    source_rate: u32,
    target_rate: u32,
    channels: usize,
    block: usize,
) -> B::Resampler
where
    B: ResamplerBackend,
{
    let settings = ResamplerSettings::builder()
        .channels(non_zero_usize(channels))
        .mode(ResamplerMode::FixedRatio {
            source_sample_rate: non_zero_u32(source_rate),
            target_sample_rate: non_zero_u32(target_rate),
        })
        .options(ResamplerOptions::builder().chunk_size(block).build())
        .pools(pools())
        .build();
    let config = ResamplerConfig::builder()
        .backend(backend)
        .settings(settings)
        .build();
    create_resampler(&config).unwrap_or_else(|err| panic!("resampler should build: {err}"))
}

#[cfg(feature = "resample-glide")]
fn build_glide(initial_ratio: f64, block: usize) -> GlideResampler {
    let settings = ResamplerSettings::builder()
        .channels(non_zero_usize(2))
        .mode(ResamplerMode::VariableRatio {
            sample_rate: non_zero_u32(48_000),
            initial_ratio,
            glide: None,
        })
        .options(ResamplerOptions::builder().chunk_size(block).build())
        .pools(pools())
        .build();
    GlideBackend::new()
        .build(&settings)
        .unwrap_or_else(|err| panic!("glide should build: {err}"))
}

#[cfg(feature = "resample-glide")]
fn restart_glide_ramp(resampler: &mut GlideResampler, target_ratio: f64) {
    resampler.reset();
    resampler
        .control_mut()
        .expect("glide control")
        .glide_ratio(RatioGlide::new(
            NonZeroU32::new(64).expect("ramp frames"),
            target_ratio,
        ))
        .unwrap_or_else(|err| panic!("glide should be accepted: {err}"));
}

fn input_buffers(channels: usize, frames: usize) -> Vec<Vec<f32>> {
    (0..channels)
        .map(|channel| {
            (0..frames)
                .map(|frame| {
                    let frame = frame.to_f32().unwrap_or(0.0);
                    let channel = channel.to_f32().unwrap_or(0.0);
                    (frame.mul_add(0.017, channel * 0.13)).sin()
                })
                .collect()
        })
        .collect()
}

const fn non_zero_u32(value: u32) -> NonZeroU32 {
    NonZeroU32::new(value).expect("value must be non-zero")
}

const fn non_zero_usize(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).expect("value must be non-zero")
}

fn output_buffers(channels: usize, frames: usize) -> Vec<Vec<f32>> {
    (0..channels).map(|_| vec![0.0; frames]).collect()
}

fn process_once<R: Resampler + ?Sized>(
    resampler: &mut R,
    channels: usize,
    input: &[Vec<f32>],
    output: &mut [Vec<f32>],
) -> kithara_resampler::ResamplerProcess {
    match channels {
        1 => {
            let input_refs = [&input[0][..]];
            let mut output_refs = [&mut output[0][..]];
            resampler
                .process_into_buffer(&input_refs, &mut output_refs)
                .unwrap_or_else(|err| panic!("resampler process should succeed: {err}"))
        }
        2 => {
            let input_refs = [&input[0][..], &input[1][..]];
            let (left, right) = output.split_at_mut(1);
            let mut output_refs = [&mut left[0][..], &mut right[0][..]];
            resampler
                .process_into_buffer(&input_refs, &mut output_refs)
                .unwrap_or_else(|err| panic!("resampler process should succeed: {err}"))
        }
        _ => panic!("bench supports mono and stereo"),
    }
}

fn criterion_benchmarks(c: &mut Criterion) {
    resampler_backends(c);
    resampler_glide_paths(c);
    native_precision_controls(c);
}

struct NativePrepared {
    resampler: Box<dyn Resampler>,
    input: Vec<Vec<f32>>,
    output: Vec<Vec<f32>>,
    channels: usize,
}

fn native_parameters(index: usize) -> (u32, u32, usize, usize) {
    const RATIOS: [(u32, u32); 4] = [
        (44_100, 48_000),
        (48_000, 44_100),
        (44_100, 22_050),
        (48_000, 48_000),
    ];
    let (source_rate, target_rate) = RATIOS[index / 4];
    let channels = [1, 2][(index / 2) % 2];
    let block = [1_024, 4_096][index % 2];
    (source_rate, target_rate, channels, block)
}

fn native_prepare<B: ResamplerBackend>(index: usize, backend: B) -> NativePrepared {
    let (source_rate, target_rate, channels, block) = native_parameters(index);
    let resampler = build_resampler(backend, source_rate, target_rate, channels, block);
    let output = output_buffers(channels, resampler.output_frames_next());
    NativePrepared {
        resampler: Box::new(resampler),
        input: input_buffers(channels, block),
        output,
        channels,
    }
}

fn native_process(mut prepared: NativePrepared) -> NativePrepared {
    prepared.resampler.reset();
    let process = process_once(
        &mut *prepared.resampler,
        prepared.channels,
        &prepared.input,
        &mut prepared.output,
    );
    std::hint::black_box(process);
    prepared
}

#[cfg(feature = "resample-rubato")]
fn native_rubato_async_prepare(index: usize) -> NativePrepared {
    native_prepare(
        index,
        RubatoBackend::with_config(
            RubatoConfig::builder()
                .algorithm(RubatoAlgorithm::Async)
                .build(),
        ),
    )
}

#[cfg(feature = "resample-rubato")]
#[metabench::benchmark(RUBATO_ASYNC, "resampler_backends", "rubato-async", gungraun_setup = native_rubato_async_prepare)]
#[bench::r44100_48000_c1_f1024(0_usize)]
#[bench::r44100_48000_c1_f4096(1_usize)]
#[bench::r44100_48000_c2_f1024(2_usize)]
#[bench::r44100_48000_c2_f4096(3_usize)]
#[bench::r48000_44100_c1_f1024(4_usize)]
#[bench::r48000_44100_c1_f4096(5_usize)]
#[bench::r48000_44100_c2_f1024(6_usize)]
#[bench::r48000_44100_c2_f4096(7_usize)]
#[bench::r44100_22050_c1_f1024(8_usize)]
#[bench::r44100_22050_c1_f4096(9_usize)]
#[bench::r44100_22050_c2_f1024(10_usize)]
#[bench::r44100_22050_c2_f4096(11_usize)]
#[bench::r48000_48000_c1_f1024(12_usize)]
#[bench::r48000_48000_c1_f4096(13_usize)]
#[bench::r48000_48000_c2_f1024(14_usize)]
#[bench::r48000_48000_c2_f4096(15_usize)]
fn native_rubato_async(prepared: NativePrepared) -> NativePrepared {
    native_process(prepared)
}

#[cfg(feature = "resample-rubato")]
fn native_rubato_fft_prepare(index: usize) -> NativePrepared {
    native_prepare(
        index,
        RubatoBackend::with_config(
            RubatoConfig::builder()
                .algorithm(RubatoAlgorithm::Fft)
                .build(),
        ),
    )
}

#[cfg(feature = "resample-rubato")]
#[metabench::benchmark(RUBATO_FFT, "resampler_backends", "rubato/config-fft", gungraun_setup = native_rubato_fft_prepare)]
#[bench::r44100_48000_c1_f1024(0_usize)]
#[bench::r44100_48000_c1_f4096(1_usize)]
#[bench::r44100_48000_c2_f1024(2_usize)]
#[bench::r44100_48000_c2_f4096(3_usize)]
#[bench::r48000_44100_c1_f1024(4_usize)]
#[bench::r48000_44100_c1_f4096(5_usize)]
#[bench::r48000_44100_c2_f1024(6_usize)]
#[bench::r48000_44100_c2_f4096(7_usize)]
#[bench::r44100_22050_c1_f1024(8_usize)]
#[bench::r44100_22050_c1_f4096(9_usize)]
#[bench::r44100_22050_c2_f1024(10_usize)]
#[bench::r44100_22050_c2_f4096(11_usize)]
#[bench::r48000_48000_c1_f1024(12_usize)]
#[bench::r48000_48000_c1_f4096(13_usize)]
#[bench::r48000_48000_c2_f1024(14_usize)]
#[bench::r48000_48000_c2_f4096(15_usize)]
fn native_rubato_fft(prepared: NativePrepared) -> NativePrepared {
    native_process(prepared)
}

#[cfg(feature = "resample-glide")]
fn native_glide_prepare(index: usize) -> NativePrepared {
    native_prepare(index, GlideBackend::new())
}

#[cfg(feature = "resample-glide")]
#[metabench::benchmark(GLIDE, "resampler_backends", "glide", gungraun_setup = native_glide_prepare)]
#[bench::r44100_48000_c1_f1024(0_usize)]
#[bench::r44100_48000_c1_f4096(1_usize)]
#[bench::r44100_48000_c2_f1024(2_usize)]
#[bench::r44100_48000_c2_f4096(3_usize)]
#[bench::r48000_44100_c1_f1024(4_usize)]
#[bench::r48000_44100_c1_f4096(5_usize)]
#[bench::r48000_44100_c2_f1024(6_usize)]
#[bench::r48000_44100_c2_f4096(7_usize)]
#[bench::r44100_22050_c1_f1024(8_usize)]
#[bench::r44100_22050_c1_f4096(9_usize)]
#[bench::r44100_22050_c2_f1024(10_usize)]
#[bench::r44100_22050_c2_f4096(11_usize)]
#[bench::r48000_48000_c1_f1024(12_usize)]
#[bench::r48000_48000_c1_f4096(13_usize)]
#[bench::r48000_48000_c2_f1024(14_usize)]
#[bench::r48000_48000_c2_f4096(15_usize)]
fn native_glide(prepared: NativePrepared) -> NativePrepared {
    native_process(prepared)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn native_apple_prepare(index: usize) -> NativePrepared {
    native_prepare(index, AppleAudioConverterBackend::new())
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
#[metabench::benchmark(APPLE_AUDIO_CONVERTER, "resampler_backends", "apple-audio-converter", gungraun_setup = native_apple_prepare)]
#[bench::r44100_48000_c1_f1024(0_usize)]
#[bench::r44100_48000_c1_f4096(1_usize)]
#[bench::r44100_48000_c2_f1024(2_usize)]
#[bench::r44100_48000_c2_f4096(3_usize)]
#[bench::r48000_44100_c1_f1024(4_usize)]
#[bench::r48000_44100_c1_f4096(5_usize)]
#[bench::r48000_44100_c2_f1024(6_usize)]
#[bench::r48000_44100_c2_f4096(7_usize)]
#[bench::r44100_22050_c1_f1024(8_usize)]
#[bench::r44100_22050_c1_f4096(9_usize)]
#[bench::r44100_22050_c2_f1024(10_usize)]
#[bench::r44100_22050_c2_f4096(11_usize)]
#[bench::r48000_48000_c1_f1024(12_usize)]
#[bench::r48000_48000_c1_f4096(13_usize)]
#[bench::r48000_48000_c2_f1024(14_usize)]
#[bench::r48000_48000_c2_f4096(15_usize)]
#[cfg(any(target_os = "macos", target_os = "ios"))]
fn native_apple(prepared: NativePrepared) -> NativePrepared {
    native_process(prepared)
}

struct GlidePrepared {
    resampler: GlideResampler,
    input: Vec<Vec<f32>>,
    output: Vec<Vec<f32>>,
    exact: bool,
}

fn glide_prepare(index: usize) -> GlidePrepared {
    let (ratio, exact) = [(1.25, false), (0.8, false), (1.0, true)][index];
    let resampler = build_glide(ratio, 1_024);
    let output_frames = if exact {
        819
    } else {
        resampler.output_frames_next()
    };
    GlidePrepared {
        resampler,
        input: input_buffers(2, 1_024),
        output: output_buffers(2, output_frames),
        exact,
    }
}

fn glide_action(mut prepared: GlidePrepared) -> GlidePrepared {
    if prepared.exact {
        let (left, right) = prepared.output.split_at_mut(1);
        prepared
            .resampler
            .process_exact_span(
                &[&prepared.input[0][..], &prepared.input[1][..]],
                &mut [&mut left[0][..], &mut right[0][..]],
            )
            .unwrap_or_else(|err| panic!("exact span should render: {err}"));
    } else {
        let process = process_once(
            &mut prepared.resampler,
            2,
            &prepared.input,
            &mut prepared.output,
        );
        std::hint::black_box(process);
    }
    prepared
}

#[metabench::benchmark(GLIDE_STEADY, "resampler_glide_paths", "steady", gungraun_setup = glide_prepare)]
#[bench::up(0_usize)]
#[bench::down(1_usize)]
fn native_glide_steady(prepared: GlidePrepared) -> GlidePrepared {
    glide_action(prepared)
}

#[metabench::benchmark(GLIDE_EXACT, "resampler_glide_paths", "exact_span", gungraun_setup = glide_prepare)]
#[bench::exact(2_usize)]
fn native_glide_exact(prepared: GlidePrepared) -> GlidePrepared {
    glide_action(prepared)
}

struct GlideRampPrepared {
    resampler: GlideResampler,
    input: Vec<Vec<f32>>,
    output: Vec<Vec<f32>>,
    target_ratio: f64,
}

fn glide_ramp_prepare(index: usize) -> GlideRampPrepared {
    const BLOCKS: [usize; 3] = [64, 128, 1_024];
    const RAMPS: [(f64, f64); 2] = [(1.0, 1.5), (1.5, 0.8)];
    let block = BLOCKS[index / 2];
    let (initial, target_ratio) = RAMPS[index % 2];
    let mut resampler = build_glide(initial, block);
    restart_glide_ramp(&mut resampler, target_ratio);
    GlideRampPrepared {
        output: output_buffers(2, resampler.output_frames_next()),
        input: input_buffers(2, block),
        resampler,
        target_ratio,
    }
}

#[metabench::benchmark(GLIDE_RAMP, "resampler_glide_paths", "ramp", gungraun_setup = glide_ramp_prepare)]
#[bench::up_64(0_usize)]
#[bench::down_64(1_usize)]
#[bench::up_128(2_usize)]
#[bench::down_128(3_usize)]
#[bench::up_1024(4_usize)]
#[bench::down_1024(5_usize)]
fn native_glide_ramp(mut prepared: GlideRampPrepared) -> GlideRampPrepared {
    restart_glide_ramp(&mut prepared.resampler, prepared.target_ratio);
    let process = process_once(
        &mut prepared.resampler,
        2,
        &prepared.input,
        &mut prepared.output,
    );
    std::hint::black_box(process);
    prepared
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [
        RUBATO_ASYNC,
        RUBATO_FFT,
        GLIDE,
        APPLE_AUDIO_CONVERTER,
        GLIDE_STEADY,
        GLIDE_EXACT,
        GLIDE_RAMP,
        TYPED_GLIDE_STARTUP,
        TYPED_GLIDE_STEADY,
        TYPED_GLIDE_RAMP,
        TYPED_GLIDE_DRAIN,
        TYPED_RUBATO_STARTUP,
        TYPED_RUBATO_STEADY,
        TYPED_RUBATO_DRAIN
    ],
    allocator = std::alloc::System,
);

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [
        RUBATO_ASYNC,
        RUBATO_FFT,
        GLIDE,
        GLIDE_STEADY,
        GLIDE_EXACT,
        GLIDE_RAMP,
        TYPED_GLIDE_STARTUP,
        TYPED_GLIDE_STEADY,
        TYPED_GLIDE_RAMP,
        TYPED_GLIDE_DRAIN,
        TYPED_RUBATO_STARTUP,
        TYPED_RUBATO_STEADY,
        TYPED_RUBATO_DRAIN
    ],
    allocator = std::alloc::System,
);

mod consts {
    pub(super) const TYPED_BLOCK: usize = 1_024;
    pub(super) const IRREGULAR: usize = 13;
    pub(super) const ADAPT_RAMP_FRAMES: u32 = 512;
}

#[derive(Pool)]
struct TypedBenchPools {
    samples: PoolSlot<f32>,
    integer: PoolSlot<VecKey<i128, 8>>,
    positions: PoolSlot<VecKey<(usize, f64), 8>>,
    double: PoolSlot<VecKey<f64, 8>>,
    i16_output: PoolSlot<VecKey<Sample<i16>, 8>>,
    integer_output: PoolSlot<VecKey<Sample<i64>, 8>>,
    double_output: PoolSlot<VecKey<Sample<f64>, 8>>,
}

fn typed_pools() -> PoolRegion<TypedBenchPools> {
    let pool = PoolConfig::builder().max_buffers(64).build();
    TypedBenchPools::builder(OverallBudget(32 * 1024 * 1024))
        .samples(pool)
        .integer(pool)
        .double(pool)
        .positions(pool)
        .i16_output(pool)
        .integer_output(pool)
        .double_output(pool)
        .build()
        .unwrap_or_else(|error| panic!("typed bench pools: {error}"))
}

fn typed_config<B>(
    backend: B,
    mode: ResamplerMode,
    pools: PoolRegion<TypedBenchPools>,
) -> ResamplerConfig<B, TypedBenchPools> {
    let settings = ResamplerSettings::builder()
        .channels(NonZeroUsize::MIN)
        .mode(mode)
        .quality(ResamplerQuality::High)
        .options(
            ResamplerOptions::builder()
                .chunk_size(consts::TYPED_BLOCK)
                .build(),
        )
        .pools(pools)
        .build();
    ResamplerConfig::builder()
        .backend(backend)
        .settings(settings)
        .build()
}

fn process_mono<T>(
    resampler: &mut impl Resampler<T>,
    input: &[T],
    output: &mut [T],
) -> kithara_resampler::ResamplerProcess {
    resampler
        .process_into_buffer(&[input], &mut [output])
        .unwrap_or_else(|err| panic!("mono block: {err}"))
}

fn flush_mono<T>(
    resampler: &mut impl Resampler<T>,
    input: &[T],
    output: &mut [T],
) -> kithara_resampler::ResamplerProcess {
    resampler
        .flush_into_buffer(&[input], &mut [output])
        .unwrap_or_else(|err| panic!("final input: {err}"))
}

fn drain_mono<T>(resampler: &mut impl Resampler<T>, output: &mut [T]) -> usize {
    resampler
        .drain_into_buffer(&mut [output])
        .unwrap_or_else(|err| panic!("drain: {err}"))
}

fn drain_tail<T>(resampler: &mut impl Resampler<T>, output: &mut [T]) -> usize {
    let mut total = 0;
    for _ in 0..64 {
        let produced = drain_mono(resampler, output);
        if produced == 0 {
            return total;
        }
        total += produced;
    }
    panic!("tail did not drain")
}

fn glide_mode(ratio: f64) -> ResamplerMode {
    ResamplerMode::VariableRatio {
        sample_rate: non_zero_u32(48_000),
        initial_ratio: ratio,
        glide: None,
    }
}

fn build_typed_glide<T>(pools: PoolRegion<TypedBenchPools>, ratio: f64) -> GlideResampler<T>
where
    T: GlideSample,
    TypedBenchPools: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
{
    let config = typed_config(
        GlideBackend::new().for_sample::<T>(),
        glide_mode(ratio),
        pools,
    );
    create_resampler(&config).unwrap_or_else(|err| panic!("typed Glide: {err}"))
}

fn apply_glide_frames<T: GlideSample>(resampler: &mut GlideResampler<T>, frames: u32, target: f64) {
    resampler
        .control_mut()
        .expect("glide control")
        .glide_ratio(RatioGlide::new(non_zero_u32(frames), target))
        .unwrap_or_else(|err| panic!("glide: {err}"));
}

fn apply_glide<T: GlideSample>(resampler: &mut GlideResampler<T>, target: f64) {
    apply_glide_frames(resampler, 1_024, target);
}

fn process_ramp_block<T: GlideSample>(
    resampler: &mut GlideResampler<T>,
    input: &[T],
    output: &mut [T],
) -> (usize, usize) {
    let mut consumed = 0;
    let mut produced = 0;
    while consumed < input.len() && produced < output.len() {
        let done = process_mono(resampler, &input[consumed..], &mut output[produced..]);
        if done.first() == 0 && done.second() == 0 {
            break;
        }
        consumed += done.first();
        produced += done.second();
    }
    (consumed, produced)
}

fn process_ramp_via_f32<S: SampleRepr>(
    resampler: &mut GlideResampler<f32>,
    input: &[Sample<S>],
    single_in: &mut [f32],
    single_out: &mut [f32],
    output: &mut [Sample<S>],
) -> (usize, usize)
where
    Sample<S>: ConvertFrom<Sample<f32>, RoundNearest>,
    Sample<f32>: ConvertFrom<Sample<S>, RoundNearest>,
{
    adapt_to_f32(input, single_in);
    let (consumed, produced) = process_ramp_block(resampler, single_in, single_out);
    adapt_from_f32(&single_out[..produced], &mut output[..produced]);
    (consumed, produced)
}

fn bench_glide_paths<T>(c: &mut Criterion, name: &str, fill: T)
where
    T: GlideSample + Copy,
    TypedBenchPools: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
{
    let pools = typed_pools();
    let input = vec![fill; consts::TYPED_BLOCK];
    let irregular = vec![fill; consts::IRREGULAR];
    let mut group = c.benchmark_group(format!("resampler_native/glide_quadratic_rbj/{name}"));
    group.bench_function("startup", |b| {
        b.iter(|| build_typed_glide::<T>(pools.clone(), 1.25));
    });
    for &(case, ratio) in &[("steady", 1.25), ("near_unity", 1.01), ("down_four", 4.0)] {
        let mut resampler = build_typed_glide::<T>(pools.clone(), ratio);
        let mut output = vec![fill; resampler.output_frames_max()];
        process_mono(&mut resampler, &input, &mut output);
        group.bench_function(case, |b| {
            b.iter(|| process_mono(&mut resampler, &input, &mut output));
        });
    }
    let mut scratch = vec![fill; consts::TYPED_BLOCK];
    group.bench_function("glide", |b| {
        b.iter_batched_ref(
            || build_typed_glide::<T>(pools.clone(), 1.25),
            |ramp| {
                apply_glide(ramp, 0.8);
                process_mono(ramp, &input, &mut scratch)
            },
            BatchSize::PerIteration,
        );
    });
    let mut filtered = build_typed_glide::<T>(pools.clone(), 1.25);
    let mut span = |frames: usize| {
        filtered
            .process_exact_span(&[input.as_slice()], &mut [&mut scratch[..frames]])
            .expect("filtered span");
        std::hint::black_box(&scratch[..frames]);
    };
    span(819);
    group.bench_function("cutoff", |b| {
        b.iter(|| {
            span(512);
            span(819);
        });
    });
    let mut resampler = build_typed_glide::<T>(pools, 1.25);
    let mut output = vec![fill; resampler.output_frames_max()];
    group.bench_function("irregular", |b| {
        b.iter(|| process_mono(&mut resampler, &irregular, &mut output));
    });
    resampler.reset();
    flush_mono(&mut resampler, &irregular, &mut output);
    group.bench_function("drain_no_tail", |b| {
        b.iter(|| drain_mono(&mut resampler, &mut output));
    });
    group.finish();
}

fn bench_adaptation<S: SampleRepr, D: SampleRepr>(c: &mut Criterion, name: &str, value: Sample<S>)
where
    Sample<D>: ConvertFrom<Sample<S>, RoundNearest>,
{
    let input = vec![value; consts::TYPED_BLOCK];
    let mut output =
        vec![Sample::<D>::convert_from(value, RoundNearest).expect("fixture"); consts::TYPED_BLOCK];
    c.bench_function(&format!("resampler_adaptation/{name}"), |b| {
        b.iter(|| {
            for (dst, &src) in output.iter_mut().zip(std::hint::black_box(&input)) {
                *dst = src.try_convert(RoundNearest).expect("finite PCM");
            }
            std::hint::black_box(&output);
        });
    });
}

fn adapt_to_f32<S: SampleRepr>(src: &[Sample<S>], dst: &mut [f32])
where
    Sample<f32>: ConvertFrom<Sample<S>, RoundNearest>,
{
    for (out, &sample) in dst.iter_mut().zip(std::hint::black_box(src)) {
        *out = Sample::<f32>::convert_from(sample, RoundNearest)
            .expect("input conversion")
            .get();
    }
}

fn adapt_from_f32<S: SampleRepr>(src: &[f32], dst: &mut [Sample<S>])
where
    Sample<S>: ConvertFrom<Sample<f32>, RoundNearest>,
{
    for (out, &sample) in dst.iter_mut().zip(src) {
        *out = Sample::<f32>::new(sample)
            .expect("finite output")
            .try_convert(RoundNearest)
            .expect("output conversion");
    }
}

fn adapt_f64_to_f32(src: &[f64], dst: &mut [f32]) {
    for (out, &sample) in dst.iter_mut().zip(std::hint::black_box(src)) {
        *out = Sample::<f32>::convert_from(
            Sample::<f64>::new(sample).expect("finite f64"),
            RoundNearest,
        )
        .expect("f64 to f32")
        .get();
    }
}

fn adapt_f32_to_f64(src: &[f32], dst: &mut [f64]) {
    for (out, &sample) in dst.iter_mut().zip(src) {
        *out = f64::from(sample);
    }
}

fn build_rubato_high<T>(pools: PoolRegion<TypedBenchPools>) -> RubatoResampler<T>
where
    T: RubatoSample,
    TypedBenchPools: HasPool<T::Pool>,
{
    let mode = ResamplerMode::FixedRatio {
        source_sample_rate: non_zero_u32(48_000),
        target_sample_rate: non_zero_u32(44_100),
    };
    let config = typed_config(RubatoBackend::new().for_sample::<T>(), mode, pools);
    create_resampler(&config).unwrap_or_else(|err| panic!("typed Rubato: {err}"))
}

fn drain_tail_via_f32(
    resampler: &mut RubatoResampler<f32>,
    single_out: &mut [f32],
    output: &mut [f64],
) -> usize {
    let mut total = 0;
    for _ in 0..64 {
        let produced = drain_mono(resampler, single_out);
        if produced == 0 {
            return total;
        }
        adapt_f32_to_f64(&single_out[..produced], &mut output[..produced]);
        total += produced;
    }
    panic!("tail did not drain")
}

fn bench_glide_adaptation<S: SampleRepr>(
    c: &mut Criterion,
    name: &str,
    input: &[Sample<S>],
    tolerance: f32,
) where
    Sample<S>: GlideSample + ConvertFrom<Sample<f32>, RoundNearest>,
    Sample<f32>: ConvertFrom<Sample<S>, RoundNearest>,
    TypedBenchPools: HasPool<<Sample<S> as GlideSample>::Pool>
        + HasPool<<Sample<S> as GlideSample>::Positions>
        + HasPool<<Sample<S> as GlideSample>::Output>,
{
    let pools = typed_pools();
    let mut native = build_typed_glide::<Sample<S>>(pools.clone(), 1.25);
    let mut adapted = build_typed_glide::<f32>(pools.clone(), 1.25);
    let out_max = native.output_frames_max().max(adapted.output_frames_max());
    let mut single_in = vec![0.0_f32; input.len()];
    let mut single_out = vec![0.0_f32; out_max];
    let mut direct = vec![input[0]; 819];
    let mut converted = direct.clone();
    let mut render_native = |dst: &mut [Sample<S>]| {
        native
            .process_exact_span(&[std::hint::black_box(input)], &mut [dst])
            .expect("native span");
    };
    let mut render_adapted = |dst: &mut [Sample<S>]| {
        adapt_to_f32(input, &mut single_in);
        adapted
            .process_exact_span(&[single_in.as_slice()], &mut [&mut single_out[..dst.len()]])
            .expect("adapted span");
        adapt_from_f32(&single_out[..dst.len()], dst);
    };
    render_native(&mut direct);
    render_adapted(&mut converted);
    assert_samples_close(&direct, &converted, tolerance);

    let mut group = c.benchmark_group(format!("resampler_adaptation/glide_quadratic_rbj/{name}"));
    group.bench_function("native", |b| {
        b.iter(|| {
            render_native(&mut direct);
            std::hint::black_box(&direct);
        });
    });
    group.bench_function("via_f32", |b| {
        b.iter(|| {
            render_adapted(&mut converted);
            std::hint::black_box(&converted);
        });
    });
    group.bench_function("startup/native", |b| {
        b.iter(|| build_typed_glide::<Sample<S>>(pools.clone(), 1.25));
    });
    group.bench_function("startup/via_f32", |b| {
        b.iter(|| {
            (
                build_typed_glide::<f32>(pools.clone(), 1.25),
                vec![0.0_f32; input.len()],
                vec![0.0_f32; out_max],
            )
        });
    });
    bench_glide_adaptation_steady_and_ramp(&mut group, &pools, input, tolerance);
    bench_glide_adaptation_drain(&mut group, &pools, input);
    group.finish();
}

fn assert_samples_close<S: SampleRepr>(left: &[Sample<S>], right: &[Sample<S>], tolerance: f32)
where
    Sample<f32>: ConvertFrom<Sample<S>, RoundNearest>,
{
    assert_eq!(left.len(), right.len());
    for (&a, &b) in left.iter().zip(right) {
        let level = |x| {
            Sample::<f32>::convert_from(x, RoundNearest)
                .expect("level")
                .get()
        };
        assert!((level(a) - level(b)).abs() < tolerance);
    }
}

fn bench_glide_adaptation_steady_and_ramp<M, S>(
    group: &mut criterion::BenchmarkGroup<'_, M>,
    pools: &PoolRegion<TypedBenchPools>,
    input: &[Sample<S>],
    tolerance: f32,
) where
    M: Measurement,
    S: SampleRepr,
    Sample<S>: GlideSample + ConvertFrom<Sample<f32>, RoundNearest>,
    Sample<f32>: ConvertFrom<Sample<S>, RoundNearest>,
    TypedBenchPools: HasPool<<Sample<S> as GlideSample>::Pool>
        + HasPool<<Sample<S> as GlideSample>::Positions>
        + HasPool<<Sample<S> as GlideSample>::Output>,
{
    let mut steady_native = build_typed_glide::<Sample<S>>(pools.clone(), 1.25);
    let mut steady_adapted = build_typed_glide::<f32>(pools.clone(), 1.25);
    let out_max = steady_native
        .output_frames_max()
        .max(steady_adapted.output_frames_max())
        .max(consts::TYPED_BLOCK * 2);
    let len = input.len();
    let mut ring = Vec::with_capacity(len * 2);
    ring.extend_from_slice(input);
    ring.extend_from_slice(input);
    let mut native_out = vec![input[0]; out_max];
    let mut adapted_out = vec![input[0]; out_max];
    let mut single_in = vec![0.0_f32; len];
    let mut single_out = vec![0.0_f32; out_max];

    let mut native_off = 0_usize;
    let mut adapted_off = 0_usize;
    for _ in 0..2 {
        let native_slice = &ring[native_off..native_off + len];
        let adapted_slice = &ring[adapted_off..adapted_off + len];
        let native_counts = process_mono(&mut steady_native, native_slice, &mut native_out);
        adapt_to_f32(adapted_slice, &mut single_in);
        let adapted_counts = process_mono(&mut steady_adapted, &single_in, &mut single_out);
        adapt_from_f32(
            &single_out[..adapted_counts.second()],
            &mut adapted_out[..adapted_counts.second()],
        );
        assert_eq!(native_counts, adapted_counts);
        assert_samples_close(
            &native_out[..native_counts.second()],
            &adapted_out[..adapted_counts.second()],
            tolerance,
        );
        native_off = (native_off + native_counts.first()) % len;
        adapted_off = (adapted_off + adapted_counts.first()) % len;
    }

    let mut check_ramp_native = build_typed_glide::<Sample<S>>(pools.clone(), 1.25);
    let mut check_ramp_adapted = build_typed_glide::<f32>(pools.clone(), 1.25);
    apply_glide_frames(&mut check_ramp_native, consts::ADAPT_RAMP_FRAMES, 0.8);
    apply_glide_frames(&mut check_ramp_adapted, consts::ADAPT_RAMP_FRAMES, 0.8);
    let ramp_native_counts = process_ramp_block(&mut check_ramp_native, input, &mut native_out);
    let ramp_adapted_counts = process_ramp_via_f32(
        &mut check_ramp_adapted,
        input,
        &mut single_in,
        &mut single_out,
        &mut adapted_out,
    );
    assert_eq!(ramp_native_counts, ramp_adapted_counts);
    assert!(
        ramp_native_counts.1 > usize::try_from(consts::ADAPT_RAMP_FRAMES).expect("ramp"),
        "ramp must complete past the retune boundary"
    );
    assert_samples_close(
        &native_out[..ramp_native_counts.1],
        &adapted_out[..ramp_adapted_counts.1],
        tolerance,
    );

    group.bench_function("steady/native", |b| {
        b.iter(|| {
            let slice = &ring[native_off..native_off + len];
            let counts = process_mono(
                &mut steady_native,
                std::hint::black_box(slice),
                &mut native_out,
            );
            native_off = (native_off + counts.first()) % len;
            std::hint::black_box((counts, &native_out[..counts.second()]));
        });
    });
    group.bench_function("steady/via_f32", |b| {
        b.iter(|| {
            let slice = &ring[adapted_off..adapted_off + len];
            adapt_to_f32(slice, &mut single_in);
            let counts = process_mono(&mut steady_adapted, &single_in, &mut single_out);
            adapt_from_f32(
                &single_out[..counts.second()],
                &mut adapted_out[..counts.second()],
            );
            adapted_off = (adapted_off + counts.first()) % len;
            std::hint::black_box((counts, &adapted_out[..counts.second()]));
        });
    });
    group.bench_function("glide/native", |b| {
        b.iter_batched_ref(
            || build_typed_glide::<Sample<S>>(pools.clone(), 1.25),
            |ramp| {
                apply_glide_frames(ramp, consts::ADAPT_RAMP_FRAMES, 0.8);
                let counts = process_ramp_block(ramp, input, &mut native_out);
                std::hint::black_box((counts, &native_out[..counts.1]));
            },
            BatchSize::PerIteration,
        );
    });
    group.bench_function("glide/via_f32", |b| {
        b.iter_batched_ref(
            || build_typed_glide::<f32>(pools.clone(), 1.25),
            |ramp| {
                apply_glide_frames(ramp, consts::ADAPT_RAMP_FRAMES, 0.8);
                let counts = process_ramp_via_f32(
                    ramp,
                    input,
                    &mut single_in,
                    &mut single_out,
                    &mut adapted_out,
                );
                std::hint::black_box((counts, &adapted_out[..counts.1]));
            },
            BatchSize::PerIteration,
        );
    });
}

fn bench_glide_adaptation_drain<M, S>(
    group: &mut criterion::BenchmarkGroup<'_, M>,
    pools: &PoolRegion<TypedBenchPools>,
    input: &[Sample<S>],
) where
    M: Measurement,
    S: SampleRepr,
    Sample<S>: GlideSample + ConvertFrom<Sample<f32>, RoundNearest>,
    Sample<f32>: ConvertFrom<Sample<S>, RoundNearest>,
    TypedBenchPools: HasPool<<Sample<S> as GlideSample>::Pool>
        + HasPool<<Sample<S> as GlideSample>::Positions>
        + HasPool<<Sample<S> as GlideSample>::Output>,
{
    group.bench_function("drain/native", |b| {
        b.iter_batched_ref(
            || GlideNativeState::prepared(pools.clone(), input, true, consts::IRREGULAR),
            GlideNativeState::drain,
            BatchSize::PerIteration,
        );
    });
    group.bench_function("drain/via_f32", |b| {
        b.iter_batched_ref(
            || GlideAdaptedState::prepared(pools.clone(), input, true, consts::IRREGULAR),
            GlideAdaptedState::drain,
            BatchSize::PerIteration,
        );
    });
}

fn bench_rubato_adaptation(c: &mut Criterion, input: &[f64]) {
    let pools = typed_pools();
    let mut native = build_rubato_high::<f64>(pools.clone());
    let mut adapted = build_rubato_high::<f32>(pools.clone());
    let frames = native.input_frames_next();
    let out_max = native.output_frames_max().max(adapted.output_frames_max());
    let block = &input[..frames];
    let mut native_out = vec![0.0_f64; out_max];
    let mut adapted_out = vec![0.0_f64; out_max];
    let mut single_in = vec![0.0_f32; frames];
    let mut single_out = vec![0.0_f32; out_max];

    let native_counts = process_mono(&mut native, block, &mut native_out);
    adapt_f64_to_f32(block, &mut single_in);
    let adapted_counts = process_mono(&mut adapted, &single_in, &mut single_out);
    adapt_f32_to_f64(
        &single_out[..adapted_counts.second()],
        &mut adapted_out[..adapted_counts.second()],
    );
    assert_eq!(native_counts, adapted_counts);
    for (&a, &b) in native_out[..native_counts.second()]
        .iter()
        .zip(&adapted_out[..adapted_counts.second()])
    {
        assert!((a - b).abs() < 1.0e-5);
    }

    let mut group = c.benchmark_group("resampler_adaptation/rubato_high_blackman_harris2/f64");
    group.bench_function("startup/native", |b| {
        b.iter(|| build_rubato_high::<f64>(pools.clone()));
    });
    group.bench_function("startup/via_f32", |b| {
        b.iter(|| {
            (
                build_rubato_high::<f32>(pools.clone()),
                vec![0.0_f32; frames],
                vec![0.0_f32; out_max],
            )
        });
    });
    group.bench_function("steady/native", |b| {
        b.iter(|| {
            let counts = process_mono(&mut native, std::hint::black_box(block), &mut native_out);
            std::hint::black_box((counts, &native_out[..counts.second()]));
        });
    });
    group.bench_function("steady/via_f32", |b| {
        b.iter(|| {
            adapt_f64_to_f32(block, &mut single_in);
            let counts = process_mono(&mut adapted, &single_in, &mut single_out);
            adapt_f32_to_f64(
                &single_out[..counts.second()],
                &mut adapted_out[..counts.second()],
            );
            std::hint::black_box((counts, &adapted_out[..counts.second()]));
        });
    });
    group.bench_function("drain/native", |b| {
        b.iter_batched_ref(
            || {
                let mut stream = build_rubato_high::<f64>(pools.clone());
                let mut scratch = vec![0.0_f64; out_max];
                flush_mono(&mut stream, block, &mut scratch);
                (stream, scratch)
            },
            |(stream, scratch)| {
                let drained = drain_tail(stream, scratch);
                assert!(drained > 0, "missing Rubato f64 tail");
                std::hint::black_box(drained)
            },
            BatchSize::PerIteration,
        );
    });
    group.bench_function("drain/via_f32", |b| {
        b.iter_batched_ref(
            || {
                let mut stream = build_rubato_high::<f32>(pools.clone());
                let mut f32_in = vec![0.0_f32; block.len()];
                let mut f32_out = vec![0.0_f32; out_max];
                let f64_out = vec![0.0_f64; out_max];
                adapt_f64_to_f32(block, &mut f32_in);
                flush_mono(&mut stream, &f32_in, &mut f32_out);
                (stream, f32_out, f64_out)
            },
            |(stream, f32_out, f64_out)| {
                let drained = drain_tail_via_f32(stream, f32_out, f64_out);
                assert!(drained > 0, "missing Rubato adapted tail");
                std::hint::black_box(drained)
            },
            BatchSize::PerIteration,
        );
    });
    group.finish();
}

fn read_rubato_sinc_batch<T, I>(interp: &I, wave: &[T], positions: &[f64], dst: &mut [T])
where
    T: rubato::Sample,
    I: SincInterpolator<T>,
{
    let half = (interp.nbr_points() / 2).to_f64().expect("half taps");
    let phases = interp.nbr_sincs();
    let phases_f64 = phases.to_f64().expect("phases");
    let phases_isize = isize::try_from(phases).expect("phases isize");
    let shift = half - 1.0 + 1.0 / phases_f64;
    for (out, &pos) in dst.iter_mut().zip(std::hint::black_box(positions)) {
        let t = pos - shift;
        let mut nearest = [(0_isize, 0_isize); 4];
        get_nearest_times_4(t, phases_isize, &mut nearest);
        let mut points = [T::coerce_from(0.0); 4];
        for (point, (index, subindex)) in points.iter_mut().zip(nearest) {
            let idx = usize::try_from(index).expect("non-negative sinc index");
            let sub = usize::try_from(subindex).expect("non-negative sinc subindex");
            *point = interp.get_sinc_interpolated(wave, idx, sub);
        }
        let frac = T::coerce_from((t * phases_f64).fract());
        *out = interp_cubic(frac, &points);
    }
}

fn bench_rubato_sinc_reads_typed<T>(c: &mut Criterion, name: &str)
where
    T: rubato::Sample + AvxSample + SseSample + NeonSample + ToPrimitive + Copy,
{
    const FRAMES: usize = 524_288;
    const READS: usize = 8_192;
    const TAPS: usize = 128;
    const PHASES: usize = 256;
    const CUTOFF: f32 = 0.95;

    let pad = TAPS;
    let mut wave = vec![T::coerce_from(0.0); FRAMES + 2 * pad];
    for (idx, slot) in wave[pad..pad + FRAMES].iter_mut().enumerate() {
        let angle = std::f64::consts::TAU * 997.0 * idx.to_f64().expect("frame") / 48_000.0;
        *slot = T::coerce_from(angle.sin() * 0.5);
    }
    let scalar =
        ScalarInterpolator::<T>::new(TAPS, PHASES, CUTOFF, WindowFunction::BlackmanHarris2);
    let auto = make_interpolator::<T>(
        TAPS,
        1.0,
        Some(CUTOFF),
        PHASES,
        WindowFunction::BlackmanHarris2,
    );
    let pad_f64 = pad.to_f64().expect("pad");
    let span_f64 = (FRAMES - 4).to_f64().expect("span");
    let sequential: Vec<f64> = (0..READS)
        .map(|i| pad_f64 + (i.to_f64().expect("read") * 1.013) % span_f64)
        .collect();
    let scattered: Vec<f64> = (0..READS)
        .map(|i| {
            let frame = (i * 104_729) % (FRAMES - 4);
            let frac = (i * 13 % 1024).to_f64().expect("frac") / 1024.0;
            pad_f64 + frame.to_f64().expect("frame") + frac
        })
        .collect();

    let mut group = c.benchmark_group(format!("resampler_reads/rubato_sinc_128/{name}"));
    group.throughput(Throughput::Elements(READS.to_u64().expect("read count")));
    for (case, positions) in [("sequential", &sequential), ("scattered", &scattered)] {
        let mut control = vec![T::coerce_from(0.0); READS];
        let mut candidate = vec![T::coerce_from(0.0); READS];
        read_rubato_sinc_batch(&scalar, &wave, positions, &mut control);
        read_rubato_sinc_batch(&auto, &wave, positions, &mut candidate);
        for (&a, &b) in control.iter().zip(&candidate) {
            let diff = (a.to_f64().expect("scalar") - b.to_f64().expect("auto")).abs();
            assert!(diff < 1.0e-5, "rubato sinc parity drift {diff}");
        }
        group.bench_function(format!("{case}/scalar"), |b| {
            b.iter(|| {
                read_rubato_sinc_batch(&scalar, &wave, positions, &mut control);
                std::hint::black_box(&control);
            });
        });
        group.bench_function(format!("{case}/auto"), |b| {
            b.iter(|| {
                read_rubato_sinc_batch(&auto, &wave, positions, &mut candidate);
                std::hint::black_box(&candidate);
            });
        });
    }
    group.finish();
}

struct GlideNativeState<S: SampleRepr>
where
    Sample<S>: GlideSample,
{
    resampler: GlideResampler<Sample<S>>,
    input: Vec<Sample<S>>,
    output: Vec<Sample<S>>,
}

impl<S: SampleRepr> GlideNativeState<S>
where
    Sample<S>: GlideSample,
    TypedBenchPools: HasPool<<Sample<S> as GlideSample>::Pool>
        + HasPool<<Sample<S> as GlideSample>::Positions>
        + HasPool<<Sample<S> as GlideSample>::Output>,
{
    fn startup(pools: PoolRegion<TypedBenchPools>) -> Self {
        Self {
            resampler: build_typed_glide::<Sample<S>>(pools, 1.25),
            input: Vec::new(),
            output: Vec::new(),
        }
    }

    fn prepared(
        pools: PoolRegion<TypedBenchPools>,
        full: &[Sample<S>],
        warm: bool,
        frames: usize,
    ) -> Self {
        let mut resampler = build_typed_glide::<Sample<S>>(pools, 1.25);
        let out_cap = resampler.output_frames_max().max(consts::TYPED_BLOCK * 2);
        let mut output = vec![full[0]; out_cap];
        let mut ring = Vec::with_capacity(full.len() * 2);
        ring.extend_from_slice(full);
        ring.extend_from_slice(full);
        let start = if warm {
            process_mono(&mut resampler, full, &mut output).first()
        } else {
            0
        };
        Self {
            resampler,
            input: ring[start..start + frames].to_vec(),
            output,
        }
    }

    fn steady(&mut self) {
        let counts = process_mono(&mut self.resampler, &self.input, &mut self.output);
        std::hint::black_box((counts, &self.output[..counts.second()]));
    }

    fn ramp(&mut self) {
        apply_glide_frames(&mut self.resampler, consts::ADAPT_RAMP_FRAMES, 0.8);
        let counts = process_ramp_block(&mut self.resampler, &self.input, &mut self.output);
        std::hint::black_box((counts, &self.output[..counts.1]));
    }

    fn drain(&mut self) {
        let flushed = flush_mono(&mut self.resampler, &self.input, &mut self.output);
        let drained = drain_mono(&mut self.resampler, &mut self.output);
        std::hint::black_box((flushed, drained, &self.output[..flushed.second()]));
    }
}

struct GlideAdaptedState<S: SampleRepr> {
    resampler: GlideResampler<f32>,
    input: Vec<Sample<S>>,
    single_in: Vec<f32>,
    single_out: Vec<f32>,
    output: Vec<Sample<S>>,
}

impl<S: SampleRepr> GlideAdaptedState<S>
where
    Sample<S>: ConvertFrom<Sample<f32>, RoundNearest>,
    Sample<f32>: ConvertFrom<Sample<S>, RoundNearest>,
{
    fn startup(pools: PoolRegion<TypedBenchPools>) -> Self {
        let resampler = build_typed_glide::<f32>(pools, 1.25);
        let out_max = resampler.output_frames_max();
        Self {
            resampler,
            input: Vec::new(),
            single_in: vec![0.0_f32; consts::TYPED_BLOCK],
            single_out: vec![0.0_f32; out_max],
            output: Vec::new(),
        }
    }

    fn prepared(
        pools: PoolRegion<TypedBenchPools>,
        full: &[Sample<S>],
        warm: bool,
        frames: usize,
    ) -> Self {
        let mut resampler = build_typed_glide::<f32>(pools, 1.25);
        let out_max = resampler.output_frames_max().max(consts::TYPED_BLOCK * 2);
        let mut single_in = vec![0.0_f32; consts::TYPED_BLOCK];
        let mut single_out = vec![0.0_f32; out_max];
        let mut ring = Vec::with_capacity(full.len() * 2);
        ring.extend_from_slice(full);
        ring.extend_from_slice(full);
        let start = if warm {
            adapt_to_f32(full, &mut single_in);
            process_mono(&mut resampler, &single_in, &mut single_out).first()
        } else {
            0
        };
        Self {
            resampler,
            input: ring[start..start + frames].to_vec(),
            single_in: vec![0.0_f32; frames],
            single_out,
            output: vec![full[0]; out_max],
        }
    }

    fn steady(&mut self) {
        adapt_to_f32(&self.input, &mut self.single_in);
        let counts = process_mono(&mut self.resampler, &self.single_in, &mut self.single_out);
        adapt_from_f32(
            &self.single_out[..counts.second()],
            &mut self.output[..counts.second()],
        );
        std::hint::black_box((counts, &self.output[..counts.second()]));
    }

    fn ramp(&mut self) {
        apply_glide_frames(&mut self.resampler, consts::ADAPT_RAMP_FRAMES, 0.8);
        let counts = process_ramp_via_f32(
            &mut self.resampler,
            &self.input,
            &mut self.single_in,
            &mut self.single_out,
            &mut self.output,
        );
        std::hint::black_box((counts, &self.output[..counts.1]));
    }

    fn drain(&mut self) {
        adapt_to_f32(&self.input, &mut self.single_in);
        let flushed = flush_mono(&mut self.resampler, &self.single_in, &mut self.single_out);
        adapt_from_f32(
            &self.single_out[..flushed.second()],
            &mut self.output[..flushed.second()],
        );
        let drained = drain_mono(&mut self.resampler, &mut self.single_out);
        std::hint::black_box((flushed, drained, &self.output[..flushed.second()]));
    }
}

enum TypedGlideWorkload {
    I64Native(GlideNativeState<i64>),
    I64ViaF32(GlideAdaptedState<i64>),
    F64Native(GlideNativeState<f64>),
    F64ViaF32(GlideAdaptedState<f64>),
}

fn typed_wave_f64(frames: usize) -> Vec<Sample<f64>> {
    let period = consts::TYPED_BLOCK.to_f64().expect("block");
    (0..frames)
        .map(|i| {
            let phase = std::f64::consts::TAU * 16.0 * i.to_f64().expect("frame") / period;
            Sample::<f64>::new(phase.sin() * 0.5).expect("wave")
        })
        .collect()
}

fn typed_wave_i64(frames: usize) -> Vec<Sample<i64>> {
    typed_wave_f64(frames)
        .into_iter()
        .map(|x| x.try_convert(RoundNearest).expect("i64 wave"))
        .collect()
}

fn build_typed_glide_workload(
    case: usize,
    pools: PoolRegion<TypedBenchPools>,
    warm: bool,
    tail_only: bool,
) -> TypedGlideWorkload {
    let frames = if tail_only {
        consts::IRREGULAR
    } else {
        consts::TYPED_BLOCK
    };
    match case {
        0 => TypedGlideWorkload::I64Native(GlideNativeState::prepared(
            pools,
            &typed_wave_i64(consts::TYPED_BLOCK),
            warm,
            frames,
        )),
        1 => TypedGlideWorkload::I64ViaF32(GlideAdaptedState::prepared(
            pools,
            &typed_wave_i64(consts::TYPED_BLOCK),
            warm,
            frames,
        )),
        2 => TypedGlideWorkload::F64Native(GlideNativeState::prepared(
            pools,
            &typed_wave_f64(consts::TYPED_BLOCK),
            warm,
            frames,
        )),
        _ => TypedGlideWorkload::F64ViaF32(GlideAdaptedState::prepared(
            pools,
            &typed_wave_f64(consts::TYPED_BLOCK),
            warm,
            frames,
        )),
    }
}

fn run_typed_glide_steady(mut workload: TypedGlideWorkload) -> TypedGlideWorkload {
    match &mut workload {
        TypedGlideWorkload::I64Native(state) => state.steady(),
        TypedGlideWorkload::I64ViaF32(state) => state.steady(),
        TypedGlideWorkload::F64Native(state) => state.steady(),
        TypedGlideWorkload::F64ViaF32(state) => state.steady(),
    }
    workload
}

fn run_typed_glide_ramp(mut workload: TypedGlideWorkload) -> TypedGlideWorkload {
    match &mut workload {
        TypedGlideWorkload::I64Native(state) => state.ramp(),
        TypedGlideWorkload::I64ViaF32(state) => state.ramp(),
        TypedGlideWorkload::F64Native(state) => state.ramp(),
        TypedGlideWorkload::F64ViaF32(state) => state.ramp(),
    }
    workload
}

fn run_typed_glide_drain(mut workload: TypedGlideWorkload) -> TypedGlideWorkload {
    match &mut workload {
        TypedGlideWorkload::I64Native(state) => state.drain(),
        TypedGlideWorkload::I64ViaF32(state) => state.drain(),
        TypedGlideWorkload::F64Native(state) => state.drain(),
        TypedGlideWorkload::F64ViaF32(state) => state.drain(),
    }
    workload
}

struct TypedStartupSetup {
    case: usize,
    pools: PoolRegion<TypedBenchPools>,
}

fn typed_glide_startup_prepare(case: usize) -> TypedStartupSetup {
    TypedStartupSetup {
        case,
        pools: typed_pools(),
    }
}

fn typed_glide_steady_prepare(case: usize) -> TypedGlideWorkload {
    build_typed_glide_workload(case, typed_pools(), true, false)
}

fn typed_glide_ramp_prepare(case: usize) -> TypedGlideWorkload {
    build_typed_glide_workload(case, typed_pools(), false, false)
}

fn typed_glide_drain_prepare(case: usize) -> TypedGlideWorkload {
    build_typed_glide_workload(case, typed_pools(), true, true)
}

#[metabench::benchmark(TYPED_GLIDE_STARTUP, "resampler_adaptation/glide_quadratic_rbj", "startup", gungraun_setup = typed_glide_startup_prepare)]
#[bench::i64_native(0_usize)]
#[bench::i64_via_f32(1_usize)]
#[bench::f64_native(2_usize)]
#[bench::f64_via_f32(3_usize)]
fn native_typed_glide_startup(setup: TypedStartupSetup) -> TypedGlideWorkload {
    match setup.case {
        0 => TypedGlideWorkload::I64Native(GlideNativeState::startup(setup.pools)),
        1 => TypedGlideWorkload::I64ViaF32(GlideAdaptedState::startup(setup.pools)),
        2 => TypedGlideWorkload::F64Native(GlideNativeState::startup(setup.pools)),
        _ => TypedGlideWorkload::F64ViaF32(GlideAdaptedState::startup(setup.pools)),
    }
}

#[metabench::benchmark(TYPED_GLIDE_STEADY, "resampler_adaptation/glide_quadratic_rbj", "steady", gungraun_setup = typed_glide_steady_prepare)]
#[bench::i64_native(0_usize)]
#[bench::i64_via_f32(1_usize)]
#[bench::f64_native(2_usize)]
#[bench::f64_via_f32(3_usize)]
fn native_typed_glide_steady(workload: TypedGlideWorkload) -> TypedGlideWorkload {
    run_typed_glide_steady(workload)
}

#[metabench::benchmark(TYPED_GLIDE_RAMP, "resampler_adaptation/glide_quadratic_rbj", "glide", gungraun_setup = typed_glide_ramp_prepare)]
#[bench::i64_native(0_usize)]
#[bench::i64_via_f32(1_usize)]
#[bench::f64_native(2_usize)]
#[bench::f64_via_f32(3_usize)]
fn native_typed_glide_ramp(workload: TypedGlideWorkload) -> TypedGlideWorkload {
    run_typed_glide_ramp(workload)
}

#[metabench::benchmark(TYPED_GLIDE_DRAIN, "resampler_adaptation/glide_quadratic_rbj", "drain", gungraun_setup = typed_glide_drain_prepare)]
#[bench::i64_native(0_usize)]
#[bench::i64_via_f32(1_usize)]
#[bench::f64_native(2_usize)]
#[bench::f64_via_f32(3_usize)]
fn native_typed_glide_drain(workload: TypedGlideWorkload) -> TypedGlideWorkload {
    run_typed_glide_drain(workload)
}

enum TypedRubatoWorkload {
    F64Native {
        resampler: RubatoResampler<f64>,
        input: Vec<f64>,
        output: Vec<f64>,
    },
    F64ViaF32 {
        resampler: RubatoResampler<f32>,
        input: Vec<f64>,
        single_in: Vec<f32>,
        single_out: Vec<f32>,
        output: Vec<f64>,
    },
}

fn build_typed_rubato_workload(
    case: usize,
    pools: PoolRegion<TypedBenchPools>,
    prime_drain: bool,
) -> TypedRubatoWorkload {
    let input: Vec<f64> = typed_wave_f64(consts::TYPED_BLOCK)
        .into_iter()
        .map(Sample::get)
        .collect();
    if case == 0 {
        let mut resampler = build_rubato_high::<f64>(pools);
        let frames = resampler.input_frames_next();
        let mut output = vec![0.0_f64; resampler.output_frames_max()];
        if prime_drain {
            flush_mono(&mut resampler, &input[..frames], &mut output);
        } else {
            process_mono(&mut resampler, &input[..frames], &mut output);
        }
        TypedRubatoWorkload::F64Native {
            resampler,
            input: input[..frames].to_vec(),
            output,
        }
    } else {
        let mut resampler = build_rubato_high::<f32>(pools);
        let frames = resampler.input_frames_next();
        let out_max = resampler.output_frames_max();
        let mut single_in = vec![0.0_f32; frames];
        let mut single_out = vec![0.0_f32; out_max];
        adapt_f64_to_f32(&input[..frames], &mut single_in);
        if prime_drain {
            flush_mono(&mut resampler, &single_in, &mut single_out);
        } else {
            process_mono(&mut resampler, &single_in, &mut single_out);
        }
        TypedRubatoWorkload::F64ViaF32 {
            resampler,
            input: input[..frames].to_vec(),
            single_in,
            single_out,
            output: vec![0.0_f64; out_max],
        }
    }
}

fn typed_rubato_startup_prepare(case: usize) -> TypedStartupSetup {
    TypedStartupSetup {
        case,
        pools: typed_pools(),
    }
}

fn typed_rubato_steady_prepare(case: usize) -> TypedRubatoWorkload {
    build_typed_rubato_workload(case, typed_pools(), false)
}

fn typed_rubato_drain_prepare(case: usize) -> TypedRubatoWorkload {
    build_typed_rubato_workload(case, typed_pools(), true)
}

#[metabench::benchmark(TYPED_RUBATO_STARTUP, "resampler_adaptation/rubato_high_blackman_harris2", "startup", gungraun_setup = typed_rubato_startup_prepare)]
#[bench::f64_native(0_usize)]
#[bench::f64_via_f32(1_usize)]
fn native_typed_rubato_startup(setup: TypedStartupSetup) -> TypedRubatoWorkload {
    if setup.case == 0 {
        TypedRubatoWorkload::F64Native {
            resampler: build_rubato_high::<f64>(setup.pools),
            input: Vec::new(),
            output: Vec::new(),
        }
    } else {
        let resampler = build_rubato_high::<f32>(setup.pools);
        let frames = resampler.input_frames_next();
        let out_max = resampler.output_frames_max();
        TypedRubatoWorkload::F64ViaF32 {
            resampler,
            input: Vec::new(),
            single_in: vec![0.0_f32; frames],
            single_out: vec![0.0_f32; out_max],
            output: Vec::new(),
        }
    }
}

#[metabench::benchmark(TYPED_RUBATO_STEADY, "resampler_adaptation/rubato_high_blackman_harris2", "steady", gungraun_setup = typed_rubato_steady_prepare)]
#[bench::f64_native(0_usize)]
#[bench::f64_via_f32(1_usize)]
fn native_typed_rubato_steady(mut workload: TypedRubatoWorkload) -> TypedRubatoWorkload {
    match &mut workload {
        TypedRubatoWorkload::F64Native {
            resampler,
            input,
            output,
        } => {
            let counts = process_mono(resampler, input, output);
            std::hint::black_box((counts, &output[..counts.second()]));
        }
        TypedRubatoWorkload::F64ViaF32 {
            resampler,
            input,
            single_in,
            single_out,
            output,
        } => {
            adapt_f64_to_f32(input, single_in);
            let counts = process_mono(resampler, single_in, single_out);
            adapt_f32_to_f64(
                &single_out[..counts.second()],
                &mut output[..counts.second()],
            );
            std::hint::black_box((counts, &output[..counts.second()]));
        }
    }
    workload
}

#[metabench::benchmark(TYPED_RUBATO_DRAIN, "resampler_adaptation/rubato_high_blackman_harris2", "drain", gungraun_setup = typed_rubato_drain_prepare)]
#[bench::f64_native(0_usize)]
#[bench::f64_via_f32(1_usize)]
fn native_typed_rubato_drain(mut workload: TypedRubatoWorkload) -> TypedRubatoWorkload {
    match &mut workload {
        TypedRubatoWorkload::F64Native {
            resampler, output, ..
        } => {
            let drained = drain_tail(resampler, output);
            assert!(drained > 0, "missing Rubato f64 tail");
            std::hint::black_box(drained);
        }
        TypedRubatoWorkload::F64ViaF32 {
            resampler,
            single_out,
            output,
            ..
        } => {
            let drained = drain_tail_via_f32(resampler, single_out, output);
            assert!(drained > 0, "missing Rubato adapted tail");
            std::hint::black_box(drained);
        }
    }
    workload
}

fn bench_glide_reads(c: &mut Criterion) {
    const FRAMES: usize = 524_288;
    const READS: usize = 8_192;
    let single = input_buffers(1, FRAMES).remove(0);
    let double: Vec<_> = single.iter().map(|&x| f64::from(x)).collect();
    let mut group = c.benchmark_group("resampler_reads/glide_quadratic");
    group.throughput(Throughput::Elements(READS.to_u64().expect("read count")));
    for (case, step) in [("sequential", 1), ("scattered", 104_729)] {
        let mut raw = vec![[0.0_f32; 2]; READS];
        let mut typed = vec![[(0_usize, 0.0_f64)]; READS];
        for (i, (a, b)) in raw.iter_mut().zip(&mut typed).enumerate() {
            let frame = 1 + (i * step + i * 13 / 1024) % (FRAMES - 3);
            let phase = (i * 13 % 1024).to_f64().expect("phase") / 1024.0;
            f32::position(a, frame, phase);
            Sample::<f64>::position(b, frame, phase);
        }
        let method = Interpolation::Quadratic;
        let mut control = vec![0.0_f32; READS];
        let mut candidate = vec![Sample::<f64>::silence().expect("silence"); READS];
        let portable = |dst: &mut [f32]| {
            for (out, pos) in dst.iter_mut().zip(std::hint::black_box(&raw)) {
                *out = f32::render(method, &single, pos).expect("raw read");
            }
        };
        let wide = |dst: &mut [Sample<f64>]| {
            for (out, pos) in dst.iter_mut().zip(std::hint::black_box(&typed)) {
                *out = Sample::<f64>::render(method, &double, pos).expect("typed read");
            }
        };
        portable(&mut control);
        wide(&mut candidate);
        for (&a, &b) in control.iter().zip(&candidate) {
            assert!((f64::from(a) - b.get()).abs() < 1.0e-6);
        }
        group.bench_function(format!("{case}/f32"), |b| {
            b.iter(|| {
                portable(&mut control);
                std::hint::black_box(&control);
            });
        });
        group.bench_function(format!("{case}/typed_f64"), |b| {
            b.iter(|| {
                wide(&mut candidate);
                std::hint::black_box(&candidate);
            });
        });
    }
    group.finish();
}

fn bench_tap_reads(c: &mut Criterion) {
    let mut weights = [0.0; 33];
    sinc_hann_weights(-16.25, 0.8, 17.0, &mut weights);
    let samples = input_buffers(1, 8192).remove(0);
    let mut group = c.benchmark_group("resampler_reads/stereo");
    for (case, stride) in [("sequential", 2), ("scattered", 246)] {
        let offsets: [usize; 33] = std::array::from_fn(|i| i * stride);
        let mut totals = [0.0; 2];
        let mut control = [0.0; 2];
        weighted_frames(&samples, &offsets, &weights, 2, &mut control).expect("resolved taps");
        weighted_run(&samples, &weights, stride, 2, &mut totals).expect("regular taps");
        assert_eq!(totals, control);
        group.bench_function(format!("{case}/offsets"), |b| {
            b.iter(|| {
                weighted_frames(
                    &samples,
                    std::hint::black_box(&offsets),
                    &weights,
                    2,
                    &mut totals,
                )
                .expect("offsets");
                std::hint::black_box(totals)
            });
        });
        group.bench_function(format!("{case}/run"), |b| {
            b.iter(|| {
                weighted_run(&samples, &weights, stride, 2, &mut totals).expect("run");
                std::hint::black_box(totals)
            });
        });
    }
    group.finish();
}

fn bench_rubato_high<T>(c: &mut Criterion, name: &str, fill: T, zero: T)
where
    T: RubatoSample + Copy,
    TypedBenchPools: HasPool<T::Pool>,
{
    const TYPED_RATIOS: &[(u32, u32)] = &[
        (32_000, 48_000),
        (48_000, 32_000),
        (96_000, 48_000),
        (44_100, 48_000),
        (48_000, 44_100),
        (44_100, 22_050),
        (48_000, 48_000),
    ];

    let pools = typed_pools();
    let mut group = c.benchmark_group(format!(
        "resampler_native/rubato_high_blackman_harris2/{name}"
    ));
    for &(source_rate, target_rate) in TYPED_RATIOS {
        let mode = ResamplerMode::FixedRatio {
            source_sample_rate: non_zero_u32(source_rate),
            target_sample_rate: non_zero_u32(target_rate),
        };
        let config = typed_config(RubatoBackend::new().for_sample::<T>(), mode, pools.clone());
        let build =
            || create_resampler(&config).unwrap_or_else(|err| panic!("typed Rubato: {err}"));
        let mut resampler = build();
        let frames = resampler.input_frames_next();

        let input = vec![fill; frames];
        let irregular = vec![fill; consts::IRREGULAR];
        let mut output = vec![zero; resampler.output_frames_max()];
        process_mono(&mut resampler, &input, &mut output);
        let tag = format!("r{source_rate}_{target_rate}");
        group.bench_function(format!("startup/{tag}"), |b| b.iter(&build));
        group.bench_function(format!("steady/{tag}"), |b| {
            b.iter(|| process_mono(&mut resampler, &input, &mut output));
        });
        let mut partial_out = vec![zero; resampler.output_frames_max()];
        group.bench_function(format!("irregular/{tag}"), |b| {
            b.iter_batched_ref(
                &build,
                |partial| flush_mono(partial, &irregular, &mut partial_out),
                BatchSize::PerIteration,
            );
        });
        group.bench_function(format!("tail/{tag}"), |b| {
            b.iter_batched_ref(
                || {
                    let mut prepared = build();
                    let mut scratch = vec![zero; prepared.output_frames_max()];
                    flush_mono(&mut prepared, &input, &mut scratch);
                    (prepared, scratch)
                },
                |(prepared, scratch)| {
                    let frames = drain_tail(prepared, scratch);
                    assert!(frames > 0, "missing Rubato tail");
                    frames
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn bench_rubato_partitions(c: &mut Criterion) {
    let pools = pools();
    let input = input_buffers(1, 4 * consts::TYPED_BLOCK + consts::IRREGULAR).remove(0);
    let build = || {
        let config = MonoStreamConfig::builder()
            .backend(RubatoBackend::new())
            .source_sample_rate(non_zero_u32(48_000))
            .target_sample_rate(non_zero_u32(44_100))
            .quality(ResamplerQuality::High)
            .options(
                ResamplerOptions::builder()
                    .chunk_size(consts::TYPED_BLOCK)
                    .build(),
            )
            .pools(pools.clone())
            .build();
        MonoStream::new(config).expect("High mono stream")
    };
    let render = |mut stream: MonoStream<RubatoBackend>, sizes: &[usize], dst: &mut Vec<f32>| {
        let mut rest = input.as_slice();
        for &size in sizes.iter().cycle() {
            if rest.is_empty() {
                break;
            }
            let (block, next) = rest.split_at(size.min(rest.len()));
            stream
                .push(block.iter().copied(), |samples| {
                    dst.extend_from_slice(samples);
                })
                .expect("push");
            rest = next;
        }
        stream
            .finish(|samples| dst.extend_from_slice(samples))
            .expect("finish");
    };
    let mut group = c.benchmark_group("resampler_native/rubato_high_mono/r48000_44100");
    let mut reference = Vec::new();
    render(build(), &[consts::TYPED_BLOCK], &mut reference);
    assert_eq!(reference.len(), (input.len() * 147 + 80) / 160);
    for (case, sizes) in [
        ("regular", &[consts::TYPED_BLOCK][..]),
        ("irregular", &[13, 509, 71, 997][..]),
    ] {
        let mut output = Vec::with_capacity(input.len());
        render(build(), sizes, &mut output);
        assert_eq!(output, reference);
        group.bench_function(case, |b| {
            b.iter_batched(
                &build,
                |stream| {
                    output.clear();
                    render(stream, sizes, &mut output);
                    std::hint::black_box(&output);
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

fn native_precision_controls(c: &mut Criterion) {
    let integer = Sample::<i64>::new((1_i64 << 61) + 1)
        .unwrap_or_else(|err| panic!("integer fixture: {err}"));
    let double = Sample::<f64>::new(0.25 + 2.0_f64.powi(-40))
        .unwrap_or_else(|err| panic!("double fixture: {err}"));
    let single = Sample::<f32>::new(0.25).expect("single");
    bench_adaptation::<i64, f32>(c, "i64_to_f32", integer);
    bench_adaptation::<f64, f32>(c, "f64_to_f32", double);
    bench_adaptation::<f32, f64>(c, "f32_to_f64", single);
    bench_adaptation::<f32, i64>(c, "f32_to_i64", single);
    let wave = typed_wave_f64(consts::TYPED_BLOCK);
    let raw_wave: Vec<f64> = wave.iter().copied().map(Sample::get).collect();
    let pcm16: Vec<Sample<i16>> = wave
        .iter()
        .map(|&x| x.try_convert(RoundNearest).expect("i16 code"))
        .collect();
    let codes: Vec<Sample<i64>> = wave
        .iter()
        .map(|&x| x.try_convert(RoundNearest).expect("code"))
        .collect();
    bench_glide_adaptation(c, "i16", &pcm16, 1.0e-4);
    bench_glide_adaptation(c, "f64", &wave, 1.0e-5);
    bench_glide_adaptation(c, "i64", &codes, 1.0e-5);
    bench_rubato_adaptation(c, &raw_wave);
    bench_glide_reads(c);
    bench_rubato_sinc_reads_typed::<f32>(c, "f32");
    bench_rubato_sinc_reads_typed::<f64>(c, "f64");
    bench_tap_reads(c);
    bench_rubato_partitions(c);
    bench_glide_paths(c, "f32", 0.25_f32);
    bench_glide_paths(c, "i16", pcm16[0]);
    bench_glide_paths(c, "i64", integer);
    bench_glide_paths(c, "f64", double);
    bench_rubato_high(c, "f32", 0.25_f32, 0.0_f32);
    bench_rubato_high(c, "f64", double.get(), 0.0_f64);
}
