use std::io;

use kithara_platform::time::{Duration, Instant};
use reqwest::{StatusCode, header::HeaderMap};
use thiserror::Error;
use url::Url;

use super::TransferClient;

#[derive(Clone, Debug, derive_more::Display)]
#[display("{_0}")]
pub(crate) struct RedactedUrl(String);

impl RedactedUrl {
    pub(crate) fn new(url: &Url) -> Self {
        Self(format!(
            "{}{}",
            url.origin().ascii_serialization(),
            url.path()
        ))
    }

    pub(crate) fn label(label: &str) -> Self {
        Self(label.to_owned())
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Deadline {
    end: Instant,
}

impl Deadline {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            end: Instant::now() + timeout,
        }
    }

    pub(crate) fn remaining(self, url: &Url) -> Result<Duration, TransferError> {
        let remaining = self.end.saturating_duration_since(Instant::now());
        (!remaining.is_zero())
            .then_some(remaining)
            .ok_or_else(|| TransferError::Timeout {
                url: RedactedUrl::new(url),
            })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ResumePolicy {
    None,
    Verified,
    Validated,
}

#[derive(Debug, Error)]
pub(crate) enum TransferError {
    #[error("request for {url} failed: {source}")]
    Request {
        url: RedactedUrl,
        #[source]
        source: reqwest::Error,
    },
    #[error("reading response body for {url} failed: {source}")]
    Body {
        url: RedactedUrl,
        #[source]
        source: io::Error,
    },
    #[error("request for {url} returned HTTP {status}; refresh repository variable(s) {refresh}")]
    AuthStatus {
        url: RedactedUrl,
        status: StatusCode,
        refresh: String,
    },
    #[error("redirect ({status}) refused for {url}")]
    Redirect {
        url: RedactedUrl,
        status: StatusCode,
    },
    #[error("request for {url} returned HTTP {status}")]
    Status {
        url: RedactedUrl,
        status: StatusCode,
    },
    #[error("fixture hydration budget expired before {url}")]
    Timeout { url: RedactedUrl },
    #[error("{url}: answered {status} instead of resuming at byte {offset}")]
    Resume {
        url: RedactedUrl,
        offset: u64,
        status: StatusCode,
    },
    #[error("{url}: remote representation changed while transferring ({reason})")]
    Changed { url: RedactedUrl, reason: String },
    #[error("{url}: truncated transfer, expected {expected} bytes, received {received}")]
    Truncated {
        url: RedactedUrl,
        expected: u64,
        received: u64,
    },
}

pub(crate) trait TransferObserver {
    fn on_budget_expired(&self, _requests_started: u64, _retained_bytes: u64) {}
    fn on_request(&self, _sequence: u64, _offset: u64, _remaining: Duration) {}
    fn on_response_timeout(&self, _sequence: u64, _offset: u64) {}
    fn on_response_status(&self, _sequence: u64, _offset: u64, _status: StatusCode) {}
    fn on_body(&self, _sequence: u64, _offset: u64, _retained_bytes: usize, _complete: bool) {}
    fn on_failure(&self, _requests_started: u64, _retained_bytes: usize) {}
}

pub(crate) struct TransferRequest<'a> {
    pub(crate) client: &'a TransferClient,
    pub(crate) deadline: Deadline,
    pub(crate) headers: &'a HeaderMap,
    pub(crate) observer: Option<&'a dyn TransferObserver>,
    pub(crate) refresh: &'static [&'static str],
    pub(crate) resume: ResumePolicy,
    pub(crate) url: &'a Url,
}
