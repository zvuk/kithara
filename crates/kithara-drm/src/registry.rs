use std::{collections::HashMap, fmt};

use bytes::Bytes;
use kithara_platform::sync::Arc;
use url::Url;

pub type KeyProcessResult = Result<Bytes, crate::DrmError>;
pub type KeyProcessor = Arc<dyn Fn(Bytes) -> KeyProcessResult + Send + Sync>;
pub type KeyRequestFactory = Arc<dyn Fn() -> KeyRequest + Send + Sync>;

#[non_exhaustive]
pub struct KeyRequest {
    pub headers: HashMap<String, String>,
    pub processor: KeyProcessor,
}

impl KeyRequest {
    #[must_use]
    pub fn new(headers: HashMap<String, String>, processor: KeyProcessor) -> Self {
        Self { headers, processor }
    }
}

/// Final wire request prepared by a [`KeyRequestResolver`].
///
/// The URL and headers can contain authentication material, so the
/// [`Debug`](fmt::Debug) implementation redacts those fields.
#[non_exhaustive]
pub struct PreparedKeyRequest {
    pub headers: HashMap<String, String>,
    pub processor: KeyProcessor,
    /// Verified provider name from the resolver that prepared this request.
    pub provider: Option<String>,
    pub url: Url,
}

impl fmt::Debug for PreparedKeyRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedKeyRequest")
            .field("url", &"<redacted>")
            .field("headers", &"<redacted>")
            .field("processor", &"<redacted>")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}

impl PreparedKeyRequest {
    #[must_use]
    pub fn new(url: Url, headers: HashMap<String, String>, processor: KeyProcessor) -> Self {
        Self {
            headers,
            processor,
            provider: None,
            url,
        }
    }

    /// Attach the verified provider name that prepared this request.
    ///
    /// An empty name stays absent so callers cannot invent a provider.
    #[must_use]
    pub fn with_provider<P: Into<String>>(mut self, provider: P) -> Self {
        let provider = provider.into();
        self.provider = (!provider.is_empty()).then_some(provider);
        self
    }
}

/// Prepares a wire request or declines a key URL for the plain AES-128 path.
/// A result must pair fresh request-local material with its processor.
pub trait KeyRequestResolver: Send + Sync {
    fn prepare(&self, key_url: &Url) -> Option<PreparedKeyRequest>;
}

/// Ordered registry of key-request resolvers.
///
/// Resolvers are consulted in registration order. The first resolver that
/// prepares a request wins.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct KeyProcessorRegistry {
    resolvers: Vec<Arc<dyn KeyRequestResolver>>,
}

impl fmt::Debug for KeyProcessorRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyProcessorRegistry")
            .field("resolver_count", &self.resolvers.len())
            .finish_non_exhaustive()
    }
}

impl KeyProcessorRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.resolvers.is_empty()
    }

    #[must_use]
    pub fn prepare(&self, key_url: &Url) -> Option<PreparedKeyRequest> {
        self.resolvers
            .iter()
            .find_map(|resolver| resolver.prepare(key_url))
    }

    pub fn register(&mut self, resolver: Arc<dyn KeyRequestResolver>) -> &mut Self {
        self.resolvers.push(resolver);
        self
    }
}
