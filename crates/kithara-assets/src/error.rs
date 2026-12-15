#![forbid(unsafe_code)]

use std::io;

use kithara_bufpool::PoolError;
use kithara_storage::StorageError;
use thiserror::Error;

/// Assets store errors.
#[derive(Debug, Error)]
pub enum AssetsError {
    #[error("buffer pool error: {0}")]
    Pool(#[from] PoolError),

    #[error("invalid resource key")]
    InvalidKey,

    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    #[error("URL canonicalization failed: {0}")]
    Canonicalization(String),

    #[error("Invalid URL: {0}")]
    InvalidUrl(String),

    #[error("URL is missing required component: {0}")]
    MissingComponent(String),

    #[error("offline pin manifest is corrupt: {reason}")]
    CorruptOfflineManifest { reason: String },

    #[error("offline quota exceeded: required {required}, available {available}, quota {quota}")]
    OfflineQuotaExceeded {
        required: u64,
        available: u64,
        quota: u64,
    },

    #[error("durable offline pins are unsupported on this backend")]
    UnsupportedBackend,
}

pub type AssetsResult<T> = Result<T, AssetsError>;

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    #[case::invalid_key(AssetsError::InvalidKey, "invalid resource key")]
    #[case::canonicalization(AssetsError::Canonicalization("path error".into()), "URL canonicalization failed: path error")]
    #[case::invalid_url(AssetsError::InvalidUrl("bad://url".into()), "Invalid URL: bad://url")]
    #[case::missing_component(AssetsError::MissingComponent("host".into()), "URL is missing required component: host")]
    #[case::corrupt_manifest(AssetsError::CorruptOfflineManifest { reason: "bad magic".into() }, "offline pin manifest is corrupt: bad magic")]
    #[case::offline_quota(AssetsError::OfflineQuotaExceeded { required: 6, available: 4, quota: 10 }, "offline quota exceeded: required 6, available 4, quota 10")]
    #[case::unsupported_backend(
        AssetsError::UnsupportedBackend,
        "durable offline pins are unsupported on this backend"
    )]
    fn test_error_display(#[case] error: AssetsError, #[case] expected: &str) {
        assert_eq!(error.to_string(), expected);
    }

    #[kithara::test]
    fn test_assets_error_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<AssetsError>();
    }
}
