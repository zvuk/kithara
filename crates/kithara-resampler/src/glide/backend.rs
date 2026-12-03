use kithara_bufpool::HasPool;
use kithara_dsp::interp::Interpolation;

use super::{GlideConfig, resampler::GlideResampler};
use crate::{ResamplerBackend, ResamplerBuildError, ResamplerCapabilities, ResamplerSettings};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GlideBackend {
    config: GlideConfig,
}

impl GlideBackend {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            config: GlideConfig {
                anti_alias: true,
                interpolation: Interpolation::Quadratic,
            },
        }
    }

    #[must_use]
    pub const fn with_config(config: GlideConfig) -> Self {
        Self { config }
    }
}

impl ResamplerBackend for GlideBackend {
    type Resampler = GlideResampler;

    fn build<S>(
        &self,
        settings: &ResamplerSettings<S>,
    ) -> Result<Self::Resampler, ResamplerBuildError>
    where
        S: HasPool<f32>,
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

    fn name(&self) -> &'static str {
        const BACKEND_GLIDE: &str = "glide";

        BACKEND_GLIDE
    }
}
