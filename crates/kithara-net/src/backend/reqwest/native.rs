use std::{future::Future, pin::Pin, task::Context};

use http::{HeaderValue, header::ACCEPT_ENCODING, request::Parts};

use self::client::ClientBuilder;
pub(super) use self::client::{BackendError, Client};
use crate::{
    metrics::ConnectionMetrics,
    types::{Compression, NetOptions, accept_encoding_value},
};

#[cfg(not(wreq_backend))]
mod client {
    pub(crate) use ::reqwest::{Client, ClientBuilder};

    use crate::types::NetOptions;

    pub(crate) type BackendError = ::reqwest::Error;

    /// Start the `client-reqwest` builder: pure-Rust TLS (`tls-rustls` /
    /// `tls-native`), no browser emulation.
    pub(crate) fn builder(options: &NetOptions) -> ClientBuilder {
        Client::builder().danger_accept_invalid_certs(options.is_insecure)
    }
}

#[cfg(wreq_backend)]
use super::wreq as client;

/// A native compression transform. Request code owns the exact header because
/// browser emulation may add one independently of the enabled decoders.
type ClientBuilderMod = fn(ClientBuilder) -> ClientBuilder;

/// Build the HTTP `Client` from the selected client's builder plus the pool,
/// cookie, connection-count, and compression knobs every native client shares.
///
/// No client-level `.read_timeout`: the idle/stall timeout is owned by the
/// resilient body (`resumable_body`), whose `sleep(inactivity_timeout)` routes
/// through `kithara_platform::time` and so collapses under `flash`. A
/// wall-clock client timer would double-own the stall and break simulation
/// determinism.
pub(super) fn build_client(
    options: &NetOptions,
    metrics: &ConnectionMetrics,
) -> Result<Client, BackendError> {
    let base = client::builder(options)
        .connector_layer(CountConnectionsLayer::new(metrics.clone()))
        .cookie_store(true)
        .pool_max_idle_per_host(options.pool_max_idle_per_host)
        .pool_idle_timeout(Some(options.pool_idle_timeout));
    apply_compression(base, options.compression).build()
}

fn apply_compression(builder: ClientBuilder, c: Compression) -> ClientBuilder {
    [
        (
            Compression::GZIP,
            ClientBuilder::no_gzip as ClientBuilderMod,
        ),
        (Compression::DEFLATE, ClientBuilder::no_deflate),
        (Compression::BROTLI, ClientBuilder::no_brotli),
        (Compression::ZSTD, ClientBuilder::no_zstd),
    ]
    .into_iter()
    .filter(|(flag, _)| !c.contains(*flag))
    .fold(builder, |b, (_, disable)| disable(b))
}

/// Native requests carry the configured `Accept-Encoding` unless the caller
/// set one.
pub(super) struct RequestPolicy {
    accept_encoding: HeaderValue,
}

impl RequestPolicy {
    pub(super) fn new(options: &NetOptions) -> Self {
        Self {
            accept_encoding: HeaderValue::try_from(accept_encoding_value(options.compression))
                .expect("BUG: accept-encoding joins static ASCII coding tokens"),
        }
    }

    pub(super) fn apply(&self, parts: &mut Parts) {
        parts
            .headers
            .entry(ACCEPT_ENCODING)
            .or_insert_with(|| self.accept_encoding.clone());
    }
}

#[derive(Clone)]
struct CountConnectionsLayer {
    metrics: ConnectionMetrics,
}

impl CountConnectionsLayer {
    const fn new(metrics: ConnectionMetrics) -> Self {
        Self { metrics }
    }
}

impl<S> tower_layer::Layer<S> for CountConnectionsLayer {
    type Service = CountConnections<S>;

    fn layer(&self, inner: S) -> Self::Service {
        CountConnections {
            inner,
            metrics: self.metrics.clone(),
        }
    }
}

#[derive(Clone)]
struct CountConnections<S> {
    metrics: ConnectionMetrics,
    inner: S,
}

impl<S, Request> tower_service::Service<Request> for CountConnections<S>
where
    S: tower_service::Service<Request>,
    S::Future: Send + 'static,
    S::Response: 'static,
    S::Error: 'static,
{
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;
    type Response = S::Response;

    fn call(&mut self, request: Request) -> Self::Future {
        let future = self.inner.call(request);
        let metrics = self.metrics.clone();
        Box::pin(async move {
            let result = future.await;
            if result.is_ok() {
                metrics.record_opened_connection();
            }
            result
        })
    }

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> std::task::Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }
}
