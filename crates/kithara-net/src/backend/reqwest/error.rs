use std::{fmt::Write, num::NonZeroU16};

use url::Url;

use super::BackendError;
use crate::error::NetError;

impl From<BackendError> for NetError {
    /// Non-status reqwest errors (connect, body-EOF, decode) stay retryable so an early stream
    /// close can resume; a fatal `Decode` here is reserved for a local sink write failure.
    fn from(e: BackendError) -> Self {
        if e.is_timeout() {
            return Self::Timeout;
        }
        e.status()
            .and_then(|s| NonZeroU16::new(s.as_u16()))
            .map_or_else(
                || Self::Network(error_chain(&e)),
                |status| Self::Status {
                    status,
                    url: error_url(&e).map(Box::new),
                    body: None,
                    retry_after_secs: None,
                },
            )
    }
}

#[cfg(wreq_backend)]
fn error_url(error: &BackendError) -> Option<Url> {
    let uri = error.uri()?.to_string();
    Url::parse(&uri).ok()
}

#[cfg(not(wreq_backend))]
fn error_url(error: &BackendError) -> Option<Url> {
    error.url().cloned()
}

fn error_chain(e: &BackendError) -> String {
    let mut msg = e.to_string();
    let mut current: &dyn std::error::Error = e;
    while let Some(source) = current.source() {
        let _ = write!(msg, ": {source}");
        current = source;
    }
    msg
}
