use std::{
    fmt,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::{PoolKey, PoolRegion};
use kithara_config::Config;
use serde::Deserialize;

use crate::{
    DitherRoute, ResamplerBackend, ResamplerBuildError, ResamplerCapabilities, ResamplerMode,
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ResamplerQuality {
    Fast,
    Normal,
    Good,
    #[default]
    High,
}

#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct RatioGlide {
    pub frames: NonZeroU32,
    pub target_ratio: f64,
}

impl RatioGlide {
    #[must_use]
    pub const fn new(frames: NonZeroU32, target_ratio: f64) -> Self {
        Self {
            frames,
            target_ratio,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Config, Deserialize)]
#[config(default, builder(state_mod(vis = "pub")), fields(value))]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct ResamplerOptions {
    #[config(builder(default = 8.0))]
    pub max_ratio_adjustment: f64,
    #[config(builder(default = 0.0001))]
    pub passthrough_tolerance: f64,
    #[config(builder(default = 4_096))]
    pub chunk_size: usize,
}

#[derive(Config)]
#[config(construction, builder(state_mod(vis = "pub")))]
#[non_exhaustive]
#[derive_where::derive_where(Clone)]
pub struct ResamplerSettings<S> {
    #[config(skip = "used to prepare the resampler")]
    pub channels: NonZeroUsize,
    #[config(skip = "injected pool region")]
    pub pools: PoolRegion<S>,
    #[config(skip = "used to prepare the resampler")]
    pub mode: ResamplerMode,
    #[config(skip = "transferred to the selected backend", builder(default))]
    pub options: ResamplerOptions,
    #[config(skip = "used to prepare the resampler", builder(default))]
    pub quality: ResamplerQuality,
    #[config(skip = "route dither contract for preparation", builder(default))]
    pub dither: DitherRoute,
}

impl<S> fmt::Debug for ResamplerSettings<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResamplerSettings")
            .field("channels", &self.channels)
            .field("pools", &self.pools)
            .field("mode", &self.mode)
            .field("options", &self.options)
            .field("quality", &self.quality)
            .field("dither", &self.dither)
            .finish_non_exhaustive()
    }
}

impl<S> ResamplerSettings<S> {
    /// Validate the config without constructing a backend.
    ///
    /// # Errors
    ///
    /// Returns [`ResamplerBuildError`] when the selected backend does not
    /// support the requested placement, mode, precision, or dither route, or
    /// when numeric tunables are invalid.
    pub fn validate<B, T, K: PoolKey, P: PoolKey, O: PoolKey>(
        &self,
        backend: &B,
    ) -> Result<(), ResamplerBuildError>
    where
        B: ResamplerBackend<T, K, P, O>,
    {
        validate_settings(backend.name(), backend.capabilities(), self)?;
        backend.validate_binding(self.dither)
    }
}

#[derive(Config)]
#[config(construction, builder(state_mod(vis = "pub")))]
#[non_exhaustive]
#[derive_where::derive_where(Clone; B: Clone)]
pub struct ResamplerConfig<B, S> {
    #[config(skip = "selected backend resource")]
    pub backend: B,
    #[config(skip = "construction settings")]
    pub settings: ResamplerSettings<S>,
}

impl<B, S> fmt::Debug for ResamplerConfig<B, S>
where
    B: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResamplerConfig")
            .field("backend", &self.backend)
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl<B, S> ResamplerConfig<B, S> {
    /// Validate the configured backend and settings without constructing it.
    ///
    /// # Errors
    ///
    /// Returns [`ResamplerBuildError`] when the backend does not support the
    /// requested placement or mode, or when numeric tunables are invalid.
    pub fn validate<T, K: PoolKey, P: PoolKey, O: PoolKey>(&self) -> Result<(), ResamplerBuildError>
    where
        B: ResamplerBackend<T, K, P, O>,
    {
        self.settings.validate(&self.backend)
    }
}

pub(crate) fn validate_settings<S>(
    backend: &'static str,
    capabilities: ResamplerCapabilities,
    settings: &ResamplerSettings<S>,
) -> Result<(), ResamplerBuildError> {
    validate_options(settings.options)?;
    validate_mode(backend, capabilities, settings.mode)?;
    Ok(())
}

fn validate_options(options: ResamplerOptions) -> Result<(), ResamplerBuildError> {
    if options.chunk_size == 0 {
        return Err(ResamplerBuildError::InvalidOptions {
            detail: "chunk_size must be greater than zero",
        });
    }
    if !options.passthrough_tolerance.is_finite() || options.passthrough_tolerance < 0.0 {
        return Err(ResamplerBuildError::InvalidOptions {
            detail: "passthrough_tolerance must be finite and non-negative",
        });
    }
    if !options.max_ratio_adjustment.is_finite() || options.max_ratio_adjustment <= 0.0 {
        return Err(ResamplerBuildError::InvalidOptions {
            detail: "max_ratio_adjustment must be finite and positive",
        });
    }

    Ok(())
}

fn validate_mode(
    backend: &'static str,
    capabilities: ResamplerCapabilities,
    mode: ResamplerMode,
) -> Result<(), ResamplerBuildError> {
    match mode {
        ResamplerMode::FixedRatio { .. } => {
            if !capabilities.contains(ResamplerCapabilities::FIXED_RATIO) {
                return Err(ResamplerBuildError::UnsupportedMode {
                    backend,
                    mode: mode.label(),
                });
            }
        }
        ResamplerMode::VariableRatio {
            initial_ratio,
            glide,
            ..
        } => {
            if !capabilities.contains(ResamplerCapabilities::VARIABLE_RATIO) {
                return Err(ResamplerBuildError::UnsupportedMode {
                    backend,
                    mode: mode.label(),
                });
            }
            validate_ratio("initial_ratio", initial_ratio)?;
            if let Some(glide) = glide {
                if !capabilities.contains(ResamplerCapabilities::RATIO_GLIDE) {
                    return Err(ResamplerBuildError::UnsupportedMode {
                        backend,
                        mode: "ratio-glide",
                    });
                }
                validate_ratio("glide target_ratio", glide.target_ratio)?;
            }
        }
    }

    Ok(())
}

fn validate_ratio(resource: &'static str, ratio: f64) -> Result<(), ResamplerBuildError> {
    if !ratio.is_finite() || ratio <= 0.0 {
        return Err(ResamplerBuildError::InvalidRatio { resource, ratio });
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        any::TypeId,
        num::{NonZeroU32, NonZeroUsize},
    };

    use kithara_bufpool::HasPool;
    use kithara_sample::{SampleDomain, SampleRepr};
    use kithara_test_utils::kithara;

    use crate::{
        BackendDither, DitherRoute, ResamplerBackend, ResamplerBuildError, ResamplerCapabilities,
        ResamplerConfig, ResamplerMode, ResamplerOptions, ResamplerSettings,
        backend::NoResampler,
        create_resampler,
        test_pools::{TestPools, pools},
    };

    #[derive(Clone, Debug)]
    struct TestBackend {
        capabilities: ResamplerCapabilities,
    }

    impl TestBackend {
        fn fixed() -> Self {
            Self {
                capabilities: ResamplerCapabilities::FIXED_RATIO
                    | ResamplerCapabilities::STANDALONE,
            }
        }
    }

    impl ResamplerBackend for TestBackend {
        type Resampler = NoResampler;

        fn build<S>(
            &self,
            _settings: &ResamplerSettings<S>,
        ) -> Result<Self::Resampler, ResamplerBuildError>
        where
            S: HasPool<f32>,
        {
            Err(ResamplerBuildError::BackendBuild {
                backend: self.name(),
                detail: "test backend has no processor".into(),
            })
        }

        fn capabilities(&self) -> ResamplerCapabilities {
            self.capabilities
        }

        fn name(&self) -> &'static str {
            "test"
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct QuantizedBackend {
        precision_qualified: bool,
        dither: BackendDither,
    }

    impl ResamplerBackend for QuantizedBackend {
        type Resampler = NoResampler;

        fn build<S>(
            &self,
            settings: &ResamplerSettings<S>,
        ) -> Result<Self::Resampler, ResamplerBuildError>
        where
            S: HasPool<f32>,
        {
            settings.validate(self)?;
            Ok(NoResampler)
        }

        fn capabilities(&self) -> ResamplerCapabilities {
            ResamplerCapabilities::FIXED_RATIO | ResamplerCapabilities::STANDALONE
        }

        fn dither_state<R: SampleRepr>(&self) -> BackendDither {
            self.dither
        }

        fn name(&self) -> &'static str {
            "quantized-probe"
        }

        fn supports_format<R: SampleRepr>(&self) -> bool {
            TypeId::of::<R>() == TypeId::of::<i16>() || TypeId::of::<R>() == TypeId::of::<f64>()
        }

        fn supports_precision<R: SampleRepr>(&self) -> bool {
            self.precision_qualified && self.supports_format::<R>()
        }

        fn validate_binding(&self, dither: DitherRoute) -> Result<(), ResamplerBuildError> {
            self.validate_route::<i16>(dither)
        }
    }

    fn fixed_settings(dither: DitherRoute) -> ResamplerSettings<TestPools> {
        ResamplerSettings::builder()
            .channels(stereo())
            .mode(ResamplerMode::FixedRatio {
                source_sample_rate: sample_rate(44_100),
                target_sample_rate: sample_rate(48_000),
            })
            .dither(dither)
            .pools(pools())
            .build()
    }

    fn sample_rate(value: u32) -> NonZeroU32 {
        NonZeroU32::new(value).expect("sample rate must be non-zero")
    }

    fn stereo() -> NonZeroUsize {
        NonZeroUsize::new(2).expect("channel count must be non-zero")
    }

    #[kithara::test(native)]
    fn defaults_match_current_playback_values() {
        let options = ResamplerOptions::default();

        assert_eq!(options.chunk_size, 4_096);
        assert_eq!(options.passthrough_tolerance, 0.0001);
        assert_eq!(options.max_ratio_adjustment, 8.0);
    }

    #[kithara::test(native)]
    fn builder_overrides_single_tunable_without_losing_defaults() {
        let options = ResamplerOptions::builder().chunk_size(1_024).build();

        assert_eq!(options.chunk_size, 1_024);
        assert_eq!(options.passthrough_tolerance, 0.0001);
        assert_eq!(options.max_ratio_adjustment, 8.0);
    }

    #[kithara::test(native)]
    fn config_requires_positive_chunk_size() {
        let settings = ResamplerSettings::builder()
            .channels(stereo())
            .mode(ResamplerMode::FixedRatio {
                source_sample_rate: sample_rate(44_100),
                target_sample_rate: sample_rate(48_000),
            })
            .options(ResamplerOptions {
                chunk_size: 0,
                ..ResamplerOptions::default()
            })
            .pools(pools())
            .build();
        let config = ResamplerConfig::builder()
            .backend(TestBackend::fixed())
            .settings(settings)
            .build();

        assert!(matches!(
            config.validate(),
            Err(ResamplerBuildError::InvalidOptions { .. })
        ));
    }

    #[kithara::test(native)]
    fn standalone_config_uses_injected_pool() {
        let pools = pools();
        let settings = ResamplerSettings::builder()
            .channels(stereo())
            .mode(ResamplerMode::FixedRatio {
                source_sample_rate: sample_rate(44_100),
                target_sample_rate: sample_rate(48_000),
            })
            .pools(pools.clone())
            .build();
        let config = ResamplerConfig::builder()
            .backend(TestBackend::fixed())
            .settings(settings)
            .build();

        let _: &ResamplerSettings<TestPools> = &config.settings;
        assert_eq!(config.settings.pools.stats(), pools.stats());
        assert_eq!(config.clone().settings.pools.stats(), pools.stats());
        assert!(format!("{config:?}").contains("ResamplerConfig"));
        assert!(config.validate().is_ok());
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use kithara_test_utils::kithara;

        use crate::{ResamplerOptions, ResamplerQuality};

        #[kithara::test(native)]
        fn a_quality_document_key_types_to_the_named_variant() {
            let quality: ResamplerQuality =
                serde_yaml_ng::from_str("high\n").expect("the document types");

            assert_eq!(quality, ResamplerQuality::High);
        }

        #[kithara::test(native)]
        fn a_partial_options_document_leaves_the_rest_at_default() {
            let options: ResamplerOptions =
                serde_yaml_ng::from_str("chunk_size: 1024\n").expect("the document types");

            assert_eq!(options.chunk_size, 1_024);
            assert!(
                (options.max_ratio_adjustment - 8.0).abs() < f64::EPSILON,
                "an unnamed parameter keeps its default"
            );
        }

        #[kithara::test(native)]
        fn an_unknown_options_field_is_rejected_and_named() {
            let error = serde_yaml_ng::from_str::<ResamplerOptions>("resample_ratio: 2.0\n")
                .expect_err("a typo must not be silently ignored");

            assert!(error.to_string().contains("resample_ratio"), "{error}");
        }
    }

    #[kithara::test(native)]
    fn absent_backend_declares_no_pcm_format() {
        assert!(!crate::NoResamplerBackend.supports_precision::<f32>());
        assert!(crate::NoResamplerBackend.validate_format::<f32>().is_err());
        assert!(crate::NoResamplerBackend.validate_format::<i64>().is_err());
    }

    #[kithara::test(native)]
    fn hidden_dither_is_rejected_unless_disabled_or_allowed() {
        for state in [BackendDither::Active, BackendDither::Unverified] {
            let backend = QuantizedBackend {
                precision_qualified: true,
                dither: state,
            };
            for route in [DitherRoute::Forbidden, DitherRoute::DeviceEdge] {
                assert!(matches!(
                    backend.validate_route::<i16>(route),
                    Err(ResamplerBuildError::HiddenDither {
                        backend: "quantized-probe",
                        domain: SampleDomain::SignedInt,
                        bits: 16,
                        state: actual,
                    }) if actual == state
                ));
                let config = ResamplerConfig::builder()
                    .backend(backend)
                    .settings(fixed_settings(route))
                    .build();
                assert!(matches!(
                    create_resampler(&config),
                    Err(ResamplerBuildError::HiddenDither { state: actual, .. }) if actual == state
                ));
            }
            let allowed = ResamplerConfig::builder()
                .backend(backend)
                .settings(fixed_settings(DitherRoute::Allowed))
                .build();
            assert!(create_resampler(&allowed).is_ok());
        }

        let disabled = QuantizedBackend {
            precision_qualified: true,
            dither: BackendDither::Disabled,
        };
        for route in [
            DitherRoute::Forbidden,
            DitherRoute::DeviceEdge,
            DitherRoute::Allowed,
        ] {
            disabled
                .validate_route::<i16>(route)
                .expect("disabled dither must pass");
            let config = ResamplerConfig::builder()
                .backend(disabled)
                .settings(fixed_settings(route))
                .build();
            assert!(create_resampler(&config).is_ok());
        }
    }

    #[kithara::test(native)]
    fn supported_io_format_without_qualified_precision_is_rejected() {
        let backend = QuantizedBackend {
            precision_qualified: false,
            dither: BackendDither::Disabled,
        };
        assert!(backend.supports_format::<f64>());
        assert!(!backend.supports_precision::<f64>());
        assert!(matches!(
            backend.validate_format::<f64>(),
            Err(ResamplerBuildError::UnqualifiedPrecision {
                backend: "quantized-probe",
                domain: SampleDomain::Float,
                bits: 64,
            })
        ));
        assert!(matches!(
            backend.validate_route::<i16>(DitherRoute::Allowed),
            Err(ResamplerBuildError::UnqualifiedPrecision {
                backend: "quantized-probe",
                domain: SampleDomain::SignedInt,
                bits: 16,
            })
        ));
        assert!(matches!(
            backend.validate_format::<i64>(),
            Err(ResamplerBuildError::UnsupportedFormat {
                backend: "quantized-probe",
                domain: SampleDomain::SignedInt,
                bits: 64,
            })
        ));
        let config = ResamplerConfig::builder()
            .backend(backend)
            .settings(fixed_settings(DitherRoute::Allowed))
            .build();
        assert!(matches!(
            create_resampler(&config),
            Err(ResamplerBuildError::UnqualifiedPrecision { .. })
        ));
    }

    #[kithara::test(platform = apple, native)]
    fn apple_rejects_unqualified_precision_before_creation() {
        let backend = crate::apple::AppleAudioConverterBackend::new();
        assert!(backend.supports_precision::<f32>());
        assert!(!backend.supports_precision::<f64>());
        assert_eq!(backend.dither_state::<f32>(), BackendDither::Disabled);
        backend.validate_format::<f32>().expect("native format");
        backend
            .validate_route::<f32>(DitherRoute::DeviceEdge)
            .expect("device-edge dither route");
        assert!(backend.validate_format::<f64>().is_err());
        assert!(backend.validate_format::<i16>().is_err());
        assert!(backend.validate_format::<i64>().is_err());
    }
}
