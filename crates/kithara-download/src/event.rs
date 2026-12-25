#![forbid(unsafe_code)]

use std::num::NonZeroU64;

use kithara_events::Event;
use kithara_net::NetError;
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;
use url::Url;

/// Stable id for a single Downloader request.
///
/// Allocated internally by the Downloader's `Registry` when wrapping a
/// `FetchCmd` into an `InternalCmd`. Echoed in every
/// [`DownloaderEvent`] for the same logical fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, kithara::IntoProbeArg)]
#[probe_arg(encode_only)]
pub struct RequestId(NonZeroU64);

impl RequestId {
    /// Construct from a non-zero `u64`. Use a monotonic source (for example
    /// an `AtomicU64` started at 1).
    #[must_use]
    pub const fn new(id: NonZeroU64) -> Self {
        Self(id)
    }

    /// Get the inner `u64` for logging.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

/// HTTP method of a Downloader request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum RequestMethod {
    /// HTTP GET, streaming body. Default - used for large downloads
    /// (segments, files) that write directly to storage.
    #[default]
    Get,
    /// HTTP HEAD, headers only. Used for metadata queries
    /// (`Content-Length`).
    Head,
}

/// Effective scheduling priority of a request.
///
/// Used in the Downloader's 2×2 slot map (peer priority × cmd
/// priority): `High` commands and peers are processed before `Low`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, kithara::IntoProbeArg,
)]
#[probe_arg(encode_only)]
pub enum RequestPriority {
    /// Latency-sensitive: demand segments, `execute`/`batch` calls,
    /// seek.
    High = 0,
    /// Background: prefetch, idle downloads. Default.
    #[default]
    Low = 1,
}

/// Why a fetch was cancelled.
///
/// Distinguishes the cancel paths so subscribers can tell for example a
/// source-request cancellation from a peer drop or a downloader-wide shutdown.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, kithara::IntoProbeArg)]
#[probe_arg(encode_only)]
pub enum CancelReason {
    /// The protocol's per-request cancel token fired, retiring in-flight work.
    EpochCancel,
    /// The peer's own cancel token fired - the last `PeerHandle` clone
    /// was dropped, the protocol is shutting down its track.
    PeerCancel,
    /// Downloader-wide shutdown (the `Downloader` cancel token fired).
    DownloaderShutdown,
    /// The request's `CancelGroup` was already cancelled when the
    /// Downloader tried to spawn the fetch - the fetch never started.
    BeforeStart,
}

/// Events emitted by the unified downloader layer.
///
/// Published on the **peer's bus scope**, supplied to
/// [`Downloader::register`](crate::Downloader::register).
/// A per-track subscriber sees only its own
/// fetches; a root-bus subscriber sees fetches from every peer.
///
/// Every variant for a single fetch carries the same [`RequestId`].
/// Streaming terminal events follow the completion callback and its synchronous cleanup.
#[derive(Debug, Clone, Event)]
pub enum DownloaderEvent {
    /// Request was accepted by the Downloader and placed into a
    /// priority slot. Published exactly once when `Registry::poll_peers`
    /// pushes the wrapped command into `slots[idx]`. Carries everything
    /// a subscriber needs to build a `request_id → meaning` table.
    RequestEnqueued {
        request_id: RequestId,
        url: Url,
        method: RequestMethod,
        priority: RequestPriority,
    },
    /// HTTP fetch started - slot got, task spawned. Between
    /// [`RequestEnqueued`](Self::RequestEnqueued) and this event there
    /// can be an arbitrary delay bounded by `max_concurrent` (slot
    /// pressure indicator: `wait_in_queue`).
    RequestStarted {
        request_id: RequestId,
        /// Time from `RequestEnqueued` to here.
        wait_in_queue: Duration,
    },
    /// `DownloaderConfig::soft_timeout` elapsed without the fetch
    /// completing. Informational; the request keeps running.
    LoadSlow {
        request_id: RequestId,
        elapsed: Duration,
    },
    /// HTTP body finished successfully.
    RequestCompleted {
        request_id: RequestId,
        bytes_transferred: u64,
        /// Wall time from `RequestStarted` until the HTTP body finished.
        duration: Duration,
        /// Pre-computed (`bytes / duration` -> bps) so subscribers
        /// do not repeat the math.
        bandwidth_bps: u64,
    },
    RequestRetrying {
        request_id: RequestId,
        attempt: u32,
        max_retries: u32,
        error: NetError,
        backoff: Duration,
    },
    BodyStalled {
        request_id: RequestId,
        consumed: u64,
        expected: Option<u64>,
        stall: Duration,
    },
    BodyResumed {
        request_id: RequestId,
        resume_number: u32,
        from_offset: u64,
        honoured_range: bool,
    },
    RetryExhausted {
        request_id: RequestId,
        max_retries: u32,
        consumed: u64,
        error: NetError,
    },
    FirstByte {
        request_id: RequestId,
        ttfb: Duration,
        status: u16,
        partial: bool,
    },
    /// HTTP fetch ended with a network-level error.
    RequestFailed {
        request_id: RequestId,
        error: NetError,
        /// `error.retryability() == Retryability::Transient` - pre-evaluated.
        retryable: bool,
    },
    /// HTTP fetch was cancelled before completion.
    RequestCancelled {
        request_id: RequestId,
        reason: CancelReason,
        /// Bytes received before the cancel fired (if any).
        bytes_transferred: u64,
    },
    /// Effective priority of an in-queue (not-yet-started) request
    /// changed. Reserved shape - the Downloader does not emit this
    /// today (priority is immutable post-enqueue). Will be emitted
    /// when the scheduler learns to demote prefetch on demand arrival.
    PriorityChanged {
        request_id: RequestId,
        from: RequestPriority,
        to: RequestPriority,
    },
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use kithara_test_utils::{kithara, probe::IntoProbeArg};

    use super::{CancelReason, RequestId, RequestPriority};

    #[kithara::test]
    fn probe_arguments_preserve_download_wire_values() {
        assert_eq!(RequestId::new(NonZeroU64::MIN).into_probe_arg(), 1);
        assert_eq!(
            RequestId::new(NonZeroU64::new(u64::MAX).expect("u64::MAX is non-zero"))
                .into_probe_arg(),
            u64::MAX
        );
        assert_eq!(RequestPriority::High.into_probe_arg(), 0);
        assert_eq!(RequestPriority::Low.into_probe_arg(), 1);
        assert_eq!(CancelReason::EpochCancel.into_probe_arg(), 0);
        assert_eq!(CancelReason::PeerCancel.into_probe_arg(), 1);
        assert_eq!(CancelReason::DownloaderShutdown.into_probe_arg(), 2);
        assert_eq!(CancelReason::BeforeStart.into_probe_arg(), 3);
    }
}
