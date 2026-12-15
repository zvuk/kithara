#![forbid(unsafe_code)]

use std::{error::Error as StdError, io};

use kithara_net::NetError;
use thiserror::Error;

/// Unified source error, surfaced by every `Source` impl.
///
/// Concrete adapters (file, HLS, mocks) flatten their crate-local error
/// types into one of these variants at the `Source` impl boundary so that
/// `Source` itself stays object-safe (no associated `Error` type).
///
/// Adapter-specific failures that don't map to a generic variant flow
/// through [`SourceError::Other`], which boxes the original typed error
/// for `downcast` access.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SourceError {
    #[error("network: {0}")]
    Net(#[from] NetError),

    #[error("storage: {0}")]
    Storage(#[from] kithara_storage::StorageError),

    #[error("invalid path: {0}")]
    InvalidPath(String),

    #[error("playlist parse: {0}")]
    PlaylistParse(String),

    #[error("variant not found: {0}")]
    VariantNotFound(String),

    #[error("segment not found: {0}")]
    SegmentNotFound(String),

    #[error("key processing: {0}")]
    KeyProcessing(String),

    #[error("invalid url: {0}")]
    InvalidUrl(String),

    #[error("cancelled")]
    Cancelled,

    #[error("timeout: {0}")]
    Timeout(String),

    /// Cooperative `wait_range` budget exceeded — caller passed
    /// `Some(timeout)` and the source did not become ready within it.
    /// Hot-path classifier for the audio worker's retry loop; diagnostic
    /// detail is intentionally absent so emission allocates nothing.
    #[error("wait_range budget exceeded")]
    WaitBudgetExceeded,

    /// The data a reader is waiting on is permanently unavailable: the
    /// downloader exhausted its retry budget on a stall or a fatal fetch
    /// error, so the byte range will never arrive. Distinct from
    /// [`WaitBudgetExceeded`](Self::WaitBudgetExceeded) (cooperative,
    /// transient — the reader retries) — this is terminal, so the reader
    /// stops with an error instead of spinning. The message is fixed and
    /// carries no transport detail (the typed cause is logged at the
    /// settle site) so it never conflates "broken" with a synthetic
    /// timeout.
    #[error("segment data not ready")]
    SegmentUnavailable,

    /// Expected when no init-bearing format change applies, including a shifted same-codec HLS
    /// variant whose init cannot be reached through Stream reads. Treat as no recovery at this site,
    /// not a user-visible failure.
    #[error("format change not applicable to this source kind/state")]
    FormatChangeNotApplicable,

    #[error("io: {0}")]
    Io(#[from] io::Error),

    #[error("{0}")]
    Other(Box<dyn StdError + Send + Sync>),
}

impl SourceError {
    /// Wrap an arbitrary error in `Other`.
    pub fn other<E>(err: E) -> Self
    where
        E: StdError + Send + Sync + 'static,
    {
        Self::Other(Box::new(err))
    }
}

/// Errors produced by `kithara-stream`.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StreamError {
    #[error("source error: {0}")]
    Source(#[source] SourceError),
}

impl<E> From<E> for StreamError
where
    E: Into<SourceError>,
{
    fn from(err: E) -> Self {
        Self::Source(err.into())
    }
}

/// Result type for `kithara-stream`.
pub type StreamResult<T> = Result<T, StreamError>;

/// The HTTP refusal named anywhere in `error`'s chain: the response status
/// and its `Retry-After` hint, recovered from a typed [`NetError`] through
/// `source()` and `io::Error` payloads rather than from formatted text.
#[must_use]
pub fn net_refusal(error: &(dyn StdError + 'static)) -> Option<(u16, Option<u64>)> {
    let mut current: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(err) = current {
        if let Some(net) = err.downcast_ref::<NetError>() {
            return match net.cause() {
                NetError::Status {
                    status,
                    retry_after_secs,
                    ..
                } => Some((status.get(), *retry_after_secs)),
                _ => None,
            };
        }
        current =
            if let Some(payload) = err.downcast_ref::<io::Error>().and_then(io::Error::get_ref) {
                Some(payload)
            } else {
                err.source()
            };
    }
    None
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Error as IoError, ErrorKind},
        num::NonZeroU16,
    };

    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn test_source_error_display() {
        let io_err = IoError::new(ErrorKind::NotFound, "file missing");
        let err = StreamError::Source(SourceError::Io(io_err));
        assert!(err.to_string().contains("file missing"));
    }

    /// A refused fetch reaches the decode boundary as an `io::Error` carrying
    /// a `StreamError` whose `SourceError::Net` holds the typed response. The
    /// walker recovers the status and `Retry-After` hint through every hop,
    /// never from formatted text.
    #[kithara::test]
    fn net_refusal_recovers_the_status_through_the_io_chain() {
        let chain = || {
            StreamError::Source(SourceError::Net(NetError::Status {
                status: NonZeroU16::new(429).expect("non-zero HTTP test status"),
                url: None,
                body: None,
                retry_after_secs: Some(30),
            }))
        };
        let io_err = IoError::other(chain());

        assert_eq!(net_refusal(&io_err), Some((429, Some(30))));
        assert_eq!(net_refusal(&chain()), Some((429, Some(30))));
        assert_eq!(
            net_refusal(&IoError::new(ErrorKind::NotFound, "file missing")),
            None
        );
    }

    #[kithara::test]
    fn test_stream_error_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<StreamError>();
        assert_send_sync::<SourceError>();
    }
}
