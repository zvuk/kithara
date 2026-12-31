use kithara_events::EventBus;
use kithara_net::{HttpClient, NetError, Observer};
use kithara_platform::{CancelGroup, sync::Arc, tokio};
use kithara_test_utils::kithara;
use tracing::warn;

use super::observer::RequestObserver;
use crate::{
    RequestId, RequestMethod,
    cmd::FetchCmd,
    logging::{RedactedNetError, RedactedUrl},
    peer::ResponseTarget,
    response::{BodyStream, FetchResponse},
};

pub(crate) struct RequestContext<'a> {
    client: &'a HttpClient,
    cancel: &'a CancelGroup,
    bus: Option<&'a EventBus>,
    request_id: RequestId,
}

impl<'a> RequestContext<'a> {
    pub(crate) const fn new(
        client: &'a HttpClient,
        cancel: &'a CancelGroup,
        request_id: RequestId,
        bus: Option<&'a EventBus>,
    ) -> Self {
        Self {
            client,
            cancel,
            bus,
            request_id,
        }
    }

    /// Establish an HTTP connection and return a [`FetchResponse`].
    #[kithara::probe(request_id = self.request_id)]
    pub(crate) async fn establish(
        self,
        cmd: FetchCmd,
        target: &ResponseTarget,
    ) -> Result<FetchResponse, NetError> {
        let Self {
            client,
            cancel,
            request_id,
            bus,
        } = self;
        let FetchCmd {
            method,
            retry_policy,
            url,
            range,
            headers,
            validator,
            max_bytes,
            ..
        } = cmd;

        if tracing::enabled!(tracing::Level::TRACE) {
            let names: Vec<&str> = headers
                .as_ref()
                .map_or_else(Default::default, |h| h.iter().map(|(k, _)| k).collect());
            tracing::trace!(
                url = %RedactedUrl::new(&url),
                ?method,
                ?range,
                header_names = ?names,
                "fetch: outgoing FetchCmd"
            );
        }

        let client =
            retry_policy.map_or_else(|| client.clone(), |policy| client.with_retry_policy(policy));
        let client = client.with_observer(
            bus.cloned()
                .map(|bus| Observer(Arc::new(RequestObserver { bus, request_id }))),
        );

        if method == RequestMethod::Head {
            let resp_headers = tokio::select! {
                () = cancel.cancelled() => return Err(NetError::Cancelled),
                r = client.head(url, headers) => r?,
            };
            return Ok(FetchResponse {
                headers: resp_headers,
                url: None,
                body: BodyStream::empty(),
            });
        }

        let needs_interval = !matches!(target, ResponseTarget::Streaming)
            && range.as_ref().is_some_and(|range| range.start > 0);
        let fetch_url = url.clone();
        let fetch = async {
            match range {
                Some(range) => client.get_range(url, range, headers).await,
                None => client.stream(url, headers).await,
            }
        };
        let byte_stream = tokio::select! {
            () = cancel.cancelled() => return Err(NetError::Cancelled),
            r = fetch => r?,
        };

        if needs_interval && byte_stream.headers.get("content-range").is_none() {
            return Err(NetError::Decode(
                "cannot return a suffix with full response headers".to_owned(),
            ));
        }

        if let Some(validate) = validator
            && let Err(e) = validate(&byte_stream.headers)
        {
            warn!(
                url = %RedactedUrl::new(&fetch_url),
                error = %RedactedNetError::new(&e),
                "fetch rejected by response validator"
            );
            return Err(e);
        }

        if let Some(limit) = max_bytes
            && let Some(declared) = byte_stream
                .headers
                .get("content-length")
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|declared| *declared > limit)
        {
            return Err(NetError::TooLarge {
                bytes: declared,
                limit,
            });
        }

        let resp_headers = byte_stream.headers.clone();
        let effective_url = byte_stream.url.clone();
        let body = BodyStream::wrap_http(byte_stream, cancel.clone(), max_bytes);
        Ok(FetchResponse {
            body,
            headers: resp_headers,
            url: effective_url,
        })
    }
}
