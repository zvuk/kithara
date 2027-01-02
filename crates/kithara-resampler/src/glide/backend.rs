use std::{any::TypeId, marker::PhantomData};

use kithara_bufpool::HasPool;
use kithara_dsp::interp::Interpolation;
use kithara_sample::SampleRepr;

use super::{GlideConfig, resampler::GlideResampler, sample::GlideSample};
use crate::{
    BackendDither, DitherRoute, ResamplerBackend, ResamplerBuildError, ResamplerCapabilities,
    ResamplerSettings,
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct GlideBackend<T = f32> {
    sample: PhantomData<T>,
    config: GlideConfig,
}

impl GlideBackend<f32> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            sample: PhantomData,
            config: GlideConfig {
                anti_alias: true,
                interpolation: Interpolation::Quadratic,
            },
        }
    }

    #[must_use]
    pub const fn with_config(config: GlideConfig) -> Self {
        Self {
            config,
            sample: PhantomData,
        }
    }
}

impl<T> GlideBackend<T> {
    /// Bind native sample storage without a conversion adapter.
    #[must_use]
    pub const fn for_sample<U>(self) -> GlideBackend<U> {
        GlideBackend {
            config: self.config,
            sample: PhantomData,
        }
    }
}

impl<T: GlideSample> ResamplerBackend<T, T::Pool, T::Positions, T::Output> for GlideBackend<T> {
    type Resampler = GlideResampler<T>;

    fn build<S>(
        &self,
        settings: &ResamplerSettings<S>,
    ) -> Result<Self::Resampler, ResamplerBuildError>
    where
        S: HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
    {
        settings.validate(self)?;
        GlideResampler::new(self.name(), self.config, settings)
    }

    fn capabilities(&self) -> ResamplerCapabilities {
        ResamplerCapabilities::FIXED_RATIO
            | ResamplerCapabilities::VARIABLE_RATIO
            | ResamplerCapabilities::RATIO_GLIDE
            | ResamplerCapabilities::REALTIME_SAFE
            | ResamplerCapabilities::STANDALONE
    }

    fn dither_state<R: SampleRepr>(&self) -> BackendDither {
        BackendDither::Disabled
    }

    fn name(&self) -> &'static str {
        const BACKEND_GLIDE: &str = "glide";

        BACKEND_GLIDE
    }

    fn supports_format<R: SampleRepr>(&self) -> bool {
        TypeId::of::<R>() == TypeId::of::<T::Repr>()
    }

    fn supports_precision<R: SampleRepr>(&self) -> bool {
        self.supports_format::<R>()
    }

    fn validate_binding(&self, dither: DitherRoute) -> Result<(), ResamplerBuildError> {
        self.validate_route::<T::Repr>(dither)
    }
}
