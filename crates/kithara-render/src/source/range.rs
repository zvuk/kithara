use std::{num::NonZeroU128, ops::Range};

use kithara_signal::{AudioChunk, SegmentId, SourceSpan};

/// Decoded frame offset and count inside one live held block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HeldFrames {
    pub(crate) offset: usize,
    pub(crate) count: usize,
}

/// Resolve an ordinary source range against one live held block.
///
/// The block keeps its samples. Stale segment, generation, overflow and
/// out-of-range source bounds return `None`.
pub(crate) fn resolve_held_source_range(
    chunk: &AudioChunk,
    live_segment: SegmentId,
    live_revision: u64,
    source: Range<u64>,
) -> Option<HeldFrames> {
    if chunk.meta.segment != live_segment || chunk.meta.source_revision != live_revision {
        return None;
    }
    if source.start >= source.end {
        return None;
    }
    let span = chunk.meta.source_geometry()?;
    if !span.is_affine() || source.start < span.start() || source.end > span.end() {
        return None;
    }
    let offset = covering_output_frame(span, source.start, false)?;
    let end = covering_output_frame(span, source.end, true)?;
    let count = end.checked_sub(offset)?;
    if count == 0 || offset.checked_add(count)? > chunk.frames() {
        return None;
    }
    Some(HeldFrames { offset, count })
}

fn covering_output_frame(span: SourceSpan, source_frame: u64, exclusive_end: bool) -> Option<usize> {
    let (numerator, denominator) =
        span.output_ratio_at_source(0, (u128::from(source_frame), NonZeroU128::MIN))?;
    let denom = u128::from(denominator.get());
    let mut frame = numerator / denom;
    if exclusive_end && numerator % denom != 0 {
        frame = frame.checked_add(1)?;
    }
    usize::try_from(frame).ok()
}
