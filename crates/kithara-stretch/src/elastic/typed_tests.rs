#[cfg(any(
    feature = "stretch-identity",
    all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
    all(feature = "stretch-bungee", not(target_arch = "wasm32"))
))]
mod suite {
    use kithara_signal::Sample;
    #[cfg(feature = "stretch-identity")]
    use kithara_signal::{I24, SampleRepr, U24};
    use kithara_test_utils::kithara;

    #[cfg(any(
        all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
        all(feature = "stretch-bungee", not(target_arch = "wasm32"))
    ))]
    use crate::ElasticPrecisionPolicy;
    #[cfg(feature = "stretch-identity")]
    use crate::ElasticSample;
    use crate::{
        ElasticConfig, ElasticError, ElasticRequest, SampleFormat, StretchKind,
        backend_capabilities_for, build_engine_for, test_pools::pools,
    };

    fn unused_rate<R, A>(_: A) -> Result<R, ElasticError> {
        Err(ElasticError::EnginePreparation("unused rate adapter"))
    }

    #[cfg(feature = "stretch-identity")]
    fn assert_identity_exact<T: SampleRepr>(raw: [T::Raw; 6])
    where
        Sample<T>: ElasticSample + PartialEq + std::fmt::Debug,
    {
        let config = ElasticConfig::builder()
            .backend(StretchKind::Identity)
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(16)
            .max_output_frames(16)
            .build()
            .expect("valid identity config");
        let caps = backend_capabilities_for::<Sample<T>, _, _>(&config, unused_rate).expect("caps");
        let boundary = caps.boundary();
        assert_eq!(boundary.requested(), SampleFormat::of::<T>());
        assert_eq!(boundary.native_audio(), SampleFormat::of::<T>());
        assert!(!boundary.fixed_audio_port() && !boundary.requires_conversion());
        assert_eq!(boundary.conversion_count(), 0);
        assert_eq!((caps.latency().first(), caps.latency().second()), (0, 0));

        let mut engine = build_engine_for::<Sample<T>, _, _>(config, unused_rate).expect("engine");
        let source = raw.map(|value| Sample::<T>::new(value).expect("valid sample"));
        let mut output = [Sample::<T>::silence().expect("silence"); 6];
        let req = ElasticRequest::new(3, 3).expect("unity");
        engine.process(req, &source, &mut output).expect("copy");
        assert_eq!(output, source);
        let drain = engine.flush(&mut output).expect("flush");
        assert_eq!((drain.frames(), drain.complete()), (0, true));
        engine.reset().expect("reset");
    }

    #[cfg(feature = "stretch-identity")]
    #[kithara::test]
    fn identity_preserves_exact_codes_across_all_builtin_sample_types() {
        assert_identity_exact::<f32>([0.0, -0.5, 0.25, f32::from_bits(1), 0.75, -0.125]);
        assert_identity_exact::<f64>([
            1.0,
            1.0 + f64::EPSILON,
            1.0 + 2.0 * f64::EPSILON,
            -1.0,
            -1.0 - f64::EPSILON,
            0.5 + f64::EPSILON,
        ]);
        macro_rules! check_int_id {
            ($($ty:ty => $min:expr, $max:expr);+ $(;)?) => {
                $(assert_identity_exact::<$ty>([$min, $min + 1, $max / 2, $max / 2 + 1, $max - 1, $max]);)+
            };
        }
        check_int_id!(
            i8 => i8::MIN, i8::MAX; u8 => 0, u8::MAX;
            i16 => i16::MIN, i16::MAX; u16 => 0, u16::MAX;
            I24 => I24::MIN, I24::MAX; U24 => 0, U24::MAX;
            i32 => i32::MIN, i32::MAX; u32 => 0, u32::MAX;
            i64 => i64::MIN, i64::MAX; u64 => 0, u64::MAX;
        );
    }

    #[cfg(any(
        all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
        all(feature = "stretch-bungee", not(target_arch = "wasm32"))
    ))]
    fn verify_constrained_f32_backend(backend: StretchKind) {
        let cfg = |policy| {
            ElasticConfig::builder()
                .backend(backend)
                .precision_policy(policy)
                .pools(pools())
                .sample_rate(48_000)
                .channels(2)
                .max_source_frames(512)
                .max_output_frames(512)
                .build()
                .expect("valid elastic config")
        };
        let exact = cfg(ElasticPrecisionPolicy::Exact);
        let rejected = [
            backend_capabilities_for::<Sample<f64>, _, _>(&exact, unused_rate),
            backend_capabilities_for::<Sample<i32>, _, _>(&exact, unused_rate),
            backend_capabilities_for::<Sample<i64>, _, _>(&exact, unused_rate),
        ];
        for err in rejected {
            assert!(matches!(
                err,
                Err(ElasticError::UnsupportedSampleFormat {
                    native: SampleFormat::F32,
                    ..
                })
            ));
        }
        assert_eq!(
            build_engine_for::<Sample<f64>, _, _>(cfg(ElasticPrecisionPolicy::Exact), unused_rate)
                .err(),
            Some(ElasticError::UnsupportedSampleFormat {
                requested: SampleFormat::F64,
                native: SampleFormat::F32,
            })
        );

        let f32_caps =
            backend_capabilities_for::<Sample<f32>, _, _>(&exact, unused_rate).expect("f32");
        assert_eq!(f32_caps.boundary().native_audio(), SampleFormat::F32);
        assert!(
            f32_caps.boundary().fixed_audio_port() && !f32_caps.boundary().requires_conversion()
        );

        let adapt = cfg(ElasticPrecisionPolicy::Adapt);
        let f64_caps =
            backend_capabilities_for::<Sample<f64>, _, _>(&adapt, unused_rate).expect("f64");
        assert_eq!(f64_caps.latency(), f32_caps.latency());
        assert_eq!(f64_caps.boundary().requested(), SampleFormat::F64);
        assert_eq!(f64_caps.boundary().native_audio(), SampleFormat::F32);
        assert!(f64_caps.boundary().fixed_audio_port() && f64_caps.boundary().is_narrowing());
        assert_eq!(f64_caps.boundary().conversion_count(), 2);

        let mut engine =
            build_engine_for::<Sample<f64>, _, _>(adapt, unused_rate).expect("adapted");
        assert_eq!(engine.capabilities(), f64_caps);
        let (lat_in, lat_out) = (f64_caps.latency().first(), f64_caps.latency().second());
        let silence = Sample::<f64>::silence().expect("silence");
        let sine = |n: usize, step: f64| -> Vec<Sample<f64>> {
            (0..n)
                .map(|i| {
                    Sample::<f64>::new(
                        (f64::from(u32::try_from(i % 256).expect("i")) * step).sin() * 0.5,
                    )
                    .expect("f64")
                })
                .collect()
        };
        let mut discard = vec![silence; lat_out * 2];
        engine
            .prime(
                ElasticRequest::new(lat_out, lat_out).expect("prime"),
                &vec![silence; lat_in * 2],
                &vec![silence; lat_in * 2],
                &sine(lat_out * 2, 0.05),
                &mut discard,
            )
            .expect("adapted prime");
        let mut output = vec![silence; 256 * 2];
        engine
            .process(
                ElasticRequest::new(256, 256).expect("proc"),
                &sine(256 * 2, 0.02),
                &mut output,
            )
            .expect("adapted process");
        assert!(output.iter().any(|s| s.get().abs() > 1e-4));

        let mut tail = vec![silence; 512 * 2];
        let mut drained = 0;
        assert!((0..32).any(|_| {
            let step = engine.flush(&mut tail).expect("flush");
            drained += step.frames();
            step.complete()
        }));
        assert!(drained > 0);
        engine.reset().expect("reset");
    }

    #[cfg(all(feature = "stretch-signalsmith", not(target_arch = "wasm32")))]
    #[kithara::test]
    fn signalsmith_enforces_exact_f32_port_and_reports_adapted_crossings() {
        verify_constrained_f32_backend(StretchKind::Signalsmith);
    }

    #[cfg(all(feature = "stretch-bungee", not(target_arch = "wasm32")))]
    #[kithara::test]
    fn bungee_enforces_exact_f32_port_and_reports_adapted_crossings() {
        verify_constrained_f32_backend(StretchKind::Bungee);
    }
}
