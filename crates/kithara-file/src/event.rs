#![forbid(unsafe_code)]

use kithara_events::Event;
use kithara_net::NetError;
use kithara_stream::{AudioCodec, ContainerFormat};

/// Errors specific to the file stream layer.
///
/// [`FileError::Io`] keeps the typed network failure behind a refused HTTP
/// request so a failure classifier reads the kind and its `Retry-After`
/// hint from the cause instead of the formatted reason.
#[derive(Debug, Clone, derive_more::Display, PartialEq, Eq)]
pub enum FileError {
    /// Local I/O / storage failure (mmap, write, eviction).
    #[display("io: {_0}")]
    Io(FileIoError),
    /// Decoder-side complaint surfaced through the file stream.
    #[display("decode: {_0}")]
    Decode(String),
    /// Anything else not covered above.
    #[display("other: {_0}")]
    Other(String),
}

/// An I/O failure's reason and the typed network failure behind it.
///
/// Equality compares the reason alone: a [`NetError`] carries response
/// bodies and URLs that are diagnostic, not identity.
#[derive(Debug, Clone, derive_more::Display)]
#[display("{message}")]
pub struct FileIoError {
    /// The reason the I/O failed, as the layer saw it.
    pub message: String,
    /// The typed network failure behind the reason, when an HTTP request
    /// failed. Boxed so a file event stays small enough to clone.
    pub cause: Option<Box<NetError>>,
}

impl FileIoError {
    /// A reason carrying the typed network failure behind it.
    #[must_use]
    pub fn net<S: Into<String>>(message: S, cause: NetError) -> Self {
        Self {
            message: message.into(),
            cause: Some(Box::new(cause)),
        }
    }
}

impl PartialEq for FileIoError {
    fn eq(&self, other: &Self) -> bool {
        self.message == other.message
    }
}

impl Eq for FileIoError {}

impl From<&str> for FileIoError {
    fn from(message: &str) -> Self {
        Self {
            message: message.to_owned(),
            cause: None,
        }
    }
}

impl From<String> for FileIoError {
    fn from(message: String) -> Self {
        Self {
            message,
            cause: None,
        }
    }
}

/// File lifecycle events and non-network errors.
///
/// Reader activity is published as [`FileReaderEvent`]. HTTP request
/// lifecycle is published as `DownloaderEvent` on the same bus scope.
#[derive(Debug, Clone, PartialEq, Eq, Event)]
pub enum FileEvent {
    Opened {
        codec: Option<AudioCodec>,
        container: Option<ContainerFormat>,
        total_bytes: Option<u64>,
        cached: bool,
    },
    TotalBytesResolved {
        total_bytes: u64,
        source: TotalBytesSource,
    },
    CacheComplete {
        total_bytes: u64,
    },
    /// Non-network error specific to the file stream.
    Error {
        error: FileError,
    },
    /// Reader reached EOF.
    EndOfStream,
}

/// Reader activity emitted by file streams.
#[derive(Debug, Clone, PartialEq, Eq, Event)]
pub enum FileReaderEvent {
    /// Reader progressed through the stream — bytes consumed by the
    /// reader, not bytes written to disk and not bytes played by the
    /// sink. Sink-truth lives in `AudioEvent::PlaybackProgress`.
    ReadProgress { position: u64, total: Option<u64> },
    /// Reader byte cursor jumped (driven by the decoder calling
    /// `Seek::seek` after a user-facing seek).
    ReaderSeek { from_offset: u64, to_offset: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TotalBytesSource {
    CommittedLen,
    ContentLength,
}
