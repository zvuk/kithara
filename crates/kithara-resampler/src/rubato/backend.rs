use std::{any::TypeId, marker::PhantomData};

use kithara_bufpool::HasPool;
use kithara_sample::SampleRepr;

use super::{RubatoAlgorithm, RubatoConfig, resampler::RubatoResampler};
use crate::{
    BackendDither, DitherRoute, ResamplerBackend, ResamplerBuildError, ResamplerCapabilities,
    ResamplerSettings,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct RubatoBackend<T = f32> {
    sample: PhantomData<T>,
    config: RubatoConfig,
}

impl Default for RubatoBackend<f32> {
    fn default() -> Self {
        Self::new()
    }
}

impl RubatoBackend<f32> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            sample: PhantomData,
            config: RubatoConfig {
                algorithm: RubatoAlgorithm::Async,
            },
        }
    }

    #[must_use]
    pub const fn with_config(config: RubatoConfig) -> Self {
        Self {
            config,
            sample: PhantomData,
        }
    }
}

/// Native Rubato formats. No integer adapter or dither route is implicit.
pub trait RubatoSample: rubato::Sample + SampleRepr + Send + Sync + 'static {
    type Pool: kithara_bufpool::PoolKey;
}

impl RubatoSample for f32 {
    type Pool = Self;
}

impl RubatoSample for f64 {
    type Pool = kithara_bufpool::VecKey<Self, 8>;
}

impl<T> RubatoBackend<T> {
    /// Bind one of Rubato's native float storage types.
    #[must_use]
    pub const fn for_sample<U>(self) -> RubatoBackend<U> {
        RubatoBackend {
            config: self.config,
            sample: PhantomData,
        }
    }
}

impl<T: RubatoSample> ResamplerBackend<T, T::Pool> for RubatoBackend<T> {
    type Resampler = RubatoResampler<T>;

    fn build<S>(
        &self,
        settings: &ResamplerSettings<S>,
    ) -> Result<Self::Resampler, ResamplerBuildError>
    where
        S: HasPool<T::Pool>,
    {
        settings.validate(self)?;
        RubatoResampler::new(self.name(), self.config, settings)
    }

    fn capabilities(&self) -> ResamplerCapabilities {
        ResamplerCapabilities::FIXED_RATIO
            | ResamplerCapabilities::REPORTS_LATENCY
            | ResamplerCapabilities::STANDALONE
    }

    fn dither_state<R: SampleRepr>(&self) -> BackendDither {
        BackendDither::Disabled
    }

    fn name(&self) -> &'static str {
        const BACKEND_RUBATO: &str = "rubato";

        BACKEND_RUBATO
    }

    fn supports_format<R: SampleRepr>(&self) -> bool {
        TypeId::of::<R>() == TypeId::of::<T>()
    }

    fn supports_precision<R: SampleRepr>(&self) -> bool {
        self.supports_format::<R>()
    }

    fn validate_binding(&self, dither: DitherRoute) -> Result<(), ResamplerBuildError> {
        self.validate_route::<T>(dither)
    }
}
