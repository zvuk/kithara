use std::num::{NonZeroU32, NonZeroU128};

use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, SegmentId, SourceSpan};
use kithara_test_utils::{
    bufpool::{pools, sample_buffer},
    kithara,
};

use crate::source::range::{HeldFrames, resolve_held_source_range};

fn source(start: u64, end: u64) -> std::ops::Range<(u128, NonZeroU128)> {
    (u128::from(start), NonZeroU128::MIN)..(u128::from(end), NonZeroU128::MIN)
}

fn held_chunk(revision: u64, segment: SegmentId) -> AudioChunk {
    let pools = pools();
    let spec = AudioSpec::stereo(NonZeroU32::new(48_000).expect("rate"));
    AudioChunk::new(
        AudioChunkInfo {
            spec,
            frames: 8,
            segment,
            source_revision: revision,
            source_span: SourceSpan::new(10, 18, spec.sample_rate, 8),
            ..AudioChunkInfo::default()
        },
        sample_buffer(&pools, &[0.5; 16]),
    )
}

#[kithara::test]
fn ordinary_source_range_resolves_to_held_offsets() {
    let chunk = held_chunk(4, SegmentId::FIRST);
    let pointer = chunk.samples.as_ptr();
    assert_eq!(
        resolve_held_source_range(&chunk, SegmentId::FIRST, 4, source(12, 16)),
        Some(HeldFrames {
            offset: 2,
            count: 4
        })
    );
    assert_eq!(chunk.samples.as_ptr(), pointer);
}

#[kithara::test]
fn fractional_source_bounds_keep_the_exact_held_offsets() {
    let mut chunk = held_chunk(4, SegmentId::FIRST);
    let denominator = NonZeroU128::new(2).expect("fraction denominator");
    chunk.meta.source_span =
        SourceSpan::try_from((21, 3, denominator, chunk.meta.spec.sample_rate, 8)).ok();
    let selected = (27, denominator)..(39, denominator);
    assert_eq!(
        resolve_held_source_range(&chunk, SegmentId::FIRST, 4, selected),
        Some(HeldFrames {
            offset: 2,
            count: 4,
        })
    );
    assert_eq!(
        resolve_held_source_range(
            &chunk,
            SegmentId::FIRST,
            4,
            (27, denominator)..(27, denominator)
        ),
        None
    );
}

#[kithara::test]
fn source_range_refuses_overflow_and_block_boundaries() {
    let chunk = held_chunk(4, SegmentId::FIRST);
    assert_eq!(
        resolve_held_source_range(&chunk, SegmentId::FIRST, 4, source(9, 12)),
        None
    );
    assert_eq!(
        resolve_held_source_range(&chunk, SegmentId::FIRST, 4, source(16, 19)),
        None
    );
    assert_eq!(
        resolve_held_source_range(&chunk, SegmentId::FIRST, 4, source(12, 12)),
        None
    );
    assert_eq!(
        resolve_held_source_range(&chunk, SegmentId::FIRST, 4, source(0, u64::MAX)),
        None
    );
}

#[kithara::test]
fn stale_generation_and_segment_do_not_resolve() {
    let chunk = held_chunk(4, SegmentId::FIRST);
    assert_eq!(
        resolve_held_source_range(&chunk, SegmentId::FIRST, 5, source(12, 16)),
        None
    );
    assert_eq!(
        resolve_held_source_range(&chunk, SegmentId::FIRST.next(), 4, source(12, 16)),
        None
    );
}

#[kithara::test]
fn a_reused_block_rejects_the_previous_generation() {
    let mut chunk = held_chunk(4, SegmentId::FIRST);
    assert!(resolve_held_source_range(&chunk, SegmentId::FIRST, 4, source(10, 18)).is_some());
    chunk.meta.source_revision = 5;
    assert_eq!(
        resolve_held_source_range(&chunk, SegmentId::FIRST, 4, source(10, 18)),
        None
    );
    assert!(resolve_held_source_range(&chunk, SegmentId::FIRST, 5, source(10, 18)).is_some());
}
