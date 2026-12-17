#![forbid(unsafe_code)]

use kithara_events::Event;
use kithara_net::NetError;
use kithara_platform::time::Duration;

/// Errors specific to the HLS stream layer (non-network, non-downloader).
#[derive(Debug, Clone, derive_more::Display, PartialEq, Eq)]
pub enum HlsFailure {
    /// Playlist parse / structure error.
    #[display("playlist: {_0}")]
    Playlist(String),
    /// AES-128 / `FairPlay` decryption failure.
    #[display("decryption: {_0}")]
    Decryption(String),
    /// Codec / container probing or validation failure.
    #[display("codec: {_0}")]
    Codec(String),
    /// Anything else not covered above, with the typed network cause
    /// behind a refused fetch when there was one.
    #[display("other: {_0}")]
    Other(OtherFailure),
}

/// An unclassified failure's message and the typed network cause behind it.
///
/// Equality compares the message alone: a [`NetError`] carries response
/// bodies and URLs that are diagnostic, not identity.
#[derive(Debug, Clone, derive_more::Display)]
#[display("{message}")]
pub struct OtherFailure {
    /// The reason the fetch failed, as the layer saw it.
    pub message: String,
    /// The typed network failure behind the reason, when the segment fetch
    /// was refused over HTTP.
    pub cause: Option<Box<NetError>>,
}

impl OtherFailure {
    /// A message carrying the typed network failure behind it.
    #[must_use]
    pub fn net<S: Into<String>>(message: S, cause: NetError) -> Self {
        Self {
            message: message.into(),
            cause: Some(Box::new(cause)),
        }
    }
}

impl PartialEq for OtherFailure {
    fn eq(&self, other: &Self) -> bool {
        self.message == other.message
    }
}

impl Eq for OtherFailure {}

impl From<String> for OtherFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            cause: None,
        }
    }
}

/// Events emitted during HLS playback.
///
/// All variants describe **reader-side** facts. For HTTP request
/// lifecycle (enqueue → started → completed/failed/cancelled),
/// subscribe to `DownloaderEvent` on the same bus scope.
#[derive(Clone, Debug, Event)]
pub enum HlsEvent {
    /// Master and variant media playlists finished loading and parsing.
    PlaylistsLoaded {
        duration: Option<Duration>,
        has_protected_content: bool,
        is_live: bool,
    },
    /// Reader entered a new segment (or first segment after open / seek).
    SegmentReadStart {
        variant: usize,
        segment_index: usize,
        byte_offset: u64,
    },
    /// Reader finished consuming the segment.
    SegmentReadComplete {
        variant: usize,
        segment_index: usize,
        bytes_read: u64,
    },
    /// Reader byte-level progress through the virtual byte stream.
    ReadProgress { position: u64, total: Option<u64> },
    /// Reader byte cursor jumped (driven by the decoder calling
    /// `Seek::seek` after a user-facing seek). Captures both endpoints
    /// of the jump plus the resolved segment-side coordinates so a
    /// subscriber can verify the reader actually moved into the target
    /// region of the stream (and not, e.g., toward the prefix while
    /// it waits for in-flight prefix fetches to drain).
    ReaderSeek {
        from_offset: u64,
        to_offset: u64,
        variant: Option<usize>,
        segment_index: Option<usize>,
        byte_in_segment: Option<u64>,
    },
    /// Targeted seek diagnostics for debugging index drift.
    Seek {
        stage: &'static str,
        variant: usize,
        offset: u64,
        from_segment_index: usize,
        to_segment_index: usize,
    },
    /// HLS-specific error (non-network).
    Error { error: HlsFailure },
    /// Active variant is fully cached for offline-ready playback.
    CacheComplete { total_bytes: Option<u64> },
    /// Stream ended (reader hit EOF).
    EndOfStream,
}
