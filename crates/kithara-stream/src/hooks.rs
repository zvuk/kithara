use crate::{preroll::PrerollHint, source::PendingReason};

/// Lightweight read-side signal fed into [`ReaderEventSink::on_chunk`].
///
/// Mirrors `DecoderChunkOutcome` (in `kithara-decode`) without the PCM payload.
/// The sink uses byte-cursor and playhead state, not raw audio frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReaderChunkSignal {
    /// Decoder produced a PCM chunk.
    Chunk,
    /// Decoder is alive but produced nothing this call (typed reason).
    Pending(PendingReason),
    /// Natural end of stream - no more chunks will arrive.
    Eof,
}

/// Lightweight seek-side signal fed into [`ReaderEventSink::on_seek`].
///
/// Mirrors the meaningful shape of `DecoderSeekOutcome` (in
/// `kithara-decode`) for event-emission purposes only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReaderSeekSignal {
    /// Decoder parked at the destination. `landed_byte` is the absolute
    /// byte offset the decoder picked (granule-aligned), when exposed.
    /// `preroll` marks an earlier byte to keep available for MDCT warm-up.
    /// HLS uses this to delay segment eviction; random-access sources (file) ignore it.
    Landed {
        landed_byte: Option<u64>,
        preroll: PrerollHint,
    },
    /// Seek target was past the decoder's known duration. The decoder
    /// is now parked at EOF.
    PastEof,
}

/// Reader-side event sink invoked by the decoder layer right before it
/// forwards the inner decoder's typed outcome to the caller.
///
/// One call per `next_chunk` / `seek` - granularity is decoder
/// operations, not byte-level reads.
pub trait ReaderEventSink: Send + Sync {
    /// Publish any events queued during `on_chunk` / `on_seek`.
    ///
    /// `on_chunk` and `on_seek` run on the forbid-blocking decode core.
    /// `broadcast::send` cannot lock there, so sinks queue events in a lock-free ring.
    /// The scheduler drains them here once per pass from its unchecked shell.
    /// Default no-op for sinks without deferred state.
    fn flush(&mut self) {}

    /// Called once per `next_chunk` after the inner decoder produced
    /// an outcome.
    fn on_chunk(&mut self, signal: ReaderChunkSignal);

    /// Called once per `seek` after the inner decoder parked at the
    /// destination (or signalled `PastEof`).
    fn on_seek(&mut self, signal: ReaderSeekSignal);
}

/// Single-owner event-sink handle. `Source::take_reader_event_sink` builds
/// a fresh instance and relinquishes it; the decoder layer becomes the sole
/// owner and invokes `on_chunk` / `on_seek` directly through `&mut`. No lock
/// on the produce-core - the former `Arc<Mutex<dyn _>>` existed only for
/// `dyn` + `&mut` ergonomics, never for real sharing.
pub type BoxedEventSink = Box<dyn ReaderEventSink>;
