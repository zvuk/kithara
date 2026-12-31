use std::num::{NonZeroU32, NonZeroUsize};

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, measurement::Measurement};
use kithara_bufpool::{HasPool, OverallBudget, Pool, PoolConfig, PoolRegion, PoolSlot, VecKey};
use kithara_dsp::interp::{Interpolation, sinc_hann_weights, weighted_frames, weighted_run};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use kithara_resampler::apple::AppleAudioConverterBackend;
#[cfg(feature = "resample-rubato")]
use kithara_resampler::rubato::{RubatoAlgorithm, RubatoBackend, RubatoConfig, RubatoSample};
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
        GLIDE_RAMP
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
        GLIDE_RAMP
    ],
    allocator = std::alloc::System,
);

mod consts {
    pub(super) const TYPED_BLOCK: usize = 1_024;
    pub(super) const IRREGULAR: usize = 13;
}

#[derive(Pool)]
struct TypedBenchPools {
    samples: PoolSlot<f32>,
    integer: PoolSlot<VecKey<i128, 8>>,
    positions: PoolSlot<VecKey<(usize, f64), 8>>,
    double: PoolSlot<VecKey<f64, 8>>,
    integer_output: PoolSlot<VecKey<Sample<i64>, 8>>,
    double_output: PoolSlot<VecKey<Sample<f64>, 8>>,
}

fn typed_pools() -> PoolRegion<TypedBenchPools> {
    let pool = PoolConfig::builder().max_buffers(64).build();
    TypedBenchPools::builder(OverallBudget(16 * 1024 * 1024))
        .samples(pool)
        .integer(pool)
        .double(pool)
        .positions(pool)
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

fn apply_glide<T: GlideSample>(resampler: &mut GlideResampler<T>, target: f64) {
    resampler
        .control_mut()
        .expect("glide control")
        .glide_ratio(RatioGlide::new(non_zero_u32(1_024), target))
        .unwrap_or_else(|err| panic!("glide: {err}"));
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

fn bench_glide_adaptation<S: SampleRepr>(c: &mut Criterion, name: &str, input: &[Sample<S>])
where
    Sample<S>: GlideSample + ConvertFrom<Sample<f32>, RoundNearest>,
    Sample<f32>: ConvertFrom<Sample<S>, RoundNearest>,
    TypedBenchPools: HasPool<<Sample<S> as GlideSample>::Pool>
        + HasPool<<Sample<S> as GlideSample>::Positions>
        + HasPool<<Sample<S> as GlideSample>::Output>,
{
    let pools = typed_pools();
    let mut native = build_typed_glide::<Sample<S>>(pools.clone(), 1.25);
    let mut adapted = build_typed_glide::<f32>(pools, 1.25);
    let mut single_in = vec![0.0_f32; input.len()];
    let mut single_out = vec![0.0_f32; 819];
    let mut direct = vec![input[0]; single_out.len()];
    let mut converted = direct.clone();
    let mut render_native = |dst: &mut [Sample<S>]| {
        native
            .process_exact_span(&[std::hint::black_box(input)], &mut [dst])
            .expect("native span");
    };
    let mut render_adapted = |dst: &mut [Sample<S>]| {
        for (out, &src) in single_in.iter_mut().zip(std::hint::black_box(input)) {
            *out = Sample::<f32>::convert_from(src, RoundNearest)
                .expect("input conversion")
                .get();
        }
        adapted
            .process_exact_span(&[single_in.as_slice()], &mut [single_out.as_mut_slice()])
            .expect("adapted span");
        for (out, &src) in dst.iter_mut().zip(&single_out) {
            *out = Sample::<f32>::new(src)
                .expect("finite output")
                .try_convert(RoundNearest)
                .expect("output conversion");
        }
    };
    render_native(&mut direct);
    render_adapted(&mut converted);
    for (&a, &b) in direct.iter().zip(&converted) {
        let level = |x| {
            Sample::<f32>::convert_from(x, RoundNearest)
                .expect("level")
                .get()
        };
        assert!((level(a) - level(b)).abs() < 1.0e-5);
    }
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
    group.finish();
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
    let wave: Vec<_> = (0..consts::TYPED_BLOCK)
        .map(|i| {
            let level = (i.to_f64().expect("frame") * 0.017).sin() * 0.5;
            Sample::<f64>::new(level).expect("wave")
        })
        .collect();
    let codes: Vec<Sample<i64>> = wave
        .iter()
        .map(|&x| x.try_convert(RoundNearest).expect("code"))
        .collect();
    bench_glide_adaptation(c, "f64", &wave);
    bench_glide_adaptation(c, "i64", &codes);
    bench_glide_reads(c);
    bench_tap_reads(c);
    bench_rubato_partitions(c);
    bench_glide_paths(c, "f32", 0.25_f32);
    bench_glide_paths(c, "i64", integer);
    bench_glide_paths(c, "f64", double);
    bench_rubato_high(c, "f32", 0.25_f32, 0.0_f32);
    bench_rubato_high(c, "f64", double.get(), 0.0_f64);
}
