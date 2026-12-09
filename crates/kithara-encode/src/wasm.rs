use kithara_bufpool::{HasPool, PoolRegion};
use kithara_stream::AudioCodec;

use crate::{
    BytesEncodeRequest, EncodeError, EncodeResult, EncodedBytes, EncodedTrack,
    PackagedEncodeRequest,
};

/// Finite encoding has no wasm32 backend: every request is rejected.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OfflineEncoder;

impl OfflineEncoder {
    pub(crate) fn encode_bytes(_request: &BytesEncodeRequest<'_>) -> EncodeResult<EncodedBytes> {
        Err(unsupported())
    }

    pub(crate) fn encode_packaged<S>(
        _pools: &PoolRegion<S>,
        _request: &PackagedEncodeRequest<'_>,
    ) -> EncodeResult<EncodedTrack>
    where
        S: HasPool<u8> + HasPool<f32>,
    {
        Err(unsupported())
    }

    pub(crate) fn packaged_frame_samples(_codec: AudioCodec) -> EncodeResult<usize> {
        Err(unsupported())
    }
}

fn unsupported() -> EncodeError {
    EncodeError::InvalidInput("encoding is not supported on wasm32".to_owned())
}
