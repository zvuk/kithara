#![forbid(unsafe_code)]
//! Source protocol resolution and retained initial-response handoff.

mod resolve;

pub use resolve::{
    ResolvedSource, ResourceSrc, SourceProtocol, SourceResolution, SourceType, resolve_source,
};

/// Maximum bytes inspected to classify an HTTP source.
pub const PROBE_PREFIX_BYTES: usize = 512;

/// Failure before decoder construction starts.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// Invalid source input or an oversized entry playlist.
    #[error("Invalid data: {detail}")]
    InvalidData { detail: &'static str },
    /// Source transport failed.
    #[error("IO error: {source}")]
    Io {
        #[source]
        source: std::io::Error,
    },
    /// The file owner could not reserve the source session.
    #[error("source reservation failed: {0}")]
    Reservation(#[source] kithara_stream::SourceError),
}
