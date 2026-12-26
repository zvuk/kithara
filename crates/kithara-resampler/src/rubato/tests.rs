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
    let invalid = [&input[0][..13], &input[1][..32]];
    let mut tail = [(); 2].map(|()| vec![0.0; resampler.output_frames_max()]);
    let mut dst = tail.each_mut().map(Vec::as_mut_slice);
    assert!(resampler.flush_into_buffer(&invalid, &mut dst).is_err());
    let valid = [invalid[0], &invalid[1][..13]];
    let retry = resampler
        .flush_into_buffer(&valid, &mut dst)
        .expect("retry");
    assert_eq!(retry.first(), 13);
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
    let builder = ResamplerConfig::builder().backend(backend);
    create_resampler(&builder.settings(settings).build()).expect("native Rubato")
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

fn partial_tail<T>(algorithm: RubatoAlgorithm, impulse: T)
where
    T: super::RubatoSample + num_traits::ToPrimitive + std::fmt::Debug + PartialEq,
    NativePools: kithara_bufpool::HasPool<T::Pool>,
{
    let fft = algorithm == RubatoAlgorithm::Fft;
    let mut r = native_resampler::<T>(algorithm);
    let mut input = [T::coerce_from(0.0); 13];
    input[12] = impulse;
    let mut out = vec![T::coerce_from(0.0); r.output_frames_max()];
    let expected = r.output_frames_for_input(input.len()) + 2 * r.output_delay();
    if fft {
        assert_eq!(r.output_frames_next(), 0);
    }
    let flush = |r: &mut super::RubatoResampler<T>, dst: &mut [T]| {
        r.flush_into_buffer(&[&input], &mut [dst]).expect("final")
    };
    let counts = flush(&mut r, &mut out);
    assert_eq!(counts.first(), input.len());
    let mut total = counts.second();
    if fft {
        assert_eq!(total, 0);
    }
    let power = |x: &T| num_traits::ToPrimitive::to_f64(x).expect("float").powi(2);
    let mut energy = out[..total].iter().map(power).sum::<f64>();
    for _ in 0..64 {
        let next = r.output_frames_next();
        let capacity = if fft { next } else { out.len() };
        if fft && total < expected {
            assert!(next > 0);
            let short = &mut out[..next - 1];
            assert!(r.drain_into_buffer(&mut [short]).is_err());
            assert_eq!(r.output_frames_next(), next);
        }
        let dst = &mut out[..capacity];
        let n = r.drain_into_buffer(&mut [dst]).expect("tail");
        if n == 0 {
            break;
        }
        total += n;
        energy += out[..n].iter().map(power).sum::<f64>();
    }
    assert_eq!(total, expected);
    assert!(energy > 0.1);
    if fft {
        assert_eq!(r.output_frames_next(), 0);
        assert_eq!(r.drain_into_buffer(&mut [&mut []]).expect("drained"), 0);
    } else {
        for _ in 0..3 {
            let n = r.drain_into_buffer(&mut [&mut out]).expect("drained");
            assert_eq!(n, 0);
        }
        r.reset();
        let mut reference = out.clone();
        let a = flush(&mut r, &mut out);
        assert_eq!(a, flush(&mut native_resampler(algorithm), &mut reference));
        assert_eq!(out[..a.second()], reference[..a.second()]);
    }
}

#[kithara::test(native)]
fn native_double_partial_tail_drains_once_and_reset_matches_fresh() {
    partial_tail(RubatoAlgorithm::Async, 1.0 + 2.0_f64.powi(-40));
}

#[kithara::test(native)]
fn fft_partial_tail_f32_survives_zero_output_quanta() {
    partial_tail(RubatoAlgorithm::Fft, 1.0_f32);
}

#[kithara::test(native)]
fn fft_partial_tail_f64_survives_zero_output_quanta() {
    partial_tail(RubatoAlgorithm::Fft, 1.0_f64);
}
