use reqwest::{
    StatusCode,
    blocking::Response,
    header::{CONTENT_LENGTH, CONTENT_RANGE, ETAG, HeaderName, LAST_MODIFIED},
};
use url::Url;

use super::{RedactedUrl, TransferError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ContentRange {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) total: u64,
}

impl ContentRange {
    pub(super) fn len(self) -> u64 {
        self.end - self.start + 1
    }
}

#[derive(Default)]
pub(super) struct TransferState {
    pub(super) bytes: Vec<u8>,
    pub(super) etag: Option<String>,
    pub(super) expected_total: Option<u64>,
    pub(super) last_modified: Option<String>,
    pub(super) requests_started: u64,
}

impl TransferState {
    pub(super) fn if_range_value(&self) -> Option<&str> {
        if let Some(etag) = &self.etag
            && !etag.starts_with("W/")
        {
            return Some(etag.as_str());
        }
        self.last_modified.as_deref()
    }

    pub(super) fn reset_body(&mut self) {
        self.bytes.clear();
        self.etag = None;
        self.expected_total = None;
        self.last_modified = None;
    }

    fn record_initial_validators(&mut self, response: &Response) {
        self.etag = header_string(response, ETAG);
        self.last_modified = header_string(response, LAST_MODIFIED);
    }

    fn check_validators(&self, response: &Response, url: &Url) -> Result<(), TransferError> {
        let resp_etag = header_string(response, ETAG);
        if let Some(prev) = &self.etag
            && resp_etag.as_deref() != Some(prev.as_str())
        {
            return Err(TransferError::Changed {
                url: RedactedUrl::new(url),
                reason: "ETag changed across transfer".to_owned(),
            });
        }
        let resp_modified = header_string(response, LAST_MODIFIED);
        if let Some(prev) = &self.last_modified
            && resp_modified.as_deref() != Some(prev.as_str())
        {
            return Err(TransferError::Changed {
                url: RedactedUrl::new(url),
                reason: "Last-Modified changed across transfer".to_owned(),
            });
        }
        Ok(())
    }
}

fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let spec = raw.trim().strip_prefix("bytes ")?;
    let (span, total_str) = spec.split_once('/')?;
    if total_str == "*" || span == "*" {
        return None;
    }
    let (start_str, end_str) = span.split_once('-')?;
    let start: u64 = start_str.parse().ok()?;
    let end: u64 = end_str.parse().ok()?;
    let total: u64 = total_str.parse().ok()?;
    (start <= end && end < total).then_some(ContentRange { start, end, total })
}

fn header_string(response: &Response, name: HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn resume_error(url: &Url, offset: u64, status: StatusCode) -> TransferError {
    TransferError::Resume {
        url: RedactedUrl::new(url),
        offset,
        status,
    }
}

fn parse_content_length(response: &Response, url: &Url) -> Result<Option<u64>, TransferError> {
    let Some(raw) = response.headers().get(CONTENT_LENGTH) else {
        return Ok(None);
    };
    let text = raw.to_str().map_err(|_| TransferError::Changed {
        url: RedactedUrl::new(url),
        reason: "non-ASCII Content-Length header".to_owned(),
    })?;
    let parsed = text
        .trim()
        .parse::<u64>()
        .map_err(|_| TransferError::Changed {
            url: RedactedUrl::new(url),
            reason: format!("invalid Content-Length `{text}`"),
        })?;
    Ok(Some(parsed))
}

pub(super) fn validate_status(
    response: &Response,
    url: &Url,
    refresh: &[&'static str],
) -> Result<(), TransferError> {
    let status = response.status();
    if status.is_redirection() {
        return Err(TransferError::Redirect {
            url: RedactedUrl::new(url),
            status,
        });
    }
    if status.is_success() {
        return Ok(());
    }
    if matches!(
        status,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::IM_A_TEAPOT
    ) && !refresh.is_empty()
    {
        return Err(TransferError::AuthStatus {
            url: RedactedUrl::new(url),
            status,
            refresh: refresh.join(", "),
        });
    }
    Err(TransferError::Status {
        url: RedactedUrl::new(url),
        status,
    })
}

fn parse_checked_content_range(
    response: &Response,
    url: &Url,
    offset: u64,
    content_length: Option<u64>,
) -> Result<ContentRange, TransferError> {
    let status = response.status();
    let Some(range) = header_string(response, CONTENT_RANGE).and_then(|s| parse_content_range(&s))
    else {
        return Err(resume_error(url, offset, status));
    };
    if range.start != offset || content_length.is_some_and(|cl| cl != range.len()) {
        return Err(resume_error(url, offset, status));
    }
    Ok(range)
}

pub(super) fn validate_initial_response(
    state: &mut TransferState,
    response: &Response,
    url: &Url,
) -> Result<Option<u64>, TransferError> {
    let content_length = parse_content_length(response, url)?;
    state.record_initial_validators(response);
    if response.status() == StatusCode::PARTIAL_CONTENT {
        let range = parse_checked_content_range(response, url, 0, content_length)?;
        state.expected_total = Some(range.total);
        return Ok(Some(range.len()));
    }
    state.expected_total = content_length;
    Ok(content_length)
}

pub(super) fn validate_resumed_response(
    state: &mut TransferState,
    response: &Response,
    url: &Url,
    offset: u64,
) -> Result<Option<u64>, TransferError> {
    state.check_validators(response, url)?;
    let content_length = parse_content_length(response, url)?;
    let status = response.status();
    if status == StatusCode::OK {
        if let (Some(prev), Some(cl)) = (state.expected_total, content_length)
            && prev != cl
        {
            return Err(TransferError::Changed {
                url: RedactedUrl::new(url),
                reason: format!("Content-Length changed from {prev} to {cl}"),
            });
        }
        return Err(resume_error(url, offset, status));
    }
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(resume_error(url, offset, status));
    }
    let range = parse_checked_content_range(response, url, offset, content_length)?;
    if let Some(prev) = state.expected_total
        && prev != range.total
    {
        return Err(TransferError::Changed {
            url: RedactedUrl::new(url),
            reason: format!("Content-Range total changed from {prev} to {}", range.total),
        });
    }
    state.expected_total = Some(range.total);
    Ok(Some(range.len()))
}
