use kithara_stream::{Stream, StreamType};

use super::build::probe_blocking;
use crate::DecodeError;

/// Probes the opened stream inline on the calling worker.
pub(super) async fn probe<T>(stream: Stream<T>) -> Result<Stream<T>, DecodeError>
where
    T: StreamType,
{
    probe_blocking(stream)
}
