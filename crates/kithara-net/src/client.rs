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
    HttpBody,
    backend::{
        SelectedTransport,
        common::{normalize_head_headers, status_error},
    },
    error::{NetError, truncate_error_body},
    metrics::ConnectionMetrics,
    observe::Observer,
    platform::consts,
    range_response::{accepts_response_status, validate_range_response},
    resumable::{Refetch, Resumed, resumable_body},
    retry::{RawNet, RetryClient, RetryNet},
    transport::HttpTransport,
    types::{AcceptEncodingPolicy, Headers, NetOptions, RangeSpec, RetryPolicy},
};

async fn error_body(resp: Response<HttpBody>, inactivity: Duration) -> String {
    let body = timeout(inactivity, body_bytes(resp, inactivity))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    truncate_error_body(String::from_utf8_lossy(&body).into_owned(), "\u{2026}")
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

fn reject_undecoded_content_encoding(resp: &Response<HttpBody>, url: &Url) -> Result<(), NetError> {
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
            return Err(NetError::Decode(format!(
                "response body for {url} retained content-encoding: {value}"
            )));
        }
    }
    Ok(())
}

/// Extract response headers into our [`Headers`] type.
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
    /// Master-derived cancel, captured by the self-healing body so a re-fetch
    /// loop exits promptly on teardown. Same token the `RetryNet` retry loop uses.
    cancel: CancelToken,
    inner: Arc<dyn HttpTransport>,
    options: NetOptions,
}

impl RawHttp {
    /// Establish ONE body stream (no self-healing) for `range` (`None` = full
    /// GET). Shared by the first attempt and by the resume re-fetch — keeping
    /// it un-wrapped is what prevents the resilient wrapper recursing.
    async fn raw_body(
        &self,
        url: Url,
        range: Option<RangeSpec>,
        headers: Option<Headers>,
        accept_partial: bool,
        observer: Option<&Observer>,
    ) -> Result<crate::ByteStream, NetError> {
        let mut req = Self::request(
            Method::GET,
            &url,
            Bytes::new(),
            headers,
            AcceptEncodingPolicy::Identity,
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
            .send_checked(req, url.clone(), accept_partial, observer)
            .await?;
        Self::response_to_stream(resp, range.as_ref(), &url)
    }

    fn request(
        method: Method,
        url: &Url,
        body: Bytes,
        headers: Option<Headers>,
        encoding: AcceptEncodingPolicy,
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
        request
            .body(body)
            .map_err(|error| NetError::Network(error.to_string()))
    }

    fn response_to_stream(
        resp: Response<HttpBody>,
        range: Option<&RangeSpec>,
        url: &Url,
    ) -> Result<crate::ByteStream, NetError> {
        let headers = extract_headers(&resp);
        let partial = resp.status() == StatusCode::PARTIAL_CONTENT;
        validate_range_response(resp.status().as_u16(), range, &headers, url)?;
        let effective_url = resp.extensions().get::<Url>().cloned();
        let stream = resp.into_body();
        let mut response = crate::ByteStream::with_partial(headers, stream, partial);
        response.url = effective_url;
        Ok(response)
    }

    async fn send_checked(
        &self,
        req: Request<Bytes>,
        url: Url,
        accept_partial: bool,
        observer: Option<&Observer>,
    ) -> Result<Response<HttpBody>, NetError> {
        let started = Instant::now();
        let resp = self.send_idle_bounded(req).await?;
        let status = resp.status();
        if let Some(observer) = observer {
            observer.0.first_byte(
                started.elapsed(),
                status.as_u16(),
                status == StatusCode::PARTIAL_CONTENT,
            );
        }

        let ok = accepts_response_status(status.as_u16(), accept_partial);
        if !ok {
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

        if consts::ENCODING_HEADER_TRACKS_BODY {
            reject_undecoded_content_encoding(&resp, &url)?;
        }

        Ok(resp)
    }

    async fn send_idle_bounded(&self, req: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        timeout(self.options.inactivity_timeout, self.inner.open(req))
            .await
            .map_err(|_| NetError::Timeout)?
    }

    /// Wrap a freshly-established body in the self-healing stream: on a stall
    /// (no chunk within `inactivity_timeout`) or transient body error it
    /// re-fetches `bytes=base_start+consumed-end` up to the retry policy, then
    /// surfaces a terminal error. A resume is always a partial (206) request.
    ///
    /// On a `206` response the body already starts at the requested offset (skip 0); on `200` the
    /// server ignored the Range and resent from the start, so the already-consumed prefix is
    /// dropped.
    fn wrap_resumable(
        &self,
        first: crate::ByteStream,
        url: Url,
        base_start: u64,
        end: Option<u64>,
        headers: Option<Headers>,
        observer: Option<&Observer>,
    ) -> crate::ByteStream {
        let out_headers = first.headers.clone();
        let effective_url = first.url.clone();
        let partial = first.is_partial();
        let me = self.clone();
        let resource = url.clone();
        let observer = observer.cloned();
        let refetch_observer = observer.clone();
        let (resume_base, resume_end) = if partial {
            (base_start, end)
        } else {
            (0, None)
        };
        let refetch: Refetch = Box::new(move |consumed| {
            let me = me.clone();
            let url = url.clone();
            let headers = headers.clone();
            let observer = refetch_observer.clone();
            let abs = resume_base.saturating_add(consumed);
            let resume = RangeSpec::new(abs, resume_end);
            Box::pin(async move {
                let stream = me
                    .raw_body(url, Some(resume), headers, true, observer.as_ref())
                    .await?;
                let skip = if stream.is_partial() { 0 } else { abs };
                Ok(Resumed { stream, skip })
            })
        });
        let body = resumable_body(
            first,
            refetch,
            resource,
            self.options.inactivity_timeout,
            self.options.retry_policy,
            self.cancel.clone(),
            observer,
        );
        let mut response = crate::ByteStream::with_partial(out_headers, body, partial);
        response.url = effective_url;
        response
    }
}

/// Production HTTP client used across the workspace. Runs every
/// [`Net`](crate::Net) method (`head`/`get_bytes`/`post_bytes`/`get_range`/`stream`)
/// through [`RetryNet`]'s retry loop over a raw `Client`, honouring
/// `options.retry_policy`: retryable errors (TLS-close, timeout,
/// 5xx, IO) are re-issued with exponential backoff; non-retryable
/// errors (HTTP 4xx, cancellation) propagate immediately.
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
    /// consumer-crate's cancel tree — typically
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
    ) -> Result<Bytes, NetError> {
        let req = Self::request(
            Method::GET,
            &url,
            Bytes::new(),
            headers,
            AcceptEncodingPolicy::Configured,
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
    ) -> Result<crate::ByteStream, NetError> {
        let first = self
            .raw_body(
                url.clone(),
                Some(range.clone()),
                headers.clone(),
                true,
                observer,
            )
            .await?;
        Ok(self.wrap_resumable(first, url, range.start, range.end, headers, observer))
    }

    async fn head(
        &self,
        url: Url,
        headers: Option<Headers>,
        observer: Option<&Observer>,
    ) -> Result<Headers, NetError> {
        let req = Self::request(
            Method::HEAD,
            &url,
            Bytes::new(),
            headers,
            AcceptEncodingPolicy::Identity,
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
    ) -> Result<Bytes, NetError> {
        let req = Self::request(
            Method::POST,
            &url,
            body,
            headers,
            AcceptEncodingPolicy::Configured,
        )?;
        let resp = self.send_checked(req, url, false, observer).await?;
        body_bytes(resp, self.options.inactivity_timeout).await
    }

    /// Issues a full GET; a resume re-fetches `bytes=consumed-` from base offset 0.
    async fn stream(
        &self,
        url: Url,
        headers: Option<Headers>,
        observer: Option<&Observer>,
    ) -> Result<crate::ByteStream, NetError> {
        let first = self
            .raw_body(url.clone(), None, headers.clone(), false, observer)
            .await?;
        Ok(self.wrap_resumable(first, url, 0, None, headers, observer))
    }
}
