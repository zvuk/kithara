use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::StreamExt;
use http::{
    Method, Request, Response, StatusCode,
    header::{InvalidHeaderValue, RETRY_AFTER},
};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::{
    CancelToken,
    sync::Arc,
    time::{Duration, Instant, SystemTime, timeout},
};
use url::{Position, Url};

use crate::{
    ByteStream, HttpBody,
    backend::{
        SelectedTransport,
        common::{normalize_head_headers, status_error},
    },
    error::{NetError, truncate_error_body},
    metrics::ConnectionMetrics,
    observe::Observer,
    platform::{Refetch, consts},
    range_response::ResponseRange,
    resumable::resumable_body,
    retry::{RawNet, RetryClient, RetryNet},
    transport::HttpTransport,
    types::{AcceptEncodingPolicy, Headers, NetOptions, RangeSpec, RetryPolicy},
};

#[derive(Clone, Copy)]
pub(crate) struct FreshSession;

async fn error_body(resp: Response<HttpBody>, inactivity: Duration) -> String {
    const SAMPLE_BYTES: usize = 1024;
    timeout(inactivity, async move {
        let mut stream = resp.into_body().take(SAMPLE_BYTES);
        let mut sample = BytesMut::with_capacity(SAMPLE_BYTES);
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else {
                return String::new();
            };
            let remaining = SAMPLE_BYTES - sample.len();
            sample.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
            if sample.len() == SAMPLE_BYTES {
                break;
            }
        }
        let suffix = if sample.len() == SAMPLE_BYTES {
            "\u{2026} (sample only) "
        } else {
            "\u{2026}"
        };
        truncate_error_body(String::from_utf8_lossy(&sample).into_owned(), suffix)
    })
    .await
    .unwrap_or_default()
}

async fn body_bytes(resp: Response<HttpBody>, inactivity: Duration) -> Result<Bytes, NetError> {
    let mut stream = resp.into_body();
    let mut buf = BytesMut::new();
    while let Some(chunk) = timeout(inactivity, stream.next())
        .await
        .map_err(|_| NetError::Timeout)?
    {
        buf.extend_from_slice(&chunk?);
    }
    Ok(buf.freeze())
}

fn normalize_content_encoding(resp: &mut Response<HttpBody>, url: &Url) -> Result<(), NetError> {
    let mut decoded = false;
    for value in resp.headers().get_all("content-encoding") {
        let value = value.to_str().map_err(|error| {
            NetError::Decode(format!(
                "invalid content-encoding header for {url}: {error}"
            ))
        })?;
        if value
            .split(',')
            .map(str::trim)
            .any(|coding| !coding.eq_ignore_ascii_case("identity"))
        {
            if consts::ENCODING_HEADER_TRACKS_BODY || resp.status() == StatusCode::PARTIAL_CONTENT {
                return Err(NetError::Decode(format!(
                    "response body for {url} retained content-encoding: {value}"
                )));
            }
            decoded = true;
            break;
        }
    }
    if decoded {
        resp.headers_mut().remove("content-length");
        resp.headers_mut().remove("content-encoding");
    }
    Ok(())
}

fn extract_headers(resp: &Response<HttpBody>) -> Headers {
    let mut headers = Headers::default();
    let str_pairs = resp
        .headers()
        .iter()
        .filter_map(|(name, value)| value.to_str().ok().map(|v| (name.as_str(), v)));
    for (name, value) in str_pairs {
        headers.insert(name, value);
    }
    headers
}

/// Raw HTTP policy owner over one transport resource. Lives
/// behind [`HttpClient`]'s [`RetryNet`] decorator through [`RawNet`].
#[derive(Clone)]
pub struct RawHttp {
    cancel: CancelToken,
    inner: Arc<dyn HttpTransport>,
    options: NetOptions,
}

impl RawHttp {
    async fn raw_body(
        &self,
        url: Url,
        range: Option<RangeSpec>,
        headers: Option<Headers>,
        fresh_session: bool,
        observer: Option<&Observer>,
    ) -> Result<ByteStream, NetError> {
        let mut req = Self::request(
            Method::GET,
            &url,
            Bytes::new(),
            headers,
            AcceptEncodingPolicy::Identity,
            fresh_session,
        )?;
        if let Some(range) = &range {
            req.headers_mut().insert(
                "range",
                range
                    .to_string()
                    .parse()
                    .map_err(|error: InvalidHeaderValue| NetError::Network(error.to_string()))?,
            );
        }
        let resp = self
            .send_checked(req, url.clone(), range.is_some(), observer)
            .await?;
        Self::response_to_stream(resp, range, &url)
    }

    fn request(
        method: Method,
        url: &Url,
        body: Bytes,
        headers: Option<Headers>,
        encoding: AcceptEncodingPolicy,
        fresh_session: bool,
    ) -> Result<Request<Bytes>, NetError> {
        let mut request = Request::builder()
            .method(method)
            .uri(&url[..Position::AfterQuery]);
        if let Some(headers) = headers {
            for (name, value) in headers
                .iter()
                .filter(|(name, _)| !name.eq_ignore_ascii_case("accept-encoding"))
            {
                request = request.header(name, value);
            }
        }
        if encoding == AcceptEncodingPolicy::Identity {
            request = request.header("Accept-Encoding", "identity");
        }
        let mut request = request
            .body(body)
            .map_err(|error| NetError::Network(error.to_string()))?;
        if fresh_session {
            request.extensions_mut().insert(FreshSession);
        }
        Ok(request)
    }

    fn response_to_stream(
        mut resp: Response<HttpBody>,
        range: Option<RangeSpec>,
        url: &Url,
    ) -> Result<ByteStream, NetError> {
        // CORS can expose the encoded length and hide the coding of a decoded Fetch body.
        if !consts::ENCODING_HEADER_TRACKS_BODY
            && resp.status() == StatusCode::OK
            && !resp.headers().contains_key("content-encoding")
        {
            resp.headers_mut().remove("content-length");
        }
        let headers = extract_headers(&resp);
        let response = ResponseRange::describe(resp.status(), range, &headers, url)?;
        Ok(ByteStream {
            headers,
            url: resp.extensions().get::<Url>().cloned(),
            inner: resp.into_body(),
            response,
        })
    }

    async fn send_checked(
        &self,
        req: Request<Bytes>,
        url: Url,
        accept_partial: bool,
        observer: Option<&Observer>,
    ) -> Result<Response<HttpBody>, NetError> {
        let started = Instant::now();
        let mut resp = self.send_idle_bounded(req).await?;
        let status = resp.status();
        if let Some(observer) = observer {
            observer.0.first_byte(
                started.elapsed(),
                status.as_u16(),
                status == StatusCode::PARTIAL_CONTENT,
            );
        }

        if !status.is_success() || (!accept_partial && status == StatusCode::PARTIAL_CONTENT) {
            let retry_after_secs = NetError::retry_after_for_status(
                status.as_u16(),
                resp.headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok()),
                SystemTime::now(),
            );
            let body = error_body(resp, self.options.inactivity_timeout).await;
            return Err(status_error(url, status.as_u16(), body, retry_after_secs));
        }

        normalize_content_encoding(&mut resp, &url)?;

        Ok(resp)
    }

    async fn send_idle_bounded(&self, req: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        timeout(self.options.inactivity_timeout, self.inner.open(req))
            .await
            .map_err(|_| NetError::Timeout)?
    }

    fn wrap_resumable(
        &self,
        first: ByteStream,
        url: Url,
        headers: Option<Headers>,
        observer: Option<&Observer>,
    ) -> ByteStream {
        let me = self.clone();
        let resource = url.clone();
        let observer = observer.cloned();
        let refetch_observer = observer.clone();
        let refetch: Refetch = Box::new(move |range| {
            let me = me.clone();
            let url = url.clone();
            let headers = headers.clone();
            let observer = refetch_observer.clone();
            Box::pin(async move {
                me.raw_body(url, Some(range), headers, true, observer.as_ref())
                    .await
            })
        });
        resumable_body(
            first,
            refetch,
            resource,
            self.options.inactivity_timeout,
            self.options.retry_policy,
            self.cancel.clone(),
            observer,
        )
    }
}

/// Production HTTP client used across the workspace. Runs every
/// [`Net`](crate::Net) method (`head`/`get_bytes`/`post_bytes`/`get_range`/`stream`)
/// through [`RetryNet`] over a raw `Client`, following `options.retry_policy`.
/// Retryable errors (TLS-close, timeout, 5xx, IO) retry with exponential
/// backoff. Non-retryable errors (HTTP 4xx, cancellation) return immediately.
pub type HttpClient = RetryClient<RawHttp>;

impl std::fmt::Debug for RetryClient<RawHttp> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("options", self.options())
            .finish()
    }
}

impl RetryClient<RawHttp> {
    /// Build an HTTP client rooted on `cancel`. The `RetryNet` retry
    /// loop aborts pending retries when that token is
    /// cancelled. Callers MUST pass a token that lives in the
    /// consumer-crate's cancel tree - typically
    /// `master_cancel.child()` derived at the consumer-crate top
    /// (`App`, `Queue`, FFI player). The workspace cancel hierarchy
    /// forbids orphan tokens in production code.
    ///
    /// # Panics
    ///
    /// Panics if the HTTP `Client` builder fails to build.
    #[must_use]
    pub fn new<S>(options: NetOptions, pools: PoolRegion<S>, cancel: CancelToken) -> Self
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        let connection_metrics = ConnectionMetrics::default();
        let transport =
            SelectedTransport::new(&options, pools, cancel.clone(), &connection_metrics);
        let mut client = Self::new_with_transport(options, transport, cancel);
        client.connection_metrics = connection_metrics;
        client
    }

    /// Build a client over an owned transport, sharing it with derived handles.
    /// The client applies the same inactivity, validation, retry and cancellation policies
    /// as it does to built-in transports.
    #[must_use]
    pub fn new_with_transport<T: HttpTransport + 'static>(
        options: NetOptions,
        transport: T,
        cancel: CancelToken,
    ) -> Self {
        let retry_policy = options.retry_policy;
        let raw = RawHttp {
            inner: Arc::new(transport),
            options,
            cancel: cancel.clone(),
        };
        Self {
            net: Arc::new(RetryNet::new(raw, retry_policy, cancel)),
            connection_metrics: ConnectionMetrics::default(),
            observer: None,
        }
    }

    fn with_options(&self, options: NetOptions) -> Self {
        let current = self.net.inner();
        let raw = RawHttp {
            inner: current.inner.clone(),
            options,
            cancel: current.cancel.clone(),
        };
        let retry_policy = raw.options.retry_policy;
        let net = Arc::new(RetryNet::new(raw, retry_policy, current.cancel.clone()));
        Self {
            net,
            connection_metrics: self.connection_metrics.clone(),
            observer: self.observer.clone(),
        }
    }

    /// Returns a handle with a different retry policy, sharing the HTTP
    /// transport and connection pool with this client.
    #[must_use]
    pub fn with_retry_policy(&self, retry_policy: RetryPolicy) -> Self {
        let mut options = self.options().clone();
        options.retry_policy = retry_policy;
        self.with_options(options)
    }

    delegate::delegate! {
        to self.net.inner() {
            #[must_use]
            #[field(&options)]
            pub fn options(&self) -> &NetOptions;
        }
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl RawNet for RawHttp {
    async fn get_bytes(
        &self,
        url: Url,
        headers: Option<Headers>,
        observer: Option<&Observer>,
        fresh_session: bool,
    ) -> Result<Bytes, NetError> {
        let req = Self::request(
            Method::GET,
            &url,
            Bytes::new(),
            headers,
            AcceptEncodingPolicy::Configured,
            fresh_session,
        )?;
        let resp = self.send_checked(req, url, false, observer).await?;
        body_bytes(resp, self.options.inactivity_timeout).await
    }

    async fn get_range(
        &self,
        url: Url,
        range: RangeSpec,
        headers: Option<Headers>,
        observer: Option<&Observer>,
        fresh_session: bool,
    ) -> Result<ByteStream, NetError> {
        let first = self
            .raw_body(
                url.clone(),
                Some(range),
                headers.clone(),
                fresh_session,
                observer,
            )
            .await?;
        Ok(self.wrap_resumable(first, url, headers, observer))
    }

    async fn head(
        &self,
        url: Url,
        headers: Option<Headers>,
        observer: Option<&Observer>,
        fresh_session: bool,
    ) -> Result<Headers, NetError> {
        let req = Self::request(
            Method::HEAD,
            &url,
            Bytes::new(),
            headers,
            AcceptEncodingPolicy::Identity,
            fresh_session,
        )?;
        let resp = self.send_checked(req, url, true, observer).await?;
        let out = normalize_head_headers(extract_headers(&resp));
        body_bytes(resp, self.options.inactivity_timeout).await?;
        Ok(out)
    }

    async fn post_bytes(
        &self,
        url: Url,
        body: Bytes,
        headers: Option<Headers>,
        observer: Option<&Observer>,
        fresh_session: bool,
    ) -> Result<Bytes, NetError> {
        let req = Self::request(
            Method::POST,
            &url,
            body,
            headers,
            AcceptEncodingPolicy::Configured,
            fresh_session,
        )?;
        let resp = self.send_checked(req, url, false, observer).await?;
        body_bytes(resp, self.options.inactivity_timeout).await
    }

    async fn stream(
        &self,
        url: Url,
        headers: Option<Headers>,
        observer: Option<&Observer>,
        fresh_session: bool,
    ) -> Result<ByteStream, NetError> {
        let first = self
            .raw_body(url.clone(), None, headers.clone(), fresh_session, observer)
            .await?;
        Ok(self.wrap_resumable(first, url, headers, observer))
    }
}

#[cfg(test)]
mod tests {
    use std::task::Poll;

    use bytes::Bytes;
    use futures::stream;
    use http::Response;
    use kithara_platform::time::Duration;
    use kithara_test_utils::kithara;

    use super::error_body;
    use crate::HttpBody;

    #[kithara::test(tokio)]
    async fn status_diagnostics_stop_before_the_next_body_poll() {
        let mut chunks = [
            Bytes::from_static(b"\xc3"),
            Bytes::from_static(b"\xa9"),
            Bytes::from(vec![b'x'; 64 * 1024]),
        ]
        .into_iter();
        let body: HttpBody = Box::pin(stream::poll_fn(move |_| {
            let chunk = chunks.next().expect("read past diagnostic sample");
            Poll::Ready(Some(Ok(chunk)))
        }));
        let text = error_body(Response::new(body), Duration::from_secs(1)).await;
        assert!(text.starts_with(&format!("é{}", "x".repeat(199))));
        assert!(text.contains("sample only"));
        assert!(text.len() < 300);
    }
}
