use kithara_bufpool::HasPool;
use kithara_decode::DecodeError;
pub use kithara_source::{ResolvedSource, ResourceSrc, SourceProtocol, SourceType};

use super::ResourceConfig;

pub(crate) async fn resolve_source<S, B: Default + Send + Sync>(
    config: &mut ResourceConfig<S, B>,
) -> Result<ResolvedSource, DecodeError>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let (file, _) = config.build_file_stream_config(None);
    let resolved = kithara_source::resolve_source(file)
        .await
        .map_err(|error| match error {
            kithara_source::ResolveError::InvalidData { detail } => DecodeError::InvalidData { detail },
            kithara_source::ResolveError::Io { source } => DecodeError::Io { source },
            kithara_source::ResolveError::Reservation(source) => DecodeError::backend(source),
        })?;
    config.headers = resolved.headers;
    config.file_reservation = resolved.reservation;
    Ok(resolved.source)
}

#[cfg(test)]
#[path = "source_contract_tests.rs"]
mod contract_tests;
