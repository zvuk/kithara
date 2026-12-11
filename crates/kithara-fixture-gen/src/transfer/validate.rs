use reqwest::{
    Response, StatusCode,
    header::{CONTENT_LENGTH, CONTENT_RANGE, ETAG, HeaderName, HeaderValue, LAST_MODIFIED},
};
use url::Url;

use super::{RedactedUrl, ResumePolicy, TransferError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ContentRange {
    start: u64,
    end: u64,
    total: u64,
}

impl ContentRange {
    fn len(self) -> u64 {
        self.end - self.start + 1
    }
}

pub(super) enum ResumedResponse {
    Expected(Option<u64>),
    RestartFromZero,
}

#[derive(Default)]
pub(super) struct TransferState {
    pub(super) bytes: Vec<u8>,
    pub(super) etag: Option<HeaderValue>,
    pub(super) expected_total: Option<u64>,
    pub(super) final_url: Option<Url>,
    pub(super) last_modified: Option<HeaderValue>,
    pub(super) requests_started: u64,
}

fn is_strong_etag(raw: &[u8]) -> bool {
    raw.strip_prefix(b"\"")
        .and_then(|rest| rest.strip_suffix(b"\""))
        .is_some_and(|inner| {
            inner
                .iter()
                .all(|&byte| byte == b'!' || (b'#'..=b'~').contains(&byte) || byte >= 0x80)
        })
}

impl TransferState {
    pub(super) fn can_resume(&self, policy: ResumePolicy) -> bool {
        match policy {
            ResumePolicy::None => false,
            ResumePolicy::Verified => true,
            ResumePolicy::Validated => self.strong_etag().is_some(),
        }
    }

    fn check_validators(
        &self,
        response: &Response,
        url: &Url,
        policy: ResumePolicy,
    ) -> Result<(), TransferError> {
        if let Some(prev_url) = &self.final_url
            && response.url() != prev_url
        {
            return Err(TransferError::Changed {
                url: RedactedUrl::new(url),
                reason: "redirect target URL changed across transfer".to_owned(),
            });
        }
        let resp_etag = single_header_value(response, ETAG);
        if let Some(prev) = &self.etag
            && resp_etag.as_ref() != Some(prev)
        {
            return Err(TransferError::Changed {
                url: RedactedUrl::new(url),
                reason: "ETag changed across transfer".to_owned(),
            });
        }
        if policy != ResumePolicy::Validated && self.strong_etag().is_none() {
            let resp_modified = single_header_value(response, LAST_MODIFIED);
            if let Some(prev) = &self.last_modified
                && resp_modified.as_ref() != Some(prev)
            {
                return Err(TransferError::Changed {
                    url: RedactedUrl::new(url),
                    reason: "Last-Modified changed across transfer".to_owned(),
                });
            }
        }
        Ok(())
    }

    pub(super) fn if_range_value(&self, policy: ResumePolicy) -> Option<HeaderValue> {
        match policy {
            ResumePolicy::None => None,
            ResumePolicy::Validated => self.strong_etag().cloned(),
            ResumePolicy::Verified => self
                .strong_etag()
                .or_else(|| {
                    self.etag
                        .is_none()
                        .then_some(self.last_modified.as_ref())
                        .flatten()
                })
                .cloned(),
        }
    }

    fn record_initial_validators(&mut self, response: &Response) {
        self.final_url = Some(response.url().clone());
        self.etag = single_header_value(response, ETAG);
        self.last_modified = single_header_value(response, LAST_MODIFIED);
    }

    pub(super) fn reset_body(&mut self) {
        self.bytes.clear();
        self.etag = None;
        self.expected_total = None;
        self.final_url = None;
        self.last_modified = None;
    }

    fn strong_etag(&self) -> Option<&HeaderValue> {
        self.etag
            .as_ref()
            .filter(|etag| is_strong_etag(etag.as_bytes()))
    }
}

fn parse_ascii_u64(raw: &str) -> Option<u64> {
    (!raw.is_empty() && raw.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| raw.parse().ok())
        .flatten()
}

fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let spec = raw.trim().strip_prefix("bytes ")?;
    let (span, total_str) = spec.split_once('/')?;
    let (start_str, end_str) = span.split_once('-')?;
    let start = parse_ascii_u64(start_str)?;
    let end = parse_ascii_u64(end_str)?;
    let total = parse_ascii_u64(total_str)?;
    (start <= end && end < total).then_some(ContentRange { start, end, total })
}

fn trim_ows(mut bytes: &[u8]) -> &[u8] {
    while let Some((b' ' | b'\t', rest)) = bytes.split_first() {
        bytes = rest;
    }
    while let Some((b' ' | b'\t', rest)) = bytes.split_last() {
        bytes = rest;
    }
    bytes
}

fn single_header_value(response: &Response, name: HeaderName) -> Option<HeaderValue> {
    let mut values = response.headers().get_all(name).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    HeaderValue::from_bytes(trim_ows(first.as_bytes())).ok()
}

fn resume_error(url: &Url, offset: u64, status: StatusCode) -> TransferError {
    TransferError::Resume {
        url: RedactedUrl::new(url),
        offset,
        status,
    }
}

fn parse_content_length(response: &Response, url: &Url) -> Result<Option<u64>, TransferError> {
    let mut values = response.headers().get_all(CONTENT_LENGTH).iter();
    let Some(raw) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(TransferError::Changed {
            url: RedactedUrl::new(url),
            reason: "duplicate Content-Length header".to_owned(),
        });
    }
    let text = raw.to_str().map_err(|_| TransferError::Changed {
        url: RedactedUrl::new(url),
        reason: "non-ASCII Content-Length header".to_owned(),
    })?;
    let parsed = parse_ascii_u64(text.trim()).ok_or_else(|| TransferError::Changed {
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
    let Some(range) = single_header_value(response, CONTENT_RANGE)
        .and_then(|value| value.to_str().ok().and_then(parse_content_range))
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

fn validate_strict_resumed(
    state: &mut TransferState,
    response: &Response,
    url: &Url,
    offset: u64,
    policy: ResumePolicy,
) -> Result<Option<u64>, TransferError> {
    state.check_validators(response, url, policy)?;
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

pub(super) fn validate_resumed_response(
    state: &mut TransferState,
    response: &Response,
    url: &Url,
    offset: u64,
    policy: ResumePolicy,
) -> Result<ResumedResponse, TransferError> {
    if policy == ResumePolicy::Validated {
        if response.status() == StatusCode::OK {
            state.reset_body();
            return validate_initial_response(state, response, url).map(ResumedResponse::Expected);
        }
        return match validate_strict_resumed(state, response, url, offset, policy) {
            Ok(expected) => Ok(ResumedResponse::Expected(expected)),
            Err(TransferError::Changed { .. } | TransferError::Resume { .. }) => {
                state.reset_body();
                Ok(ResumedResponse::RestartFromZero)
            }
            Err(other) => Err(other),
        };
    }
    validate_strict_resumed(state, response, url, offset, policy).map(ResumedResponse::Expected)
}
