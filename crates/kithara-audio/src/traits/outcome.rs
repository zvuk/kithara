use std::num::NonZeroUsize;

use kithara_platform::time::Duration;
use kithara_signal::AudioChunk;

use crate::SourceSpan;

/// Reason a [`ReadOutcome::Pending`] / [`ChunkOutcome::Pending`] was
/// returned - that is why the reader did not advance this call. Each
/// variant maps to a distinct caller action; there is no overlap and
/// no string-matching required.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PendingReason {
    /// Producer ringbuf is empty: the consumer caught up to the latest chunk.
    /// It waits for the next one (mid-stream pause or post-seek refill).
    Buffering,
    /// Upstream stream-layer surfaced a pending status (network stall,
    /// retry, source-level backpressure). The reader will progress
    /// once the stream resumes.
    StreamBackpressure,
}

/// Result of a decoded-audio read.
///
/// Each variant has distinct caller semantics. `Frames` guarantees forward
/// progress through [`NonZeroUsize`]. `Pending` makes non-progress explicit
/// with a typed [`PendingReason`]. Failures return `Err(AudioReadError)`,
/// never an enum variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadOutcome {
    /// `count` values were written into the output buffer (`count > 0`
    /// by construction). The producing call sets the unit: interleaved
    /// samples for [`read`](crate::AudioRead::read), frames per channel
    /// for [`read_planar`](crate::AudioRead::read_planar). `position` is
    /// the reader's position **after** the read.
    Frames {
        count: NonZeroUsize,
        position: Duration,
        /// Exact decoded-source interval represented by these frames.
        source_span: Option<SourceSpan>,
    },
    /// Reader is alive but produced no frames this call. See
    /// [`PendingReason`] for the precise cause and required caller
    /// action. `position` is the reader's current position (it has
    /// not advanced since the last successful read).
    Pending {
        reason: PendingReason,
        position: Duration,
    },
    /// Natural end of stream - the reader played up to `duration()`.
    /// No more frames will be produced. `position` is the final
    /// position (usually `duration()`).
    Eof { position: Duration },
}

/// Result of a seek: accepted pending input, a known landing, or a target
/// past the known duration. Failures surface as `Err(DecodeError)`.
///
/// `Landed` carries both the requested `target` and the actual
/// `landed_at`. The two can differ when the underlying decoder snapped to a
/// granule or segment boundary. Callers that record a post-seek position must
/// use `landed_at`, not `target`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeekOutcome {
    /// Seek accepted without a landing coordinate. Deferred preparation continues
    /// the same operation; no source position is committed until it settles.
    Pending {
        target: Duration,
        reason: kithara_stream::PendingReason,
    },
    /// Seek completed; reader is now parked at `landed_at`.
    Landed {
        target: Duration,
        landed_at: Duration,
    },
    /// Reader is parked at its exclusive absolute source endpoint.
    /// `duration` is that endpoint; the visible media length is reported separately.
    /// The next `read()` or `next_chunk()` returns `Eof`.
    PastEof {
        target: Duration,
        duration: Duration,
    },
}

/// Result of `next_chunk` - either a decoded chunk (with embedded
/// spec/timing metadata), a typed non-progress signal, or natural
/// EOF. Failures surface as `Err(AudioReadError)`.
#[derive(Debug)]
pub enum ChunkOutcome<C = AudioChunk> {
    /// Next decoded chunk.
    Chunk(Box<C>),
    /// Reader is alive but has no chunk ready this tick. See
    /// [`PendingReason`] for the precise cause; callers can sleep,
    /// yield, or retry depending on the reason.
    Pending {
        reason: PendingReason,
        position: Duration,
    },
    /// Natural end of stream. `position` is the reader's final position.
    Eof { position: Duration },
}
