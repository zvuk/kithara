#[cfg(any(
    feature = "stretch-identity",
    all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
    all(feature = "stretch-bungee", not(target_arch = "wasm32"))
))]
use kithara_signal::Sample;
#[cfg(feature = "stretch-identity")]
use kithara_signal::{I24, SampleRepr, U24};
#[cfg(any(
    feature = "stretch-identity",
    all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
    all(feature = "stretch-bungee", not(target_arch = "wasm32"))
))]
use kithara_test_utils::kithara;

#[cfg(any(
    all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
    all(feature = "stretch-bungee", not(target_arch = "wasm32"))
))]
use crate::ElasticPrecisionPolicy;
#[cfg(feature = "stretch-identity")]
use crate::ElasticSample;
#[cfg(any(
    feature = "stretch-identity",
    all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
    all(feature = "stretch-bungee", not(target_arch = "wasm32"))
))]
use crate::{
    ElasticConfig, ElasticError, ElasticRequest, SampleFormat, StretchKind,
    backend_capabilities_for, build_engine_for, test_pools::pools,
};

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
    let caps = backend_capabilities_for::<Sample<T>, _, _>(&config, |_| {
        Err(ElasticError::EnginePreparation("unused rate adapter"))
    })
    .expect("identity capabilities");
    let boundary = caps.boundary();
    assert_eq!(boundary.requested(), SampleFormat::of::<T>());
    assert_eq!(boundary.native_audio(), SampleFormat::of::<T>());
    assert!(!boundary.fixed_audio_port());
    assert!(!boundary.requires_conversion());
    assert_eq!(boundary.conversion_count(), 0);
    assert_eq!(caps.latency().first(), 0);
    assert_eq!(caps.latency().second(), 0);

    let mut engine = build_engine_for::<Sample<T>, _, _>(config, |_| {
        Err(ElasticError::EnginePreparation("unused rate adapter"))
    })
    .expect("identity engine");
    let source = raw.map(|value| Sample::<T>::new(value).expect("valid sample"));
    let silence = Sample::<T>::silence().expect("silence");
    let mut output = [silence; 6];
    let request = ElasticRequest::new(3, 3).expect("unity request");
    engine
        .process(request, &source, &mut output)
        .expect("exact identity copy");
    assert_eq!(output, source);
    let drain = engine.flush(&mut output).expect("identity flush");
    assert_eq!(drain.frames(), 0);
    assert!(drain.complete());
    engine.reset().expect("identity reset");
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
    assert_identity_exact::<i8>([-128, -1, 0, 1, 126, 127]);
    assert_identity_exact::<u8>([0, 1, 127, 128, 254, 255]);
    assert_identity_exact::<i16>([i16::MIN, -1, 0, 1, i16::MAX - 1, i16::MAX]);
    assert_identity_exact::<u16>([0, 1, 32_767, 32_768, u16::MAX - 1, u16::MAX]);
    assert_identity_exact::<I24>([I24::MIN, -1, 0, 1, I24::MAX - 1, I24::MAX]);
    assert_identity_exact::<U24>([0, 1, (1 << 23) - 1, 1 << 23, U24::MAX - 1, U24::MAX]);
    assert_identity_exact::<i32>([i32::MIN, -1, 0, 1, i32::MAX - 1, i32::MAX]);
    assert_identity_exact::<u32>([0, 1, (1 << 31) - 1, 1 << 31, u32::MAX - 1, u32::MAX]);
    assert_identity_exact::<i64>([i64::MIN, -1, 0, 1, i64::MAX - 1, i64::MAX]);
    assert_identity_exact::<u64>([0, 1, (1 << 63) - 1, 1 << 63, u64::MAX - 1, u64::MAX]);
}

#[cfg(any(
    all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
    all(feature = "stretch-bungee", not(target_arch = "wasm32"))
))]
fn verify_constrained_f32_backend(backend: StretchKind) {
    let make_config = |policy| {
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

    // Exact mode rejects non-f32 representations before activation.
    let rejected = [
        (
            "f64",
            backend_capabilities_for::<Sample<f64>, _, _>(
                &make_config(ElasticPrecisionPolicy::Exact),
                |_| Err(ElasticError::EnginePreparation("unused")),
            ),
        ),
        (
            "i32",
            backend_capabilities_for::<Sample<i32>, _, _>(
                &make_config(ElasticPrecisionPolicy::Exact),
                |_| Err(ElasticError::EnginePreparation("unused")),
            ),
        ),
        (
            "i64",
            backend_capabilities_for::<Sample<i64>, _, _>(
                &make_config(ElasticPrecisionPolicy::Exact),
                |_| Err(ElasticError::EnginePreparation("unused")),
            ),
        ),
    ];
    for (label, err) in rejected {
        assert!(
            matches!(
                err,
                Err(ElasticError::UnsupportedSampleFormat {
                    native: SampleFormat::F32,
                    ..
                })
            ),
            "exact mode must reject {label} on {backend:?}"
        );
    }

    assert_eq!(
        build_engine_for::<Sample<f64>, _, _>(make_config(ElasticPrecisionPolicy::Exact), |_| Err(
            ElasticError::EnginePreparation("unused")
        ),)
        .err(),
        Some(ElasticError::UnsupportedSampleFormat {
            requested: SampleFormat::F64,
            native: SampleFormat::F32,
        })
    );

    // Native f32 succeeds in exact mode without conversion.
    let f32_caps = backend_capabilities_for::<Sample<f32>, _, _>(
        &make_config(ElasticPrecisionPolicy::Exact),
        |_| Err(ElasticError::EnginePreparation("unused")),
    )
    .expect("f32 exact capabilities");
    assert_eq!(f32_caps.boundary().native_audio(), SampleFormat::F32);
    assert!(f32_caps.boundary().fixed_audio_port());
    assert!(!f32_caps.boundary().requires_conversion());

    // Adapted mode discloses both crossings, narrowing, and identical native latency.
    let f64_caps = backend_capabilities_for::<Sample<f64>, _, _>(
        &make_config(ElasticPrecisionPolicy::Adapt),
        |_| Err(ElasticError::EnginePreparation("unused")),
    )
    .expect("f64 adapted capabilities");
    assert_eq!(f64_caps.latency(), f32_caps.latency());
    assert_eq!(f64_caps.boundary().requested(), SampleFormat::F64);
    assert_eq!(f64_caps.boundary().native_audio(), SampleFormat::F32);
    assert!(f64_caps.boundary().fixed_audio_port());
    assert!(f64_caps.boundary().requires_conversion());
    assert!(f64_caps.boundary().is_narrowing());
    assert_eq!(f64_caps.boundary().conversion_count(), 2);

    let mut engine =
        build_engine_for::<Sample<f64>, _, _>(make_config(ElasticPrecisionPolicy::Adapt), |_| {
            Err(ElasticError::EnginePreparation("unused"))
        })
        .expect("adapted f64 engine");
    assert_eq!(engine.capabilities(), f64_caps);

    let lat_in = f64_caps.latency().first();
    let lat_out = f64_caps.latency().second();
    let silence = Sample::<f64>::silence().expect("f64 silence");
    let history = vec![silence; lat_in * 2];
    let lookahead = vec![silence; lat_in * 2];
    let warm_src: Vec<Sample<f64>> = (0..lat_out * 2)
        .map(|i| {
            let phase = f64::from(u32::try_from(i % 256).expect("phase")) * 0.05;
            Sample::<f64>::new(phase.sin() * 0.5).expect("finite")
        })
        .collect();
    let mut discard = vec![silence; lat_out * 2];
    let prime_req = ElasticRequest::new(lat_out, lat_out).expect("prime request");
    engine
        .prime(prime_req, &history, &lookahead, &warm_src, &mut discard)
        .expect("adapted prime");

    let source: Vec<Sample<f64>> = (0..256 * 2)
        .map(|i| {
            let phase = f64::from(u32::try_from(i).expect("index")) * 0.02;
            Sample::<f64>::new(phase.sin() * 0.5).expect("finite")
        })
        .collect();
    let mut output = vec![silence; 256 * 2];
    engine
        .process(
            ElasticRequest::new(256, 256).expect("unity request"),
            &source,
            &mut output,
        )
        .expect("adapted process");
    assert!(output.iter().any(|sample| sample.get().abs() > 1e-4));

    let mut tail = vec![silence; 512 * 2];
    let mut drained = 0;
    let mut complete = false;
    for _ in 0..32 {
        let step = engine.flush(&mut tail).expect("adapted flush");
        drained += step.frames();
        if step.complete() {
            complete = true;
            break;
        }
    }
    assert!(complete);
    assert!(drained > 0);
    engine.reset().expect("adapted reset");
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
