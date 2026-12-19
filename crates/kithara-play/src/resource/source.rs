use kithara_bufpool::HasPool;
use kithara_decode::DecodeError;
use kithara_source::ResolveError;
pub(super) use kithara_source::ResolvedSource;
pub use kithara_source::{ResourceSrc, SourceProtocol, SourceType};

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
        .map_err(decode_error)?;
    config.headers = resolved.headers;
    config.file_reservation = resolved.reservation;
    Ok(resolved.source)
}

pub(crate) fn decode_error(error: ResolveError) -> DecodeError {
    match error {
        ResolveError::InvalidData { detail } => DecodeError::InvalidData { detail },
        ResolveError::Io { source } => DecodeError::Io { source },
        ResolveError::Reservation(source) => DecodeError::backend(source),
    }
}

#[cfg(test)]
#[path = "source_contract_tests.rs"]
mod contract_tests;
