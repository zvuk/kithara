use kithara_bufpool::HasPool;

use crate::{ResamplerBackend, ResamplerBuildError, ResamplerConfig};

/// # Errors
///
/// Returns [`ResamplerBuildError`] when config validation fails or when the
/// selected backend fails to construct the processor.
pub fn create_resampler<B, S>(
    config: &ResamplerConfig<B, S>,
) -> Result<B::Resampler, ResamplerBuildError>
where
    B: ResamplerBackend,
    S: HasPool<f32>,
{
    config.validate()?;
    config.backend.build(&config.settings)
}
