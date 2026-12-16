use kithara::play::{SourceFailure, SourceFailureKind};

/// Why an item load or playback failed, for choosing a recovery action
/// without reading diagnostic text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Enum)
)]
pub enum FfiSourceFailureKind {
    AuthExpired,
    Forbidden,
    Unavailable,
    RateLimited { retry_after_secs: Option<u64> },
    Offline,
    TransientNetwork,
    UnsupportedRange,
    DrmKeyRefused,
    UnsupportedMedia,
    Cancelled,
    Other,
}

/// A failure's typed kind with the diagnostic text that explains it.
#[derive(Clone, Debug, PartialEq, Eq, derive_more::Display)]
#[display("{detail}")]
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Record)
)]
pub struct FfiSourceFailure {
    pub kind: FfiSourceFailureKind,
    pub detail: String,
}

impl From<SourceFailureKind> for FfiSourceFailureKind {
    fn from(value: SourceFailureKind) -> Self {
        match value {
            SourceFailureKind::AuthExpired => Self::AuthExpired,
            SourceFailureKind::Forbidden => Self::Forbidden,
            SourceFailureKind::Unavailable => Self::Unavailable,
            SourceFailureKind::RateLimited { retry_after_secs } => {
                Self::RateLimited { retry_after_secs }
            }
            SourceFailureKind::Offline => Self::Offline,
            SourceFailureKind::TransientNetwork => Self::TransientNetwork,
            SourceFailureKind::UnsupportedRange => Self::UnsupportedRange,
            SourceFailureKind::DrmKeyRefused => Self::DrmKeyRefused,
            SourceFailureKind::UnsupportedMedia => Self::UnsupportedMedia,
            SourceFailureKind::Cancelled => Self::Cancelled,
            _ => Self::Other,
        }
    }
}

impl From<&SourceFailure> for FfiSourceFailure {
    fn from(value: &SourceFailure) -> Self {
        Self {
            kind: value.kind.into(),
            detail: value.detail.clone(),
        }
    }
}

impl From<SourceFailure> for FfiSourceFailure {
    fn from(value: SourceFailure) -> Self {
        Self::from(&value)
    }
}
