use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::PoolConfig;
use kithara_test_fixtures::unit_fixtures::{rubato_nine, rubato_stereo};
use kithara_test_utils::kithara;
use rubato::SincInterpolationParameters;

use super::{RubatoAlgorithm, RubatoBackend, RubatoConfig};
use crate::{
    Resampler, ResamplerBackend, ResamplerCapabilities, ResamplerConfig, ResamplerMode,
    ResamplerOptions, ResamplerQuality, ResamplerSettings, create_resampler, test_pools::pools,
};

#[kithara::test(native)]
fn rubato_backend_reports_fixed_ratio_standalone_support() {
    assert_eq!(RubatoBackend::default().name(), "rubato");
    let capabilities = RubatoBackend::new().capabilities();

    assert!(capabilities.contains(ResamplerCapabilities::FIXED_RATIO));
    assert!(!capabilities.contains(ResamplerCapabilities::REALTIME_SAFE));
    assert!(capabilities.contains(ResamplerCapabilities::STANDALONE));
}

#[kithara::test(native)]
fn rubato_sinc_keeps_the_explicit_cutoff() {
    let parameters = SincInterpolationParameters::from(ResamplerQuality::High);

    assert_eq!(parameters.f_cutoff, Some(0.95));
}

#[kithara::test(native)]
fn rubato_resamples_borrowed_planar_slices(rubato_stereo: Vec<f32>) {
    let channels = NonZeroUsize::new(2).unwrap_or_else(|| panic!("test channels"));
    let settings = ResamplerSettings::builder()
        .channels(channels)
        .mode(ResamplerMode::FixedRatio {
            source_sample_rate: NonZeroU32::new(48_000)
                .unwrap_or_else(|| panic!("test source rate")),
            target_sample_rate: NonZeroU32::new(44_100)
                .unwrap_or_else(|| panic!("test target rate")),
        })
        .options(ResamplerOptions::builder().chunk_size(256).build())
        .pools(pools())
        .build();
    let config = ResamplerConfig::builder()
        .backend(RubatoBackend::new())
        .settings(settings)
        .build();
    let mut resampler =
        create_resampler(&config).unwrap_or_else(|err| panic!("rubato build failed: {err}"));
    let input = rubato_stereo
        .as_chunks::<256>()
        .0
        .iter()
        .map(<[f32; 256]>::as_slice)
        .collect::<Vec<_>>();
    let mut output: [Vec<f32>; 2] =
        std::array::from_fn(|_| vec![0.0; resampler.output_frames_next()]);
    let input_refs = [input[0], input[1]];
    let mut output_refs = output.iter_mut().map(Vec::as_mut_slice).collect::<Vec<_>>();

    let process = resampler
        .process_into_buffer(&input_refs, &mut output_refs)
        .unwrap_or_else(|err| panic!("rubato process failed: {err}"));

    assert_eq!(process.first(), resampler.input_frames_next());
    assert!(process.second() > 0);
}

#[kithara::test(native)]
fn rubato_resamples_nine_channels_without_touching_extra_output(rubato_nine: Vec<f32>) {
    let channels = NonZeroUsize::new(9).unwrap_or_else(|| panic!("test channels"));
    let settings = ResamplerSettings::builder()
        .channels(channels)
        .mode(ResamplerMode::FixedRatio {
            source_sample_rate: NonZeroU32::new(48_000)
                .unwrap_or_else(|| panic!("test source rate")),
            target_sample_rate: NonZeroU32::new(44_100)
                .unwrap_or_else(|| panic!("test target rate")),
        })
        .options(ResamplerOptions::builder().chunk_size(256).build())
        .pools(pools())
        .build();
    let config = ResamplerConfig::builder()
        .backend(RubatoBackend::new())
        .settings(settings)
        .build();
    let mut resampler =
        create_resampler(&config).unwrap_or_else(|err| panic!("rubato build failed: {err}"));
    let input = rubato_nine
        .as_chunks::<256>()
        .0
        .iter()
        .map(<[f32; 256]>::as_slice)
        .collect::<Vec<_>>();
    let output_frames = resampler.output_frames_next();
    let mut output = (0..=channels.get())
        .map(|_| vec![0.0; output_frames])
        .collect::<Vec<_>>();
    output[channels.get()].fill(1.0);
    let input_refs = input.to_vec();
    let mut output_refs = output.iter_mut().map(Vec::as_mut_slice).collect::<Vec<_>>();

    let process = resampler
        .process_into_buffer(&input_refs, &mut output_refs)
        .unwrap_or_else(|err| panic!("rubato process failed: {err}"));

    assert!(process.second() > 0);
    assert!(output[channels.get()].iter().all(|sample| *sample == 1.0));
}

#[kithara::test(native)]
fn rubato_factory_output_has_no_ratio_control_surface() {
    let channels = NonZeroUsize::new(1).unwrap_or_else(|| panic!("test channels"));
    let settings = ResamplerSettings::builder()
        .channels(channels)
        .mode(ResamplerMode::FixedRatio {
            source_sample_rate: NonZeroU32::new(48_000)
                .unwrap_or_else(|| panic!("test source rate")),
            target_sample_rate: NonZeroU32::new(44_100)
                .unwrap_or_else(|| panic!("test target rate")),
        })
        .options(ResamplerOptions::builder().chunk_size(256).build())
        .pools(pools())
        .build();
    let config = ResamplerConfig::builder()
        .backend(RubatoBackend::new())
        .settings(settings)
        .build();
    let mut resampler =
        create_resampler(&config).unwrap_or_else(|err| panic!("rubato build failed: {err}"));

    assert!(resampler.control_mut().is_none());
}

#[kithara::test(native)]
fn rubato_fft_is_selected_by_backend_config() {
    let channels = NonZeroUsize::new(1).unwrap_or_else(|| panic!("test channels"));
    let settings = ResamplerSettings::builder()
        .channels(channels)
        .mode(ResamplerMode::FixedRatio {
            source_sample_rate: NonZeroU32::new(48_000)
                .unwrap_or_else(|| panic!("test source rate")),
            target_sample_rate: NonZeroU32::new(44_100)
                .unwrap_or_else(|| panic!("test target rate")),
        })
        .options(ResamplerOptions::builder().chunk_size(256).build())
        .pools(pools())
        .build();
    let backend = RubatoBackend::with_config(RubatoConfig {
        algorithm: RubatoAlgorithm::Fft,
    });
    let config = ResamplerConfig::builder()
        .backend(backend)
        .settings(settings)
        .build();

    let resampler =
        create_resampler(&config).unwrap_or_else(|err| panic!("rubato FFT build failed: {err}"));

    assert_eq!(resampler.input_frames_next(), 256);
    assert_eq!(resampler.output_delay(), 73);
    assert!(resampler.output_frames_next() > 0);
}

#[derive(kithara_bufpool::Pool)]
struct NativePools {
    raw: kithara_bufpool::PoolSlot<f32>,
    samples: kithara_bufpool::PoolSlot<kithara_bufpool::VecKey<f64, 8>>,
}
fn native_resampler<T: super::RubatoSample>(algorithm: RubatoAlgorithm) -> super::RubatoResampler<T>
where
    NativePools: kithara_bufpool::HasPool<T::Pool>,
{
    let pools = NativePools::builder(kithara_bufpool::OverallBudget(4 * 1024 * 1024))
        .raw(PoolConfig::builder().max_buffers(64).build())
        .samples(PoolConfig::builder().max_buffers(64).build())
        .build()
        .expect("double pool");
    let settings = ResamplerSettings::builder()
        .channels(NonZeroUsize::MIN)
        .mode(ResamplerMode::FixedRatio {
            source_sample_rate: NonZeroU32::new(48_000).expect("source rate"),
            target_sample_rate: NonZeroU32::new(44_100).expect("target rate"),
        })
        .options(ResamplerOptions::builder().chunk_size(32).build())
        .pools(pools)
        .build();
    let backend = RubatoBackend::with_config(RubatoConfig { algorithm }).for_sample::<T>();
    create_resampler(
        &ResamplerConfig::builder()
            .backend(backend)
            .settings(settings)
            .build(),
    )
    .expect("native f64 Rubato")
}

#[kithara::test(native)]
fn native_double_rejects_mismatches_and_keeps_low_bits() {
    let backend = RubatoBackend::new().for_sample::<f64>();
    backend.validate_format::<f64>().expect("double capability");
    assert!(matches!(
        backend.validate_format::<i64>(),
        Err(crate::ResamplerBuildError::UnsupportedFormat { .. })
    ));
    assert!(backend.validate_format::<f32>().is_err());
    let mut resampler = native_resampler::<f64>(RubatoAlgorithm::Async);
    let input = [1.0 + 2.0_f64.powi(-40); 32];
    let mut output = vec![0.0; resampler.output_frames_max()];
    let mut distinct = false;
    for _ in 0..16 {
        let counts = resampler
            .process_into_buffer(&[&input], &mut [&mut output])
            .expect("double process");
        distinct |= output[..counts.second()].iter().any(|&value| {
            value != f64::from(num_traits::ToPrimitive::to_f32(&value).expect("finite output"))
        });
    }
    assert!(distinct, "native output must retain precision beyond f32");
}

#[kithara::test(native)]
fn native_double_partial_tail_drains_once_and_reset_matches_fresh() {
    let mut live = native_resampler::<f64>(RubatoAlgorithm::Async);
    let mut input = [0.0; 13];
    input[12] = 1.0 + 2.0_f64.powi(-40);
    let mut output = vec![0.0; live.output_frames_max()];
    let expected = live.output_frames_for_input(input.len()) + 2 * live.output_delay();
    let final_counts = live
        .flush_into_buffer(&[&input], &mut [&mut output])
        .expect("partial final block");
    assert_eq!(final_counts.first(), input.len());
    let mut total = final_counts.second();
    let mut energy = output[..final_counts.second()]
        .iter()
        .map(|x| x * x)
        .sum::<f64>();
    for _ in 0..64 {
        let produced = live.drain_into_buffer(&mut [&mut output]).expect("tail");
        total += produced;
        energy += output[..produced].iter().map(|x| x * x).sum::<f64>();
        if produced == 0 {
            break;
        }
    }
    assert_eq!(total, expected);
    assert!(energy > 0.1);
    for _ in 0..3 {
        assert_eq!(
            live.drain_into_buffer(&mut [&mut output]).expect("drained"),
            0
        );
    }
    live.reset();
    let mut fresh = native_resampler::<f64>(RubatoAlgorithm::Async);
    let mut reference = output.clone();
    let a = live
        .flush_into_buffer(&[&input], &mut [&mut output])
        .expect("reset");
    let b = fresh
        .flush_into_buffer(&[&input], &mut [&mut reference])
        .expect("fresh");
    assert_eq!(a, b);
    assert_eq!(output[..a.second()], reference[..b.second()]);
}
fn fft_partial_tail<T: super::RubatoSample + num_traits::ToPrimitive>()
where
    NativePools: kithara_bufpool::HasPool<T::Pool>,
{
    let mut resampler = native_resampler::<T>(RubatoAlgorithm::Fft);
    let mut input = [T::coerce_from(0.0); 13];
    input[12] = T::coerce_from(1.0);
    let mut output = vec![T::coerce_from(0.0); resampler.output_frames_max()];
    let expected = resampler.output_frames_for_input(input.len()) + 2 * resampler.output_delay();
    assert_eq!(resampler.output_frames_next(), 0);
    let counts = resampler
        .flush_into_buffer(&[&input], &mut [&mut output])
        .expect("FFT final input");
    assert_eq!(counts.first(), input.len());
    assert_eq!(counts.second(), 0);
    let mut total = counts.second();
    let mut energy = 0.0;
    for _ in 0..64 {
        let next = resampler.output_frames_next();
        if total < expected {
            assert!(next > 0);
            let short = &mut output[..next - 1];
            assert!(resampler.drain_into_buffer(&mut [short]).is_err());
            assert_eq!(resampler.output_frames_next(), next);
        }
        let produced = resampler
            .drain_into_buffer(&mut [&mut output[..next]])
            .expect("FFT tail");
        total += produced;
        for sample in &output[..produced] {
            let x = num_traits::ToPrimitive::to_f64(sample).expect("float");
            energy += x * x;
        }
        if produced == 0 {
            break;
        }
    }
    assert_eq!(
        total, expected,
        "zero output must mean the complete FFT tail is drained"
    );
    assert!(
        energy > 0.1,
        "the final impulse must survive the internal FFT quantum"
    );
    assert_eq!(resampler.output_frames_next(), 0);
    let drained = resampler
        .drain_into_buffer(&mut [&mut []])
        .expect("drained");
    assert_eq!(drained, 0);
}

#[kithara::test(native)]
fn fft_partial_tail_f32_survives_zero_output_quanta() {
    fft_partial_tail::<f32>();
}

#[kithara::test(native)]
fn fft_partial_tail_f64_survives_zero_output_quanta() {
    fft_partial_tail::<f64>();
}
