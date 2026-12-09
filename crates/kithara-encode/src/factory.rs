use kithara_bufpool::{HasPool, PoolRegion};
use kithara_stream::AudioCodec;

use crate::{
    OfflineEncoder,
    error::EncodeResult,
    types::{BytesEncodeRequest, EncodedBytes, EncodedTrack, PackagedEncodeRequest},
};

/// Entry point for encoded outputs with runtime codec selection.
pub struct EncoderFactory;

impl EncoderFactory {
    /// Encode a finite PCM source into complete encoded bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when the target codec/backend rejects the request.
    pub fn encode_bytes(request: &BytesEncodeRequest<'_>) -> EncodeResult<EncodedBytes> {
        OfflineEncoder::encode_bytes(request)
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
        OfflineEncoder::encode_packaged(pools, request)
    }

    /// Return the natural frame size for packaged encoding of `codec`.
    ///
    /// # Errors
    ///
    /// Returns an error when the codec does not support packaged encoding.
    pub fn frame_samples(codec: AudioCodec) -> EncodeResult<usize> {
        OfflineEncoder::packaged_frame_samples(codec)
    }
}

#[cfg(test)]
#[cfg(not(target_arch = "wasm32"))]
#[cfg(feature = "ffmpeg")]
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
