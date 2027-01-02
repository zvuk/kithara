use kithara_bufpool::HasPool;

#[cfg(any(
    all(feature = "stretch-signalsmith", not(target_arch = "wasm32")),
    all(feature = "stretch-bungee", not(target_arch = "wasm32")),
    feature = "stretch-identity"
))]
use crate::backends;
use crate::{
    ElasticCapabilities, ElasticConfig, ElasticEngine, ElasticError, ElasticSample, StretchKind,
};

macro_rules! dispatch_backend {
    ($kind:expr, $signalsmith:expr, $bungee:expr, $glide:expr, $identity:expr $(,)?) => {
        match $kind {
            #[cfg(all(feature = "stretch-signalsmith", not(target_arch = "wasm32")))]
            StretchKind::Signalsmith => $signalsmith,
            #[cfg(all(feature = "stretch-bungee", not(target_arch = "wasm32")))]
            StretchKind::Bungee => $bungee,
            #[cfg(feature = "stretch-glide")]
            StretchKind::Glide => $glide,
            #[cfg(feature = "stretch-identity")]
            StretchKind::Identity => $identity,
        }
    };
}

/// Reports capabilities using the selector's compiled backend set.
/// The caller supplies capabilities for the rate-only resampling adapter.
/// # Errors
/// Returns a native preparation error or the supplied adapter's error.
pub fn backend_capabilities_with<S, F>(
    config: &ElasticConfig<S>,
    _rate_capabilities: F,
) -> Result<ElasticCapabilities, ElasticError>
where
    S: HasPool<f32>,
    F: FnOnce(&ElasticConfig<S>) -> Result<ElasticCapabilities, ElasticError>,
{
    backend_capabilities_for::<f32, S, F>(config, _rate_capabilities)
}

/// Reports capabilities for sample element `T` using the selector's compiled backend set.
/// # Errors
/// Returns [`ElasticError::UnsupportedSampleFormat`] in exact mode for incompatible
/// fixed-port backends, a native preparation error, or the supplied adapter's error.
pub fn backend_capabilities_for<T, S, F>(
    config: &ElasticConfig<S>,
    _rate_capabilities: F,
) -> Result<ElasticCapabilities, ElasticError>
where
    T: ElasticSample,
    S: HasPool<f32>,
    F: FnOnce(&ElasticConfig<S>) -> Result<ElasticCapabilities, ElasticError>,
{
    dispatch_backend!(
        config.backend(),
        backends::SignalsmithElastic::capabilities_for_sample::<T, S>(config),
        backends::BungeeElastic::capabilities_for_sample::<T, S>(config),
        _rate_capabilities(config),
        Ok(backends::IdentityElastic::capabilities_for_sample::<T, S>(
            config
        )),
    )
}

/// Prepares a selected engine using the selector's compiled backend set.
/// The caller owns construction of the rate-only resampling adapter.
/// # Errors
/// Returns a native preparation error or the supplied adapter's error.
pub fn build_engine_with<S, F>(
    config: ElasticConfig<S>,
    _rate_engine: F,
) -> Result<Box<dyn ElasticEngine>, ElasticError>
where
    S: HasPool<f32>,
    F: FnOnce(ElasticConfig<S>) -> Result<Box<dyn ElasticEngine>, ElasticError>,
{
    dispatch_backend!(
        config.backend(),
        backends::SignalsmithElastic::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine>),
        backends::BungeeElastic::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine>),
        _rate_engine(config),
        backends::IdentityElastic::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine>),
    )
}

/// Prepares a selected engine for sample element `T` using the compiled backend set.
/// # Errors
/// Returns [`ElasticError::UnsupportedSampleFormat`] in exact mode for incompatible
/// fixed-port backends, a native preparation error, or the supplied adapter's error.
pub fn build_engine_for<T, S, F>(
    config: ElasticConfig<S>,
    _rate_engine: F,
) -> Result<Box<dyn ElasticEngine<T>>, ElasticError>
where
    T: ElasticSample,
    S: HasPool<f32>,
    F: FnOnce(ElasticConfig<S>) -> Result<Box<dyn ElasticEngine<T>>, ElasticError>,
{
    dispatch_backend!(
        config.backend(),
        backends::AdaptedElastic::<backends::SignalsmithElastic, T>::prepare_with(
            config,
            backends::SignalsmithElastic::prepare,
        )
        .map(|engine| Box::new(engine) as Box<dyn ElasticEngine<T>>),
        backends::AdaptedElastic::<backends::BungeeElastic, T>::prepare_with(
            config,
            backends::BungeeElastic::prepare,
        )
        .map(|engine| Box::new(engine) as Box<dyn ElasticEngine<T>>),
        _rate_engine(config),
        backends::IdentityElastic::prepare_for::<T, S>(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine<T>>),
    )
}

#[cfg(all(test, feature = "stretch-glide"))]
mod tests {
    use kithara_test_utils::{bufpool::pools, kithara};

    use super::*;

    #[kithara::test]
    fn glide_dispatch_preserves_the_supplied_adapter_and_its_error() {
        let config = || {
            ElasticConfig::builder()
                .backend(StretchKind::Glide)
                .pools(pools())
                .sample_rate(48_000)
                .channels(2)
                .max_source_frames(64)
                .max_output_frames(64)
                .build()
                .expect("nonzero geometry and a valid rate envelope")
        };
        let error = ElasticError::EnginePreparation("supplied rate adapter");
        assert_eq!(
            backend_capabilities_with(&config(), |_| Err(error)),
            Err(ElasticError::EnginePreparation("supplied rate adapter")),
        );
        assert_eq!(
            build_engine_with(config(), |_| {
                Err(ElasticError::EnginePreparation("supplied rate engine"))
            })
            .err(),
            Some(ElasticError::EnginePreparation("supplied rate engine")),
        );
    }
}
