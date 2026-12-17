use async_trait::async_trait;
use bytes::Bytes;
use futures::TryStreamExt;
use http::{Method, Request, Response};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::CancelToken;

use super::{Client, RequestPolicy, build_client};
use crate::{
    HttpBody, HttpTransport, NetError, NetOptions, metrics::ConnectionMetrics,
    transport::external_body,
};

mod kithara {
    pub(crate) use kithara_test_macros::flash;
}

pub(crate) struct Transport {
    client: Client,
    policy: RequestPolicy,
}

impl Transport {
    pub(crate) fn new<S>(
        options: &NetOptions,
        _pools: PoolRegion<S>,
        _cancel: CancelToken,
        metrics: &ConnectionMetrics,
    ) -> Self
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        Self {
            client: build_client(options, metrics)
                .expect("BUG: HTTP client builder with our defaults cannot fail"),
            policy: RequestPolicy::new(options),
        }
    }

    #[kithara::flash(io)]
    async fn send(&self, request: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        let (mut parts, body) = request.into_parts();
        self.policy.apply(&mut parts);
        let has_body = parts.method == Method::POST || !body.is_empty();
        let mut request = self.client.request(parts.method, parts.uri.to_string());
        for (name, value) in &parts.headers {
            request = request.header(name, value);
        }
        if has_body {
            request = request.body(body);
        }
        let response = request.send().await.map_err(NetError::from)?;
        #[cfg(wreq_backend)]
        let effective_url = url::Url::parse(&response.uri().to_string())
            .map_err(|error| NetError::Network(error.to_string()))?;
        #[cfg(not(wreq_backend))]
        let effective_url = response.url().clone();
        let mut head = Response::builder()
            .status(response.status())
            .extension(effective_url);
        for (name, value) in response.headers() {
            head = head.header(name, value);
        }
        let body = external_body(Box::pin(response.bytes_stream().map_err(NetError::from)));
        head.body(body)
            .map_err(|error| NetError::Network(error.to_string()))
    }
}

#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
impl HttpTransport for Transport {
    async fn open(&self, request: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        self.send(request).await
    }
}
