use kithara_bufpool::HasPool;
use kithara_stretch::{
    BackendCapabilities, ElasticCapabilities, ElasticConfig, ElasticEngine, ElasticError,
    backend_capabilities_with, build_engine_with,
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
    backend_capabilities_with(config, VarispeedElastic::capabilities_for)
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
        VarispeedElastic::prepare(config).map(|engine| Box::new(engine) as Box<dyn ElasticEngine>)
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
        VarispeedElastic::prepare(config).map(|engine| Box::new(engine) as Box<dyn ElasticEngine>)
    } else {
        build_engine(config)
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
