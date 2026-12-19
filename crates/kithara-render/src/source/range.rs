use std::{num::NonZeroU128, ops::Range};

use kithara_signal::{AudioChunk, SegmentId};

/// Decoded frame offset and count inside one live held block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HeldFrames {
    pub(crate) offset: usize,
    pub(crate) count: usize,
}

/// Resolves exact source bounds against one live held block.
///
/// The block keeps its samples. Invalid bounds or stale identities return `None`.
pub(crate) fn resolve_held_source_range(
    chunk: &AudioChunk,
    live_segment: SegmentId,
    live_revision: u64,
    source: Range<(u128, NonZeroU128)>,
) -> Option<HeldFrames> {
    if chunk.meta.segment != live_segment || chunk.meta.source_revision != live_revision {
        return None;
    }
    let span = chunk.meta.source_geometry()?;
    if span.output_frames() != u64::try_from(chunk.frames()).ok()? {
        return None;
    }
    let start = span.output_ratio_at_source(0, source.start)?;
    let end = span.output_ratio_at_source(0, source.end)?;
    if start.0.checked_mul(end.1.get())? >= end.0.checked_mul(start.1.get())? {
        return None;
    }
    let offset = usize::try_from(start.0 / start.1.get()).ok()?;
    let end = end
        .0
        .checked_div(end.1.get())?
        .checked_add(u128::from(end.0 % end.1.get() != 0))?;
    let end = usize::try_from(end).ok()?;
    let count = end.checked_sub(offset)?;
    if count == 0 || end > chunk.frames() {
        return None;
    }
    Some(HeldFrames { offset, count })
}
