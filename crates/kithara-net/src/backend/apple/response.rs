use bytes::Bytes;
use kithara_apple::foundation::{
    ns::{NSData, NSError, NSInteger, NSURLResponse},
    urlsession::{self, ResponseParts},
};

use crate::{
    backend::pooled::{ByteBuffers, pooled_bytes},
    error::NetError,
    types::{AcceptEncodingPolicy, Headers},
};

pub(in crate::backend::apple) mod consts {
    use super::NSInteger;

    pub(in crate::backend::apple) const HTTP_PARTIAL_CONTENT: u16 = 206;
    pub(super) const URL_ERROR_CANCELLED: NSInteger = -999;
    pub(super) const URL_ERROR_TIMED_OUT: NSInteger = -1001;
    pub(super) const URL_ERROR_CANNOT_DECODE_RAW_DATA: NSInteger = -1015;
    pub(super) const URL_ERROR_CANNOT_DECODE_CONTENT_DATA: NSInteger = -1016;
}

pub(super) type HttpResponseParts = (Option<u16>, Headers);

pub(super) struct StreamHead {
    pub(super) headers: Headers,
    pub(super) status: Option<u16>,
    pub(super) url: Option<url::Url>,
}

pub(super) fn http_parts(
    response: &NSURLResponse,
    accept_encoding: AcceptEncodingPolicy,
) -> Option<HttpResponseParts> {
    urlsession::response_parts(response)
        .map(|parts| headers_from_response_parts(parts, accept_encoding))
}

pub(super) fn copy_data(data: &NSData, buffers: &ByteBuffers) -> Result<Bytes, NetError> {
    let len = data.len();
    if len == 0 {
        return Ok(Bytes::new());
    }

    let mut bytes = buffers
        .get_with_len(len)
        .map_err(|error| NetError::Network(error.to_string()))?;
    bytes.copy_from_slice(urlsession::data_bytes(data));
    Ok(pooled_bytes(bytes))
}

pub(super) fn error_from_nserror(error: &NSError) -> NetError {
    if error.code() == consts::URL_ERROR_CANCELLED {
        return NetError::Cancelled;
    }
    if error.code() == consts::URL_ERROR_TIMED_OUT {
        return NetError::Timeout;
    }
    let domain = error.domain().to_string();
    let detail = format!(
        "{} (domain={domain}, code={})",
        error.localizedDescription(),
        error.code()
    );
    if domain == "NSURLErrorDomain"
        && matches!(
            error.code(),
            consts::URL_ERROR_CANNOT_DECODE_RAW_DATA | consts::URL_ERROR_CANNOT_DECODE_CONTENT_DATA
        )
    {
        return NetError::Decode(format!("HTTP content-encoding decoding failed: {detail}"));
    }
    NetError::Network(detail)
}

fn headers_from_response_parts(
    parts: ResponseParts,
    accept_encoding: AcceptEncodingPolicy,
) -> HttpResponseParts {
    let (status, pairs) = parts.into();
    let is_decoded =
        accept_encoding == AcceptEncodingPolicy::Configured && has_content_encoding(&pairs);
    let mut headers = Headers::default();
    for (key, value) in pairs {
        if is_decoded
            && (key.eq_ignore_ascii_case("content-encoding")
                || key.eq_ignore_ascii_case("content-length"))
        {
            continue;
        }
        headers.insert(key, value);
    }
    (status, headers)
}

fn has_content_encoding(pairs: &[(String, String)]) -> bool {
    pairs
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case("content-encoding"))
}

#[cfg(test)]
mod tests {
    use kithara_apple::foundation::ns::{NSError, NSInteger, NSString};
    use kithara_test_utils::kithara;

    use super::{consts, error_from_nserror, has_content_encoding};
    use crate::NetError;

    mod domain {
        pub(super) const POSIX: &str = "NSPOSIXErrorDomain";
        pub(super) const URL: &str = "NSURLErrorDomain";
    }

    #[kithara::test(platform = apple, native)]
    fn content_encoding_detection_is_ascii_case_insensitive() {
        let pairs = [("CoNtEnT-EnCoDiNg".to_string(), "identity, GZIP".to_string())];

        assert!(has_content_encoding(&pairs));
    }

    #[kithara::test(platform = apple, native)]
    #[case::url_raw_decode(domain::URL, consts::URL_ERROR_CANNOT_DECODE_RAW_DATA, true)]
    #[case::url_content_decode(domain::URL, consts::URL_ERROR_CANNOT_DECODE_CONTENT_DATA, true)]
    #[case::posix_raw_code(domain::POSIX, consts::URL_ERROR_CANNOT_DECODE_RAW_DATA, false)]
    #[case::posix_content_code(domain::POSIX, consts::URL_ERROR_CANNOT_DECODE_CONTENT_DATA, false)]
    fn nserror_decode_classification_is_scoped_to_url_domain(
        #[case] domain: &str,
        #[case] code: NSInteger,
        #[case] expect_decode: bool,
    ) {
        let error = NSError::new(code, &NSString::from_str(domain));
        let net_error = error_from_nserror(&error);
        let code_text = code.to_string();

        if expect_decode {
            assert!(
                matches!(&net_error, NetError::Decode(detail)
                    if detail.contains(domain) && detail.contains(&code_text)),
                "expected Decode error for {domain}/{code}, got {net_error:?}"
            );
        } else {
            assert!(
                matches!(&net_error, NetError::Network(detail)
                    if detail.contains(domain) && detail.contains(&code_text)),
                "expected Network error for {domain}/{code}, got {net_error:?}"
            );
        }
    }
}
