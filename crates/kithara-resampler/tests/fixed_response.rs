#![cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "resample-rubato", target_os = "macos", target_os = "ios")
))]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{HasPool, OverallBudget, Pool, PoolConfig, PoolKey, PoolSlot, VecKey};
use kithara_resampler::{
    Resampler, ResamplerBackend, ResamplerBuildError, ResamplerCapabilities, ResamplerMode,
    ResamplerOptions, ResamplerQuality, ResamplerSettings,
};
use kithara_sample::SampleRepr;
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

fn settings(chunk: usize) -> ResamplerSettings<NativePools> {
    let pools = NativePools::builder(OverallBudget(4 * 1024 * 1024))
        .single(PoolConfig::builder().max_buffers(64).build())
        .double(PoolConfig::builder().max_buffers(64).build())
        .build()
        .expect("native pools");
    ResamplerSettings::builder()
        .channels(NonZeroUsize::MIN)
        .mode(ResamplerMode::FixedRatio {
            source_sample_rate: NonZeroU32::new(48_000).expect("source"),
            target_sample_rate: NonZeroU32::new(24_000).expect("target"),
        })
        .quality(ResamplerQuality::High)
        .options(ResamplerOptions::builder().chunk_size(chunk).build())
        .pools(pools)
        .build()
}

fn render<T: Copy + From<f32>>(stream: &mut impl Resampler<T>, input: &[T]) -> Vec<T> {
    let mut buffer = vec![T::from(0.0); stream.output_frames_max()];
    let mut output = Vec::with_capacity(input.len());
    let (_, heap) = measure(|| {
        let mut rest = input;
        while !rest.is_empty() {
            let count = rest.len().min(stream.input_frames_next());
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
    let area = (0..1024).map(samples).sum::<f64>();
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

fn check<T, K>(backend: &impl ResamplerBackend<T, K>, delays: [usize; 3])
where
    T: SampleRepr + Copy + From<f32> + Into<f64>,
    K: PoolKey,
    NativePools: HasPool<K>,
{
    let flags = ResamplerCapabilities::FIXED_RATIO
        | ResamplerCapabilities::REPORTS_LATENCY
        | ResamplerCapabilities::STANDALONE;
    assert_eq!(backend.capabilities(), flags);
    backend.validate_format::<T>().expect("native format");
    for result in [
        backend.validate_format::<i8>(),
        backend.validate_format::<u8>(),
        backend.validate_format::<i16>(),
        backend.validate_format::<u16>(),
        backend.validate_format::<kithara_sample::I24>(),
        backend.validate_format::<kithara_sample::U24>(),
        backend.validate_format::<i32>(),
        backend.validate_format::<u32>(),
        backend.validate_format::<i64>(),
        backend.validate_format::<u64>(),
    ] {
        assert!(matches!(
            result,
            Err(ResamplerBuildError::UnsupportedFormat { .. })
        ));
    }
    assert_ne!(
        backend.supports_format::<f32>(),
        backend.supports_format::<f64>()
    );
    let mut invalid = settings(256);
    invalid.mode = ResamplerMode::VariableRatio {
        sample_rate: NonZeroU32::new(48_000).expect("rate"),
        initial_ratio: 1.0,
        glide: None,
    };
    assert!(matches!(
        backend.build(&invalid),
        Err(ResamplerBuildError::UnsupportedMode { .. })
    ));
    let input: Vec<T> = (0..10_253_u16)
        .map(|i| {
            let value = match i {
                1024 => 1.0,
                0..1024 | 1025..2048 => 0.0,
                2048..6144 => (std::f32::consts::TAU * f32::from(i % 32) / 32.0).sin(),
                _ => (std::f32::consts::TAU * f32::from(i % 8) * 0.375).sin(),
            };
            T::from(value)
        })
        .collect();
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

#[kithara::test(native)]
fn fixed_native_response_and_heap() {
    #[cfg(feature = "resample-rubato")]
    {
        use kithara_resampler::rubato::{RubatoAlgorithm, RubatoBackend, RubatoConfig};
        full_quantum_tail::<f32>();
        full_quantum_tail::<f64>();
        let backend = RubatoBackend::new();
        check(&backend, [64; 3]);
        check(&backend.for_sample::<f64>(), [64; 3]);
        let config = RubatoConfig::builder()
            .algorithm(RubatoAlgorithm::Fft)
            .build();
        let fft = RubatoBackend::with_config(config);
        check(&fft, [16, 32, 64]);
        check(&fft.for_sample::<f64>(), [16, 32, 64]);
        for binding in [backend, fft] {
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
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    check(
        &kithara_resampler::apple::AppleAudioConverterBackend::new(),
        [0; 3],
    );
}
