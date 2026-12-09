pub(crate) use ::reqwest::Client;
use http::{
    HeaderValue, Method,
    header::{ACCEPT_ENCODING, RANGE},
    request::Parts,
};

use crate::{metrics::ConnectionMetrics, types::NetOptions};

pub(crate) type BackendError = ::reqwest::Error;

pub(crate) fn build_client(
    _options: &NetOptions,
    _metrics: &ConnectionMetrics,
) -> Result<Client, BackendError> {
    Client::builder().build()
}

/// Browser requests leave content coding to the browser and probe metadata
/// with a one-byte ranged `GET` in place of `HEAD`.
pub(super) struct RequestPolicy {
    head_probe_range: HeaderValue,
}

impl RequestPolicy {
    pub(super) const fn new(_options: &NetOptions) -> Self {
        Self {
            head_probe_range: HeaderValue::from_static("bytes=0-0"),
        }
    }

    pub(super) fn apply(&self, parts: &mut Parts) {
        if parts.method == Method::HEAD {
            parts.method = Method::GET;
            parts.headers.insert(RANGE, self.head_probe_range.clone());
        }
        parts.headers.remove(ACCEPT_ENCODING);
    }
}
