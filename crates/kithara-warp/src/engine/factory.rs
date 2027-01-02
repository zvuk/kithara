use kithara_bufpool::HasPool;
use kithara_resampler::glide::GlideSample;
use kithara_stretch::{
    BackendCapabilities, ElasticCapabilities, ElasticConfig, ElasticEngine, ElasticError,
    ElasticSample, backend_capabilities_for as stretch_capabilities_for, backend_capabilities_with,
    build_engine_for as stretch_build_engine_for, build_engine_with,
};

use super::VarispeedElastic;

/// Reports capabilities of the selected engine, including dependency-unified backends.
///
/// # Errors
/// Returns an error when the selected engine cannot prepare the configured shape.
pub fn backend_capabilities<S>(
    config: &ElasticConfig<S>,
) -> Result<ElasticCapabilities, ElasticError>
where
    S: HasPool<f32>,
{
    backend_capabilities_with(config, VarispeedElastic::<f32>::capabilities_for)
}

/// Reports capabilities of the selected engine for sample element `T`.
///
/// # Errors
/// Returns [`ElasticError::UnsupportedSampleFormat`] in exact mode for incompatible
/// fixed-port backends, or returns the backend preparation error.
pub fn backend_capabilities_for<T, S>(
    config: &ElasticConfig<S>,
) -> Result<ElasticCapabilities, ElasticError>
where
    T: GlideSample + ElasticSample,
    S: HasPool<f32>,
{
    stretch_capabilities_for::<T, S, _>(config, VarispeedElastic::<T>::capabilities_for)
}

/// Prepares the selected engine, including dependency-unified backends.
///
/// # Errors
/// Returns an error when the selected engine cannot prepare the configured shape.
pub fn build_engine<S>(config: ElasticConfig<S>) -> Result<Box<dyn ElasticEngine>, ElasticError>
where
    S: HasPool<f32>,
{
    build_engine_with(config, |config| {
        VarispeedElastic::<f32>::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine>)
    })
}

/// Prepares the selected engine for sample element `T`, including dependency-unified backends.
///
/// # Errors
/// Returns [`ElasticError::UnsupportedSampleFormat`] in exact mode for incompatible
/// fixed-port backends, or returns the backend preparation error.
pub fn build_engine_for<T, S>(
    config: ElasticConfig<S>,
) -> Result<Box<dyn ElasticEngine<T>>, ElasticError>
where
    T: GlideSample + ElasticSample,
    S: HasPool<f32> + HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
{
    stretch_build_engine_for::<T, S, _>(config, |config| {
        VarispeedElastic::<T>::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine<T>>)
    })
}

/// Prepares the engine used when pitch follows transport.
/// A selected backend without rate support preserves unity spans.
///
/// # Errors
/// Returns an error when the configured shape cannot be prepared.
pub fn build_varispeed_engine<S>(
    config: ElasticConfig<S>,
) -> Result<Box<dyn ElasticEngine>, ElasticError>
where
    S: HasPool<f32>,
{
    if config
        .backend()
        .capabilities()
        .contains(BackendCapabilities::RATE)
    {
        VarispeedElastic::<f32>::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine>)
    } else {
        build_engine(config)
    }
}

/// Prepares the typed varispeed engine for sample element `T`.
/// A selected backend without rate support preserves unity spans.
///
/// # Errors
/// Returns an error when the configured shape cannot be prepared.
pub fn build_varispeed_engine_for<T, S>(
    config: ElasticConfig<S>,
) -> Result<Box<dyn ElasticEngine<T>>, ElasticError>
where
    T: GlideSample + ElasticSample,
    S: HasPool<f32> + HasPool<T::Pool> + HasPool<T::Positions> + HasPool<T::Output>,
{
    if config
        .backend()
        .capabilities()
        .contains(BackendCapabilities::RATE)
    {
        VarispeedElastic::<T>::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine<T>>)
    } else {
        build_engine_for(config)
    }
}

#[cfg(test)]
mod tests {
    use kithara_stretch::StretchKind;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::test_pools::pools;

    #[kithara::test]
    fn backend_capabilities_matches_prepared_engine_for_all_compiled_backends() {
        let cfg = |kind| {
            ElasticConfig::builder()
                .backend(kind)
                .pools(pools())
                .sample_rate(44_100)
                .channels(2)
                .max_source_frames(4_096)
                .max_output_frames(4_096)
                .build()
                .expect("valid config")
        };
        for &kind in StretchKind::all() {
            assert_eq!(
                build_varispeed_engine(cfg(kind))
                    .expect("varispeed engine")
                    .capabilities()
                    .functions(),
                kind.capabilities() & BackendCapabilities::RATE
            );
            assert_eq!(
                backend_capabilities(&cfg(kind)).expect("capabilities"),
                build_engine(cfg(kind)).expect("engine").capabilities(),
            );
        }
    }
}
