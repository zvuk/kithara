/// What a native transport yields: the body stream, the refetch a resumed
/// body re-issues through, and whether a retained `content-encoding` still
/// describes the bytes.
#[cfg(not(target_arch = "wasm32"))]
mod target {
    use std::pin::Pin;

    use bytes::Bytes;
    use futures::{Stream, future::BoxFuture};

    use crate::{error::NetError, resumable::Resumed};

    /// HTTP response body after the transport's native decoding.
    ///
    /// Requires `Send` so the body can move between the workers of the
    /// multi-threaded tokio runtime.
    pub type HttpBody = Pin<Box<dyn Stream<Item = Result<Bytes, NetError>> + Send>>;

    /// Re-issue the fetch resuming from `consumed` absolute body bytes (the caller
    /// closes over the url/range/headers and the inner `Net`, mapping `consumed`
    /// onto `RangeSpec { start: orig_start + consumed, .. }`, and computes `skip`
    /// from the response status).
    pub(crate) type Refetch =
        Box<dyn Fn(u64) -> BoxFuture<'static, Result<Resumed, NetError>> + Send + Sync>;

    pub(crate) mod consts {
        /// Native backends decode the body themselves and drop the coding they
        /// removed, so a retained `content-encoding` marks a body still coded.
        pub(crate) const ENCODING_HEADER_TRACKS_BODY: bool = true;
    }
}

/// What the browser transport yields: the body stream, the refetch a resumed
/// body re-issues through, and whether a retained `content-encoding` still
/// describes the bytes.
#[cfg(target_arch = "wasm32")]
mod target {
    use std::pin::Pin;

    use bytes::Bytes;
    use futures::{Stream, future::LocalBoxFuture};

    use crate::{error::NetError, resumable::Resumed};

    /// HTTP response body after the transport's native decoding.
    ///
    /// Carries no `Send` bound: `JsValue`-based browser streams are `!Send`.
    pub type HttpBody = Pin<Box<dyn Stream<Item = Result<Bytes, NetError>>>>;

    /// Re-issue the fetch resuming from `consumed` absolute body bytes (the caller
    /// closes over the url/range/headers and the inner `Net`, mapping `consumed`
    /// onto `RangeSpec { start: orig_start + consumed, .. }`, and computes `skip`
    /// from the response status).
    pub(crate) type Refetch =
        Box<dyn Fn(u64) -> LocalBoxFuture<'static, Result<Resumed, NetError>>>;

    pub(crate) mod consts {
        /// The browser decodes the body and keeps the `content-encoding` header,
        /// so the header says nothing about the bytes the transport yields.
        pub(crate) const ENCODING_HEADER_TRACKS_BODY: bool = false;
    }
}

pub use target::HttpBody;
pub(crate) use target::{Refetch, consts};
