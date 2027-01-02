use kithara_bufpool::{HasPool, PoolKey};

use crate::{ResamplerBackend, ResamplerBuildError, ResamplerConfig, ResamplerSample};

/// # Errors
///
/// Returns [`ResamplerBuildError`] when config validation fails or when the
/// selected backend fails to construct the processor.
pub fn create_resampler<B, S, T: ResamplerSample, K: PoolKey, P: PoolKey, O: PoolKey>(
    config: &ResamplerConfig<B, S>,
) -> Result<B::Resampler, ResamplerBuildError>
where
    B: ResamplerBackend<T, K, P, O>,
    S: HasPool<K> + HasPool<P> + HasPool<O>,
{
    config.settings.validate(&config.backend)?;
    config.backend.build(&config.settings)
}
