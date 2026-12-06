use kithara_events::TrackId;
use kithara_play::PlayError;

/// Errors from the [`Queue`](crate::Queue) orchestration layer.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum QueueError {
    #[error("item index {index} out of range (len: {len})")]
    InvalidIndex { index: usize, len: usize },
    #[error("track identity is already queued: {0:?}")]
    DuplicateTrackId(TrackId),
    /// Source URL failed to parse as a URL or absolute file path.
    #[error("invalid URL or path: {0}")]
    InvalidUrl(String),

    /// The given [`TrackId`] is not present in the queue.
    #[error("unknown track id: {0:?}")]
    UnknownTrackId(TrackId),

    /// Operation attempted on a track that has not finished loading.
    #[error("track not ready: {0:?}")]
    NotReady(TrackId),

    /// Error bubbled up from `kithara-play`.
    #[error(transparent)]
    Play(#[from] PlayError),

    /// Resource construction failed (decoding, config, or I/O).
    #[error("resource error: {0}")]
    Resource(String),

    /// The queue was built with no runtime, so it has nowhere to run a load.
    #[error("the queue has no runtime to run its loads on")]
    NoRuntime,
}
