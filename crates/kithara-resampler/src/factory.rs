use kithara_bufpool::HasPool;

use crate::{ResamplerBackend, ResamplerBuildError, ResamplerConfig};

/// Build the selected standalone resampler backend.
///
/// # Errors
///
/// Returns [`ResamplerBuildError`] when config validation fails or when the
/// selected backend fails to construct the processor.
pub fn create_resampler<B, S, T, K>(
    config: &ResamplerConfig<B, S>,
) -> Result<<B as ResamplerBackend<T, K>>::Resampler, ResamplerBuildError>
where
    B: ResamplerBackend<T, K>,
    K: kithara_bufpool::PoolKey,
    S: HasPool<K>,
{
    config.settings.validate(&config.backend)?;
    config.backend.build(&config.settings)
}
