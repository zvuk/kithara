use std::{
    pin::Pin,
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::Stream;
use kithara_platform::maybe_send::{MaybeSend, MaybeSync};
use url::Url;

#[cfg(not(target_arch = "wasm32"))]
mod kithara {
    pub(crate) use kithara_test_macros::mock;
}

pub use crate::platform::HttpBody;
use crate::{
    error::NetError,
    range_response::ResponseRange,
    types::{Headers, RangeSpec},
};

/// A byte stream with the original GET headers and the effective URL.
/// If the server ignores a range, the body starts at the requested offset.
/// The headers still describe the full representation.
pub struct ByteStream {
    pub headers: Headers,
    pub url: Option<Url>,
    pub(crate) inner: HttpBody,
    pub(crate) response: ResponseRange,
}

impl ByteStream {
    #[must_use]
    pub fn new(headers: Headers, inner: HttpBody) -> Self {
        let response = ResponseRange::whole(&headers);
        Self {
            headers,
            url: None,
            inner,
            response,
        }
    }

    #[must_use = "the wrapper is consumed; dropping the stream discards the response body"]
    pub fn into_inner(self) -> HttpBody {
        self.inner
    }

    /// True if the server returned a partial response.
    #[must_use]
    pub const fn is_partial(&self) -> bool {
        self.response.span.is_some()
    }

    pub(crate) const fn prefix_len(&self) -> u64 {
        if self.is_partial() {
            0
        } else {
            self.response.resume.start
        }
    }
}

impl Stream for ByteStream {
    type Item = Result<Bytes, NetError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().inner.as_mut().poll_next(cx)
    }
}

/// HTTP networking trait.
///
/// Single definition for both native and wasm32 targets.
/// On native: `MaybeSend` = `Send`, `MaybeSync` = `Sync`, futures are `Send`.
/// On wasm32: `MaybeSend`/`MaybeSync` are blanket-implemented (no-op), futures are `!Send`.
#[cfg_attr(not(target_arch = "wasm32"), kithara::mock(api = NetMock))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
pub trait Net: MaybeSend + MaybeSync {
    async fn get_bytes(&self, url: Url, headers: Option<Headers>) -> Result<Bytes, NetError>;

    async fn get_range(
        &self,
        url: Url,
        range: RangeSpec,
        headers: Option<Headers>,
    ) -> Result<ByteStream, NetError>;

    /// Run a HEAD request.
    ///
    /// This is intended for lightweight metadata probes (for example `Content-Length`,
    /// `Accept-Ranges`, `Content-Type`). Implementations must return response headers.
    async fn head(&self, url: Url, headers: Option<Headers>) -> Result<Headers, NetError>;

    async fn post_bytes(
        &self,
        url: Url,
        body: Bytes,
        headers: Option<Headers>,
    ) -> Result<Bytes, NetError>;

    async fn stream(&self, url: Url, headers: Option<Headers>) -> Result<ByteStream, NetError>;
}
