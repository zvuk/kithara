use kithara_bufpool::HasPool;

use crate::{
    ElasticCapabilities, ElasticConfig, ElasticEngine, ElasticError, StretchKind, backends,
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

/// Reports the capabilities of the selected exact-span engine without
/// allocating its scratch buffers when static geometry suffices.
///
/// # Errors
/// Returns [`ElasticError`] when the config cannot prepare the selected
/// engine.
pub fn backend_capabilities<S>(
    config: &ElasticConfig<S>,
) -> Result<ElasticCapabilities, ElasticError>
where
    S: HasPool<f32>,
{
    dispatch_backend!(
        config.backend(),
        crate::native::SignalsmithElastic::capabilities_for(config),
        crate::native::BungeeElastic::prepare_from_config(config)
            .map(|engine| engine.capabilities()),
        backends::VarispeedElastic::capabilities_for(config),
        Ok(backends::IdentityElastic::capabilities_for(config)),
    )
}

/// Prepares the selected exact-span engine.
///
/// # Errors
/// Returns [`ElasticError`] when the config cannot prepare the selected
/// engine.
pub fn build_engine<S>(config: ElasticConfig<S>) -> Result<Box<dyn ElasticEngine>, ElasticError>
where
    S: HasPool<f32>,
{
    dispatch_backend!(
        config.backend(),
        crate::native::SignalsmithElastic::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine>),
        crate::native::BungeeElastic::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine>),
        backends::VarispeedElastic::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine>),
        backends::IdentityElastic::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine>),
    )
}

/// Prepares the exact-span engine used when pitch follows transport.
/// A selected backend without rate support preserves unity spans.
///
/// # Errors
/// Returns [`ElasticError`] when the configured shape cannot be prepared.
pub fn build_varispeed_engine<S>(
    config: ElasticConfig<S>,
) -> Result<Box<dyn ElasticEngine>, ElasticError>
where
    S: HasPool<f32>,
{
    match config.backend() {
        #[cfg(feature = "stretch-identity")]
        StretchKind::Identity => build_engine(config),
        #[cfg(any(
            feature = "stretch-signalsmith",
            feature = "stretch-bungee",
            feature = "stretch-glide"
        ))]
        _ => backends::VarispeedElastic::prepare(config)
            .map(|engine| Box::new(engine) as Box<dyn ElasticEngine>),
    }
}

#[cfg(test)]
mod tests {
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
                backend_capabilities(&cfg(kind)).expect("capabilities"),
                build_engine(cfg(kind)).expect("engine").capabilities(),
            );
        }
    }
}
