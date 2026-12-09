use std::io::Error as IoError;

use kithara_platform::tokio::task::spawn_blocking;
use kithara_stream::{Stream, StreamType};

use super::build::probe_blocking;
use crate::DecodeError;

/// Probes the opened stream on the blocking pool.
pub(super) async fn probe<T>(stream: Stream<T>) -> Result<Stream<T>, DecodeError>
where
    T: StreamType,
{
    spawn_blocking(move || probe_blocking(stream))
        .await
        .map_err(|error| DecodeError::Io {
            source: IoError::other(format!("probe task panicked: {error}")),
        })?
}
