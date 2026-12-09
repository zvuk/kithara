#[cfg(not(feature = "ffmpeg"))]
use crate::EncodeError;
use crate::{BytesEncodeRequest, EncodeResult, EncodedBytes};

pub(crate) fn encode(request: &BytesEncodeRequest<'_>) -> EncodeResult<EncodedBytes> {
    #[cfg(feature = "monkeys-audio")]
    if request.target == crate::BytesEncodeTarget::Ape {
        return crate::native::ape::encode(request);
    }
    #[cfg(feature = "ffmpeg")]
    {
        crate::native::ffmpeg::bytes::encode_bytes_audio(request)
    }

    #[cfg(not(feature = "ffmpeg"))]
    {
        let _ = request;
        Err(EncodeError::InvalidInput(
            "byte encoding needs the `ffmpeg` feature".to_owned(),
        ))
    }
}
