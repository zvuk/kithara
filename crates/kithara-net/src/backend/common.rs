use std::num::NonZeroU16;

use url::Url;

use crate::{ContentRange, error::NetError, types::Headers};

pub(crate) fn status_error(
    url: Url,
    status: u16,
    body: String,
    retry_after_secs: Option<u64>,
) -> NetError {
    match NonZeroU16::new(status) {
        Some(status) => NetError::Status {
            status,
            url: Some(Box::new(url)),
            body: Some(body),
            retry_after_secs,
        },
        None => NetError::Network(format!("unexpected zero HTTP status for {url}")),
    }
}

pub(crate) fn normalize_head_headers(mut headers: Headers) -> Headers {
    if headers.get("content-length").is_none()
        && let Some(raw) = headers.get("content-range")
        && let Ok(range) = raw.parse::<ContentRange>()
        && let Some(total) = range.total()
    {
        headers.insert("content-length", total.to_string());
    }
    headers
}
