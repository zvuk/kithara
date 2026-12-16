//! Callback-tail publication outcome shared by perf collection and Quality Lab.
//!
//! Callers that publish a native report hold [`crate::lock::FileLock`] from
//! [`crate::io::lock_publication`] on [`crate::consts::CALLBACK_TAIL_PUBLISH_LOCK`]
//! until the Quality Lab summary write completes.

/// Result of one callback-tail lab profile attempt.
/// External consumers must reject unknown variants rather than infer success.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum LabProfileOutcome {
    Pass {
        attempt_id: String,
        duration_ms: u64,
        note: Option<String>,
    },
    Fail {
        attempt_id: String,
        duration_ms: u64,
        note: String,
    },
    Unavailable {
        attempt_id: String,
        duration_ms: u64,
        note: String,
    },
}
