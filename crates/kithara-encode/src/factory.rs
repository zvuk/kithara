use kithara_bufpool::{HasPool, PoolRegion};
use kithara_stream::AudioCodec;

use crate::{
    error::EncodeResult,
    types::{BytesEncodeRequest, EncodedBytes, EncodedTrack, PackagedEncodeRequest},
};

/// The finite encoders of the target: every request reaches the offline backends.
#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use kithara_bufpool::{HasPool, PoolRegion};
    use kithara_stream::AudioCodec;

    use crate::{
        error::{EncodeError, EncodeResult},
        offline::OfflineEncoder,
        types::{BytesEncodeRequest, EncodedBytes, EncodedTrack, PackagedEncodeRequest},
    };

    pub(super) fn encode_bytes(request: &BytesEncodeRequest<'_>) -> EncodeResult<EncodedBytes> {
        OfflineEncoder::encode_bytes(request)
    }

    pub(super) fn encode_packaged<S>(
        pools: &PoolRegion<S>,
        request: &PackagedEncodeRequest<'_>,
    ) -> EncodeResult<EncodedTrack>
    where
        S: HasPool<u8> + HasPool<f32>,
    {
        let codec = request
            .media_info
            .codec
            .ok_or(EncodeError::InvalidMediaInfo("codec"))?;
        OfflineEncoder::packaged_frame_samples(codec)?;
        OfflineEncoder::encode_packaged(pools, request)
    }

    pub(super) fn frame_samples(codec: AudioCodec) -> EncodeResult<usize> {
        OfflineEncoder::packaged_frame_samples(codec)
    }
}

/// The finite encoders of the target: the browser has no encoder backend, so
/// every request is refused.
#[cfg(target_arch = "wasm32")]
mod platform {
    use kithara_bufpool::{HasPool, PoolRegion};
    use kithara_stream::AudioCodec;

    use crate::{
        error::{EncodeError, EncodeResult},
        types::{BytesEncodeRequest, EncodedBytes, EncodedTrack, PackagedEncodeRequest},
    };

    pub(super) fn encode_bytes(request: &BytesEncodeRequest<'_>) -> EncodeResult<EncodedBytes> {
        let _ = request;
        Err(unsupported())
    }

    pub(super) fn encode_packaged<S>(
        pools: &PoolRegion<S>,
        request: &PackagedEncodeRequest<'_>,
    ) -> EncodeResult<EncodedTrack>
    where
        S: HasPool<u8> + HasPool<f32>,
    {
        let _ = (pools, request);
        Err(unsupported())
    }

    pub(super) fn frame_samples(codec: AudioCodec) -> EncodeResult<usize> {
        let _ = codec;
        Err(unsupported())
    }

    fn unsupported() -> EncodeError {
        EncodeError::InvalidInput("encoding is not supported on wasm32".to_owned())
    }
}

/// Entry point for encoded outputs with runtime codec selection.
pub struct EncoderFactory;

impl EncoderFactory {
    /// Encode a finite PCM source into complete encoded bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when the target codec/backend rejects the request.
    pub fn encode_bytes(request: &BytesEncodeRequest<'_>) -> EncodeResult<EncodedBytes> {
        platform::encode_bytes(request)
    }

    /// Encode a finite PCM source into packaged access units for downstream muxing.
    ///
    /// # Errors
    ///
    /// Returns an error when `request.media_info.codec` is missing or the codec/backend
    /// rejects the request.
    pub fn encode_packaged<S>(
        pools: &PoolRegion<S>,
        request: &PackagedEncodeRequest<'_>,
    ) -> EncodeResult<EncodedTrack>
    where
        S: HasPool<u8> + HasPool<f32>,
    {
        platform::encode_packaged(pools, request)
    }

    /// Return the natural frame size for packaged encoding of `codec`.
    ///
    /// # Errors
    ///
    /// Returns an error when the codec does not support packaged encoding.
    pub fn frame_samples(codec: AudioCodec) -> EncodeResult<usize> {
        platform::frame_samples(codec)
    }
}

#[cfg(all(test, not(target_arch = "wasm32"), feature = "ffmpeg"))]
mod tests {
    use kithara_stream::AudioCodec;
    use kithara_test_utils::kithara;

    use super::EncoderFactory;
    use crate::EncodeError;

    #[kithara::test]
    #[case::aac(AudioCodec::AacLc, 1024)]
    #[case::flac(AudioCodec::Flac, 4608)]
    fn frame_samples_match_runtime_contract(#[case] codec: AudioCodec, #[case] expected: usize) {
        let frame_samples = EncoderFactory::frame_samples(codec)
            .expect("BUG: codec is in the supported set for this test case");
        assert_eq!(frame_samples, expected);
    }

    #[kithara::test]
    fn frame_samples_reject_unknown_packaged_codec() {
        let error = EncoderFactory::frame_samples(AudioCodec::Mp3)
            .expect_err("BUG: Mp3 is unsupported for packaged encoding");
        assert!(matches!(
            error,
            EncodeError::UnsupportedCodec(AudioCodec::Mp3)
        ));
    }
}
