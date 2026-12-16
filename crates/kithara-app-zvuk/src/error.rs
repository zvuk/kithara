use std::num::NonZeroU16;

use kithara_app_library::RefusalReason;
use kithara_net::NetError;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

/// Structured server diagnostics for a rejected `GraphQL` operation.
#[derive(Debug, Deserialize)]
pub(crate) struct GraphQlError {
    /// Server-provided description of the failure.
    pub(crate) message: String,
    #[serde(default)]
    pub(crate) path: Vec<Value>,
}

/// A catalogue operation that could not produce a confirmed result.
#[derive(Debug, Error)]
pub(crate) enum Error {
    /// The HTTP 401 token-rejection response.
    #[error("Zvuk rejected the authentication token")]
    AuthenticationRejected,
    /// Any other non-success HTTP status.
    #[error("Zvuk HTTP {status}")]
    Status {
        status: NonZeroU16,
        retry_after_secs: Option<u64>,
    },
    /// The HTTP transport failed before returning a response.
    #[error("Zvuk HTTP transport failed")]
    Transport(#[source] NetError),
    /// The server reported structured `GraphQL` failures.
    #[error("{}", messages(.0))]
    GraphQl(Vec<GraphQlError>),
    /// The response did not satisfy the requested operation's shape.
    #[error("Invalid Zvuk response: {0}")]
    Protocol(&'static str),
}

impl From<NetError> for Error {
    fn from(error: NetError) -> Self {
        match error.cause() {
            NetError::Status { status, .. } if status.get() == 401 => Self::AuthenticationRejected,
            NetError::Status {
                status,
                retry_after_secs,
                ..
            } => Self::Status {
                status: *status,
                retry_after_secs: *retry_after_secs,
            },
            _ => Self::Transport(error),
        }
    }
}

impl From<&Error> for kithara_app_library::SourceFault {
    fn from(error: &Error) -> Self {
        match error {
            Error::AuthenticationRejected => Self::AuthExpired,
            Error::Status {
                status,
                retry_after_secs,
            } => status_fault(*status, *retry_after_secs),
            Error::Transport(net) => match net.cause() {
                NetError::Status {
                    status,
                    retry_after_secs,
                    ..
                } => status_fault(*status, *retry_after_secs),
                NetError::Cancelled => Self::Cancelled,
                NetError::Timeout | NetError::Network(_) => Self::Connectivity,
                NetError::Refused(_) => Self::Refused(RefusalReason::Network),
                _ => Self::Refused(RefusalReason::ServiceRefused),
            },
            Error::GraphQl(_) | Error::Protocol(_) => Self::Refused(RefusalReason::ServiceRefused),
        }
    }
}

fn status_fault(
    status: NonZeroU16,
    retry_after_secs: Option<u64>,
) -> kithara_app_library::SourceFault {
    match status.get() {
        401 => kithara_app_library::SourceFault::AuthExpired,
        404 | 410 | 451 => kithara_app_library::SourceFault::Refused(RefusalReason::Unavailable),
        429 => kithara_app_library::SourceFault::RateLimited { retry_after_secs },
        _ => kithara_app_library::SourceFault::Refused(RefusalReason::ServiceRefused),
    }
}

fn messages(errors: &[GraphQlError]) -> String {
    errors
        .iter()
        .map(|error| error.message.as_str())
        .collect::<Vec<&str>>()
        .join("; ")
}
