#![forbid(unsafe_code)]

use kithara_stream::SourceError;
use thiserror::Error;

/// Safe facts from a registered DRM key request that failed authentication.
///
/// The key request records provider identity, HTTP status, and whether
/// `X-Auth-Token` and `X-SP-ZV` were present. Secret values stay out.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RegisteredKeyAuth {
    /// Whether the registered request carried a non-empty `X-Auth-Token`.
    pub auth_token: bool,
    /// Verified provider name from the resolver that prepared the request.
    pub provider: String,
    /// Whether the registered request carried a non-empty `X-SP-ZV`.
    pub sp_zv: bool,
    /// HTTP status from the registered key response.
    pub status: u16,
}

impl RegisteredKeyAuth {
    /// Build the safe authentication facts for one registered key refusal.
    #[must_use]
    pub fn new(provider: String, status: u16, auth_token: bool, sp_zv: bool) -> Self {
        Self {
            auth_token,
            provider,
            sp_zv,
            status,
        }
    }
}

/// HLS orchestration errors.
#[derive(Debug, Error)]
pub enum HlsError {
    #[error("Network error: {0}")]
    Net(#[from] kithara_net::NetError),

    #[error("Assets error: {0}")]
    Assets(#[from] kithara_assets::AssetsError),

    #[error("Storage error: {0}")]
    Storage(#[from] kithara_storage::StorageError),

    #[error("Playlist parsing error: {0}")]
    PlaylistParse(String),

    #[error("Variant not found: {0}")]
    VariantNotFound(String),

    #[error("Segment not found: {0}")]
    SegmentNotFound(String),

    #[error("Key processing failed: {0}")]
    KeyProcessing(String),

    /// A registered key request failed with HTTP 401 or 403.
    /// [`Self::source`] keeps the sanitized status. Display names the
    /// provider and status and omits secret values, URLs, and bodies.
    #[error("registered key HTTP {status} from provider {provider}")]
    RegisteredKeyAuth {
        /// Whether the registered request carried a non-empty `X-Auth-Token`.
        auth_token: bool,
        /// Sanitized HTTP cause without URL or body.
        #[source]
        cause: kithara_net::NetError,
        /// Verified provider name from the resolver that prepared the request.
        provider: String,
        /// Whether the registered request carried a non-empty `X-SP-ZV`.
        sp_zv: bool,
        /// HTTP status from the registered key response.
        status: u16,
    },

    #[error("Invalid URL: {0}")]
    InvalidUrl(String),

    #[error("Cancelled")]
    Cancelled,

    #[error("Timeout: {0}")]
    Timeout(String),

    /// Cooperative `wait_range` budget exceeded - surfaces as
    /// [`SourceError::WaitBudgetExceeded`] for hot-path classification.
    #[error("wait_range budget exceeded")]
    WaitBudgetExceeded,

    /// A needed segment failed terminally after the downloader exhausted its retry budget.
    /// The slot settled into `Failed` and surfaces as [`SourceError::SegmentUnavailable`] so the reader stops.
    /// When a typed transport cause exists (HTTP status and `Retry-After`), it surfaces instead.
    /// That matches the chain logged at the settle site.
    #[error("segment data not ready")]
    SegmentUnavailable,
}

impl HlsError {
    /// Safe registered-key authentication facts, if this error carries them.
    #[must_use]
    pub fn registered_key_auth(&self) -> Option<RegisteredKeyAuth> {
        match self {
            Self::RegisteredKeyAuth {
                auth_token,
                provider,
                sp_zv,
                status,
                ..
            } => Some(RegisteredKeyAuth::new(
                provider.clone(),
                *status,
                *auth_token,
                *sp_zv,
            )),
            _ => None,
        }
    }
}

impl From<HlsError> for SourceError {
    fn from(err: HlsError) -> Self {
        match err {
            HlsError::Net(e) => Self::Net(e),
            HlsError::Storage(e) => Self::Storage(e),
            HlsError::Assets(e) => Self::other(e),
            HlsError::PlaylistParse(s) => Self::PlaylistParse(s),
            HlsError::VariantNotFound(s) => Self::VariantNotFound(s),
            HlsError::SegmentNotFound(s) => Self::SegmentNotFound(s),
            HlsError::KeyProcessing(s) => Self::KeyProcessing(s),
            HlsError::RegisteredKeyAuth { .. } => Self::other(err),
            HlsError::InvalidUrl(s) => Self::InvalidUrl(s),
            HlsError::Cancelled => Self::Cancelled,
            HlsError::Timeout(s) => Self::Timeout(s),
            HlsError::WaitBudgetExceeded => Self::WaitBudgetExceeded,
            HlsError::SegmentUnavailable => Self::SegmentUnavailable,
        }
    }
}

pub type HlsResult<T> = Result<T, HlsError>;
