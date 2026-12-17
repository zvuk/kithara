use kithara_net::Headers;
use url::Url;

/// URL issuance and direct byte access are selected before an operation.
/// An error resolving a URL must never select direct access as a fallback.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StreamAccess {
    #[default]
    Url,
    Direct,
}

/// Request data for the shared HTTP/HLS transfer and cache pipeline.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedStream {
    pub url: Url,
    pub headers: Headers,
    /// Opaque account/owner discriminator for isolating cached media across accounts.
    pub cache_scope: Option<String>,
}

/// Bytes supplied by a provider that cannot issue media URLs.
/// Playback integration is independent of URL resolution.
pub type DirectStream = Box<dyn std::io::Read + Send>;
