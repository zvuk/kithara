use kithara_net::Headers;
use url::Url;

use super::BodyStream;

/// Response from a fetch — headers available immediately, body as
/// async stream.
#[derive(derive_more::Debug)]
pub struct FetchResponse {
    /// Body as an async byte stream.
    #[debug(skip)]
    pub body: BodyStream,
    /// HTTP response headers.
    pub headers: Headers,
    /// Effective URL after redirects.
    pub url: Option<Url>,
}
