/// The authority that refused an operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RefusalReason {
    ServiceRefused,
    Network,
    Unavailable,
}

/// A source operation's failure, preserved independently of diagnostic text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceFault {
    AuthRequired,
    AuthExpired,
    Connectivity,
    RateLimited { retry_after_secs: Option<u64> },
    Refused(RefusalReason),
    DrmKeyRefused,
    UnsupportedRange,
    UnsupportedMedia,
    Unsupported(&'static str),
    Cancelled,
    InvalidInput,
}

impl SourceFault {
    /// Stable machine-readable category; diagnostic strings never affect it.
    #[must_use]
    pub const fn kind(self) -> &'static str {
        match self {
            Self::AuthRequired => "auth_required",
            Self::AuthExpired => "auth_expired",
            Self::Connectivity => "connectivity",
            Self::RateLimited { .. } => "rate_limited",
            Self::Refused(RefusalReason::ServiceRefused) => "service_refused",
            Self::Refused(RefusalReason::Network) => "network_refused",
            Self::Refused(RefusalReason::Unavailable) => "unavailable",
            Self::DrmKeyRefused => "drm_key_refused",
            Self::UnsupportedRange => "unsupported_range",
            Self::UnsupportedMedia => "unsupported_media",
            Self::Unsupported(_) => "unsupported",
            Self::Cancelled => "cancelled",
            Self::InvalidInput => "invalid_input",
        }
    }

    /// Whether retry can recover without new credentials or changed input.
    /// A rate limit still requires observing its retry delay before retrying.
    #[must_use]
    pub const fn recoverable(self) -> bool {
        matches!(
            self,
            Self::Connectivity
                | Self::RateLimited { .. }
                | Self::Refused(RefusalReason::ServiceRefused)
        )
    }
}
