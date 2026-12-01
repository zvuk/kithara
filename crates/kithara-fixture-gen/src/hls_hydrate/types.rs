use kithara_platform::time::Duration;
use reqwest::{StatusCode, header::HeaderMap};
use thiserror::Error;
use url::{Origin, Url};

use crate::{
    store,
    transfer::{RedactedUrl, TransferError},
};

pub(super) type Cipher = (Url, [u8; 16]);
pub(super) type Part = (Url, Option<Cipher>);
type KeyProcessor = Box<dyn Fn(Vec<u8>) -> Result<Vec<u8>, String> + Send + Sync>;

pub(crate) struct KeyPolicy {
    pub(crate) allowed_origin: Origin,
    pub(crate) headers: HeaderMap,
    pub(crate) processor: KeyProcessor,
}

pub(crate) struct Options {
    pub(crate) refresh: &'static [&'static str],
    pub(crate) stall: Duration,
    pub(crate) timeout: Duration,
    pub(crate) key: Option<KeyPolicy>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Kind {
    Key,
    Media,
    Playlist,
}

impl Kind {
    pub(super) fn content_type(self, url: &Url) -> &'static str {
        match (self, self.extension(url)) {
            (Self::Playlist, _) => "application/vnd.apple.mpegurl",
            (Self::Media, "aac") => "audio/aac",
            (Self::Media, "m4s" | "mp4" | "m4a") => "audio/mp4",
            (Self::Media, "ts") => "video/mp2t",
            (Self::Key | Self::Media, _) => "application/octet-stream",
        }
    }

    pub(super) fn extension(self, url: &Url) -> &str {
        match self {
            Self::Key => "key",
            Self::Playlist => "m3u8",
            Self::Media => url
                .path_segments()
                .and_then(Iterator::last)
                .and_then(|name| name.rsplit_once('.').map(|(_, ext)| ext))
                .filter(|ext| !ext.is_empty())
                .unwrap_or("bin"),
        }
    }
}

pub(super) fn route(url: &Url, kind: Kind) -> String {
    format!(
        "/hls/{}.{}",
        store::asset_id("route", url.as_str()),
        kind.extension(url)
    )
}

#[derive(Debug, Error)]
pub(crate) enum HydrateError {
    #[error("request for {url} failed: {source}")]
    Request {
        url: RedactedUrl,
        #[source]
        source: reqwest::Error,
    },
    #[error("reading response body for {url} failed: {source}")]
    Body {
        url: RedactedUrl,
        #[source]
        source: std::io::Error,
    },
    #[error("request for {url} returned HTTP {status}; refresh repository variable(s) {refresh}")]
    AuthStatus {
        url: RedactedUrl,
        status: StatusCode,
        refresh: String,
    },
    #[error("key request for {url} returned unexpected redirect HTTP {status}")]
    KeyRedirect {
        url: RedactedUrl,
        status: StatusCode,
    },
    #[error("key request for {url} rejected: expected origin {expected}")]
    KeyOrigin { url: RedactedUrl, expected: String },
    #[error("request for {url} returned HTTP {status}")]
    Status {
        url: RedactedUrl,
        status: StatusCode,
    },
    #[error("fixture hydration budget expired before {url}")]
    Timeout { url: RedactedUrl },
    #[error("{url}: remote representation changed while transferring ({reason})")]
    Changed { url: RedactedUrl, reason: String },
    #[error("{url}: truncated transfer, expected {expected} bytes, received {received}")]
    Truncated {
        url: RedactedUrl,
        expected: u64,
        received: u64,
    },
    #[error("invalid master playlist {url}")]
    Master {
        url: RedactedUrl,
        #[source]
        source: hls_m3u8::Error,
    },
    #[error("invalid media playlist {url}")]
    MediaPlaylist {
        url: RedactedUrl,
        #[source]
        source: hls_m3u8::Error,
    },
    #[error("playlist {url} is not UTF-8: {source}")]
    Utf8 {
        url: RedactedUrl,
        #[source]
        source: std::str::Utf8Error,
    },
    #[error("HLS fixture is not VOD: {url}")]
    NotVod { url: RedactedUrl },
    #[error("unsupported SAMPLE-AES encryption in {url}")]
    SampleAes { url: RedactedUrl },
    #[error("cannot resolve URI from {base}: {source}")]
    Resolve {
        base: RedactedUrl,
        #[source]
        source: url::ParseError,
    },
    #[error("one HLS URI was used as both {first:?} and {second:?}: {url}")]
    ConflictingKind {
        url: RedactedUrl,
        first: Kind,
        second: Kind,
    },
    #[error("{url}: answered {status} instead of resuming at byte {offset}")]
    Resume {
        url: RedactedUrl,
        offset: u64,
        status: StatusCode,
    },
    #[error("one HLS resource was referenced with conflicting ciphers: {url}")]
    ConflictingCipher { url: RedactedUrl },
    #[error("encrypted EXT-X-MAP requires an explicit IV per RFC 8216: {url}")]
    MissingMapIv { url: RedactedUrl },
    #[error("plain HLS bundle does not support EXT-X-BYTERANGE: {url}")]
    UnsupportedPlainByteRange { url: RedactedUrl },
    #[error("DRM bundle manifest is missing referenced resource `{route}`")]
    MissingResource { route: String },
    #[error("key processing failed for {url}: {reason}")]
    Key { url: RedactedUrl, reason: String },
    #[error("AES-128 key from {url} has {actual} bytes, expected 16")]
    KeyLength { url: RedactedUrl, actual: usize },
    #[error("master playlist {url} names no variant stream")]
    NoVariant { url: RedactedUrl },
    #[error("cannot decrypt {url}: {reason}")]
    Decrypt { url: RedactedUrl, reason: String },
    #[error("cannot build bounded HLS downloader: {0}")]
    Pool(#[from] rayon::ThreadPoolBuildError),
    #[error("cannot store HLS resource: {0}")]
    Store(#[from] std::io::Error),
    #[error("cannot encode HLS bundle manifest: {0}")]
    Manifest(#[from] toml::ser::Error),
    #[error("cannot parse DRM bundle manifest: {0}")]
    ManifestParse(#[from] toml::de::Error),
}

impl From<TransferError> for HydrateError {
    fn from(error: TransferError) -> Self {
        match error {
            TransferError::Request { url, source } => Self::Request { url, source },
            TransferError::Body { url, source } => Self::Body { url, source },
            TransferError::AuthStatus {
                url,
                status,
                refresh,
            } => Self::AuthStatus {
                url,
                status,
                refresh,
            },
            TransferError::Redirect { url, status } => Self::KeyRedirect { url, status },
            TransferError::Status { url, status } => Self::Status { url, status },
            TransferError::Timeout { url } => Self::Timeout { url },
            TransferError::Resume {
                url,
                offset,
                status,
            } => Self::Resume {
                url,
                offset,
                status,
            },
            TransferError::Changed { url, reason } => Self::Changed { url, reason },
            TransferError::Truncated {
                url,
                expected,
                received,
            } => Self::Truncated {
                url,
                expected,
                received,
            },
        }
    }
}
