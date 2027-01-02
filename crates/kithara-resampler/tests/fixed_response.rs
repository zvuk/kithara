#![cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "resample-rubato", target_os = "macos", target_os = "ios")
))]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{
    HasPool, OverallBudget, Pool, PoolConfig, PoolKey, PoolRegion, PoolSlot, VecKey,
};
use kithara_resampler::{
    BackendDither, DitherRoute, RatioGlide, Resampler, ResamplerBackend, ResamplerBuildError,
    ResamplerCapabilities, ResamplerMode, ResamplerOptions, ResamplerQuality, ResamplerSample,
    ResamplerSettings,
};
use kithara_sample::{I24, SampleDomain, SampleRepr, U24};
use kithara_test_utils::{
    kithara,
    memory::{Counting, measure},
};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Pool)]
struct NativePools {
    single: PoolSlot<f32>,
    double: PoolSlot<VecKey<f64, 8>>,
}

fn native_pools() -> PoolRegion<NativePools> {
    NativePools::builder(OverallBudget(4 * 1024 * 1024))
        .single(PoolConfig::builder().max_buffers(64).build())
        .double(PoolConfig::builder().max_buffers(64).build())
        .build()
        .expect("native pools")
}

fn settings(chunk: usize) -> ResamplerSettings<NativePools> {
    ResamplerSettings::builder()
        .channels(NonZeroUsize::MIN)
        .mode(ResamplerMode::FixedRatio {
            source_sample_rate: NonZeroU32::new(48_000).expect("source"),
            target_sample_rate: NonZeroU32::new(24_000).expect("target"),
        })
        .quality(ResamplerQuality::High)
        .options(ResamplerOptions::builder().chunk_size(chunk).build())
        .pools(native_pools())
        .build()
}

fn render<T: Copy + From<f32>, R: Resampler<T>>(stream: &mut R, input: &[T]) -> Vec<T> {
    render_partitioned(stream, input, &[usize::MAX])
}

fn render_partitioned<T: Copy + From<f32>, R: Resampler<T>>(
    stream: &mut R,
    input: &[T],
    partitions: &[usize],
) -> Vec<T> {
    let mut buffer = vec![T::from(0.0); stream.output_frames_max()];
    let mut output = Vec::with_capacity(input.len());
    let (_, heap) = measure(|| {
        let mut rest = input;
        let mut sizes = partitions.iter().cycle();
        while !rest.is_empty() {
            let count = rest
                .len()
                .min(stream.input_frames_next())
                .min(*sizes.next().expect("partition"));
            let src = [&rest[..count]];
            let mut dst = [buffer.as_mut_slice()];
            let done = if count == rest.len() {
                stream.flush_into_buffer(&src, &mut dst)
            } else {
                stream.process_into_buffer(&src, &mut dst)
            }
            .expect("fixed conversion");
            assert!(done.first() <= count);
            assert!(done.first() > 0 || done.second() > 0);
            rest = &rest[done.first()..];
            output.extend_from_slice(&buffer[..done.second()]);
            assert!(output.len() < input.len());
        }
        loop {
            let n = stream.drain_into_buffer(&mut [&mut buffer]).expect("drain");
            if n == 0 {
                break;
            }
            output.extend_from_slice(&buffer[..n]);
            assert!(output.len() < input.len());
        }
        assert_eq!(
            stream
                .drain_into_buffer(&mut [&mut buffer])
                .expect("drained"),
            0
        );
    });
    assert_eq!(heap.peak, 0, "Rust heap during process, flush and drain");
    output
}

fn verify_response<T: Copy + Into<f64>>(output: &[T], delay: usize) {
    let samples = |i: usize| output[i].into();
    let peak = (0..1024)
        .max_by(|&a, &b| samples(a).abs().total_cmp(&samples(b).abs()))
        .expect("peak");
    assert!(
        peak.abs_diff(512 + delay) <= 1,
        "peak {peak}, delay {delay}"
    );
    let area: f64 = (0..1024).map(samples).sum();
    assert!((0.49..0.51).contains(&area), "impulse area {area}");
    let power = |start: usize| {
        (start..start + 1024)
            .map(|i| samples(i + delay).powi(2))
            .sum::<f64>()
            / 1024.0
    };
    let pass = power(1536);
    let stop = power(3584);
    assert!((0.48..0.52).contains(&pass), "1.5 kHz power {pass}");
    assert!(stop < pass * 1.0e-6, "18 kHz power {stop}");
}

fn check<T, K, B>(backend: &B, delays: [usize; 3], partitions: &[usize])
where
    T: ResamplerSample + SampleRepr + Copy + From<f32> + Into<f64>,
    K: PoolKey,
    B: ResamplerBackend<T, K>,
    NativePools: HasPool<K>,
{
    let flags = ResamplerCapabilities::FIXED_RATIO
        | ResamplerCapabilities::REPORTS_LATENCY
        | ResamplerCapabilities::STANDALONE;
    assert_eq!(backend.capabilities(), flags);
    assert!(backend.supports_precision::<T>());
    assert_eq!(backend.dither_state::<T>(), BackendDither::Disabled);
    backend.validate_format::<T>().expect("native format");
    backend
        .validate_route::<T>(DitherRoute::Forbidden)
        .expect("forbidden dither route");
    backend
        .validate_route::<T>(DitherRoute::DeviceEdge)
        .expect("device-edge dither route");
    for (result, expected_domain, expected_bits) in [
        (backend.validate_format::<i8>(), SampleDomain::SignedInt, 8),
        (
            backend.validate_format::<u8>(),
            SampleDomain::UnsignedInt,
            8,
        ),
        (
            backend.validate_format::<i16>(),
            SampleDomain::SignedInt,
            16,
        ),
        (
            backend.validate_format::<u16>(),
            SampleDomain::UnsignedInt,
            16,
        ),
        (
            backend.validate_format::<I24>(),
            SampleDomain::SignedInt,
            24,
        ),
        (
            backend.validate_format::<U24>(),
            SampleDomain::UnsignedInt,
            24,
        ),
        (
            backend.validate_format::<i32>(),
            SampleDomain::SignedInt,
            32,
        ),
        (
            backend.validate_format::<u32>(),
            SampleDomain::UnsignedInt,
            32,
        ),
        (
            backend.validate_format::<i64>(),
            SampleDomain::SignedInt,
            64,
        ),
        (
            backend.validate_format::<u64>(),
            SampleDomain::UnsignedInt,
            64,
        ),
    ] {
        assert!(matches!(
            result,
            Err(ResamplerBuildError::UnsupportedFormat {
                backend: name,
                domain,
                bits,
            }) if name == backend.name() && domain == expected_domain && bits == expected_bits
        ));
    }
    assert_ne!(
        backend.supports_format::<f32>(),
        backend.supports_format::<f64>()
    );
    assert_ne!(
        backend.supports_precision::<f32>(),
        backend.supports_precision::<f64>()
    );
    for glide in [
        None,
        Some(RatioGlide::new(NonZeroU32::new(16).expect("glide"), 1.25)),
    ] {
        let mut invalid = settings(256);
        invalid.mode = ResamplerMode::VariableRatio {
            sample_rate: NonZeroU32::new(48_000).expect("rate"),
            initial_ratio: 1.0,
            glide,
        };
        assert!(matches!(
            backend.build(&invalid),
            Err(ResamplerBuildError::UnsupportedMode { .. })
        ));
    }
    let signal: Vec<f32> = (0..10_253_u16)
        .map(|i| match i {
            1024 => 1.0,
            0..1024 | 1025..2048 => 0.0,
            2048..6144 => (std::f32::consts::TAU * f32::from(i % 32) / 32.0).sin(),
            _ => (std::f32::consts::TAU * f32::from(i % 8) * 0.375).sin(),
        })
        .collect();
    let scale = 2.0_f32.powi(-20);
    let input: Vec<T> = signal.iter().copied().map(T::from).collect();
    let quiet: Vec<T> = signal.iter().map(|&x| T::from(x * scale)).collect();
    for (chunk, delay) in [127, 256, 511].into_iter().zip(delays) {
        let mut stream = backend.build(&settings(chunk)).expect("fixed stream");
        assert_eq!(stream.capabilities(), flags);
        assert!(stream.control_mut().is_none());
        assert_eq!(stream.output_delay(), delay);
        let output = render(&mut stream, &input);
        let expected = input.len().div_ceil(2) + 2 * delay;
        assert!(output.len().abs_diff(expected) <= 1);
        verify_response(&output, delay);
        stream.reset();
        let replay = render_partitioned(&mut stream, &input, partitions);
        assert_eq!(replay.len(), output.len());
        for (&actual, &expected) in replay.iter().zip(&output) {
            assert!((actual.into() - expected.into()).abs() < 1.0e-6);
        }
        stream.reset();
        let low = render(&mut stream, &quiet);
        assert_eq!(low.len(), output.len());
        for (&actual, &expected) in low.iter().zip(&output) {
            assert!((actual.into() / f64::from(scale) - expected.into()).abs() < 1.0e-5);
        }
        stream.reset();
        let silence = render(&mut stream, &vec![T::from(0.0); input.len()]);
        assert_eq!(silence.len(), output.len());
        assert!(silence.iter().all(|&x| x.into() == 0.0));
    }
}

#[cfg(feature = "resample-rubato")]
fn full_quantum_tail<T: kithara_resampler::rubato::RubatoSample + From<f32>>()
where
    NativePools: HasPool<T::Pool>,
{
    let backend = kithara_resampler::rubato::RubatoBackend::new().for_sample::<T>();
    let input = [T::from(0.25); 1024];
    for (source, target) in [
        (32_000, 48_000),
        (48_000, 32_000),
        (96_000, 48_000),
        (44_100, 48_000),
        (48_000, 44_100),
        (44_100, 22_050),
        (48_000, 48_000),
    ] {
        let mut config = settings(input.len());
        config.mode = ResamplerMode::FixedRatio {
            source_sample_rate: NonZeroU32::new(source).expect("source"),
            target_sample_rate: NonZeroU32::new(target).expect("target"),
        };
        let mut stream = backend.build(&config).expect("High");
        let mut scratch = vec![T::from(0.0); stream.output_frames_max()];
        let done = stream
            .flush_into_buffer(&[&input], &mut [&mut scratch])
            .expect("full quantum");
        assert_eq!(done.first(), input.len());
        let tail = stream.drain_into_buffer(&mut [&mut scratch]).expect("tail");
        assert!(tail > 0);
        assert_eq!(
            done.second() + tail,
            stream.output_frames_for_input(input.len()) + 2 * stream.output_delay()
        );
        assert_eq!(
            stream
                .drain_into_buffer(&mut [&mut scratch])
                .expect("drained"),
            0
        );
    }
}

#[cfg(feature = "resample-rubato")]
fn partial_impulse<T: kithara_resampler::rubato::RubatoSample + From<f32> + Into<f64>>(
    backend: kithara_resampler::rubato::RubatoBackend<T>,
    floors: [f64; 3],
) where
    NativePools: HasPool<T::Pool>,
{
    for (chunk, floor) in [127, 256, 511].into_iter().zip(floors) {
        let config = settings(chunk);
        let mut stream = backend.build(&config).expect("fixed stream");
        let delay = stream.output_delay();
        let mut input = vec![T::from(0.0); 4 * chunk + 13];
        let impulse = 4 * chunk + 4;
        input[impulse] = T::from(1.0);
        let tail = render(&mut stream, &input);
        assert_eq!(tail.len(), input.len().div_ceil(2) + 2 * delay);
        let peak = impulse / 2 + delay;
        assert!(
            tail[peak - 1..=peak + 1]
                .iter()
                .any(|&sample| sample.into().abs() > floor)
        );
        input.resize(8 * chunk, T::from(0.0));
        let mut fresh = backend.build(&config).expect("padded stream");
        let padded = render(&mut fresh, &input);
        assert!(padded.len() >= tail.len());
        for (&actual, &expected) in tail.iter().zip(&padded) {
            assert!((actual.into() - expected.into()).abs() < 1.0e-6);
        }
    }
}

#[cfg(feature = "resample-rubato")]
fn check_rubato_mono_partitions() {
    use kithara_resampler::{MonoStream, MonoStreamConfig, rubato::RubatoBackend};

    let input: Vec<f32> = (0..(4 * 256 + 13_u16))
        .map(|i| (std::f32::consts::TAU * f32::from(i) / 32.0).sin() * 0.5)
        .collect();
    let run = |partitions: &[usize]| {
        let config = MonoStreamConfig::builder()
            .backend(RubatoBackend::new())
            .source_sample_rate(NonZeroU32::new(48_000).expect("source"))
            .target_sample_rate(NonZeroU32::new(44_100).expect("target"))
            .quality(ResamplerQuality::High)
            .options(ResamplerOptions::builder().chunk_size(256).build())
            .pools(native_pools())
            .build();
        let mut stream = MonoStream::new(config).expect("mono stream");
        let mut out = Vec::new();
        let mut rest = input.as_slice();
        for &size in partitions.iter().cycle() {
            if rest.is_empty() {
                break;
            }
            let (block, next) = rest.split_at(size.min(rest.len()));
            stream
                .push(block.iter().copied(), |samples| {
                    out.extend_from_slice(samples);
                })
                .expect("push");
            rest = next;
        }
        stream
            .finish(|samples| out.extend_from_slice(samples))
            .expect("finish");
        out
    };
    let regular = run(&[256]);
    assert_eq!(regular.len(), (input.len() * 147 + 80) / 160);
    let varied = run(&[13, 71, 29, 197]);
    assert_eq!(varied, regular);
}

#[cfg(feature = "resample-rubato")]
fn check_rubato() {
    use kithara_resampler::rubato::{RubatoAlgorithm, RubatoBackend, RubatoConfig};
    full_quantum_tail::<f32>();
    full_quantum_tail::<f64>();
    check_rubato_mono_partitions();
    let backend = RubatoBackend::new();
    check(&backend, [64; 3], &[usize::MAX]);
    check(&backend.for_sample::<f64>(), [64; 3], &[usize::MAX]);
    let config = RubatoConfig::builder()
        .algorithm(RubatoAlgorithm::Fft)
        .build();
    let fft = RubatoBackend::with_config(config);
    check(&fft, [16, 32, 64], &[usize::MAX]);
    check(&fft.for_sample::<f64>(), [16, 32, 64], &[usize::MAX]);
    for (binding, floors) in [(backend, [0.3; 3]), (fft, [0.2, 0.3, 0.3])] {
        partial_impulse(binding, floors);
        partial_impulse(binding.for_sample::<f64>(), floors);
        let mut stream = binding
            .for_sample::<f64>()
            .build(&settings(256))
            .expect("double");
        let base = render(&mut stream, &[0.25; 2048]);
        stream.reset();
        let step = 2.0_f64.powi(-40);
        let shifted = render(&mut stream, &[0.25 + step; 2048]);
        for (&a, &b) in base[256..768].iter().zip(&shifted[256..768]) {
            assert!(((b - a) / step - 1.0).abs() < 0.01);
        }
    }
}

#[cfg(not(feature = "resample-rubato"))]
const fn check_rubato() {}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn check_apple_edge_cases(backend: &kithara_resampler::apple::AppleAudioConverterBackend) {
    let config = settings(256);
    let mut stream = backend.build(&config).expect("apple stream");
    let mut input = vec![0.0_f32; 4 * 256 + 13];
    let impulse = 4 * 256 + 4;
    input[impulse] = 1.0;
    let first = render_partitioned(&mut stream, &input, &[17, 113, 31, 251]);
    let expected = input.len().div_ceil(2);
    assert!(first.len().abs_diff(expected) <= 1);
    let peak = impulse / 2;
    assert!(
        first[peak.saturating_sub(2)..=(peak + 2).min(first.len() - 1)]
            .iter()
            .any(|&sample| sample.abs() > 0.3)
    );
    stream.reset();
    let mut bad_out = vec![0.0_f32; stream.output_frames_max()];
    assert!(matches!(
        stream.process_into_buffer(&[&input[..257]], &mut [&mut bad_out]),
        Err(kithara_resampler::ResamplerError::InvalidBuffer { .. })
    ));
    let mut fresh = backend.build(&config).expect("fresh apple stream");
    let replayed = render_partitioned(&mut stream, &input, &[17, 113, 31, 251]);
    let reference = render_partitioned(&mut fresh, &input, &[17, 113, 31, 251]);
    assert_eq!(replayed.len(), reference.len());
    for (&actual, &expected) in replayed.iter().zip(&reference) {
        assert!((actual - expected).abs() < 1.0e-6);
    }
}

#[kithara::test(native, cfg(not(any(target_os = "macos", target_os = "ios"))))]
fn fixed_native_response_and_heap() {
    check_rubato();
}

#[kithara::test(platform = apple, native, cfg(any(target_os = "macos", target_os = "ios")))]
fn fixed_native_response_and_heap() {
    let backend = kithara_resampler::apple::AppleAudioConverterBackend::new();
    assert!(matches!(
        backend.validate_format::<f64>(),
        Err(ResamplerBuildError::UnsupportedFormat {
            backend: "apple-audio-converter",
            domain: SampleDomain::Float,
            bits: 64,
        })
    ));
    check(&backend, [0; 3], &[17, 113, 31, 251]);
    check_apple_edge_cases(&backend);
    check_rubato();
}
