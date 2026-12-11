#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

//! Warp-owned RenderContext seam: borrowed tempo spans across tempo boundaries,
//! equal beat progress under another partition, and zero per-callback allocation.

use std::num::NonZeroU32;

use ::kithara::{
    signal::{OutputContext, SessionEpoch, SessionFrame},
    sync::{SessionAnchor, SessionBeat},
    warp::RenderContext,
};
use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara_test_utils::kithara;

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

fn rate() -> NonZeroU32 {
    NonZeroU32::new(48_000).expect("rate")
}

fn output(start: i64, end: i64) -> OutputContext {
    OutputContext::new(
        SessionFrame::new(start)..SessionFrame::new(end),
        rate(),
        SessionEpoch::new(0),
        None,
    )
    .expect("range")
}

fn anchors_with_step_at(step: i64) -> [SessionAnchor; 2] {
    let first = SessionAnchor::new(SessionFrame::new(0), SessionBeat::default(), 2.0, rate())
        .expect("anchor");
    let second = first
        .retarget_tempo(SessionFrame::new(step), 1.0)
        .expect("step");
    [first, second]
}

#[kithara::test]
fn slicing_keeps_the_earlier_law_and_each_interior_boundary() {
    let anchors = anchors_with_step_at(117);
    let context = RenderContext::new(output(0, 512), &anchors).expect("spans");
    let slice = context
        .for_output_range(91..400)
        .expect("slice across step");
    assert_eq!(slice.tempos(), &anchors);
    assert_eq!(slice.anchor_at(SessionFrame::new(116)), Some(anchors[0]));
    assert_eq!(slice.anchor_at(SessionFrame::new(117)), Some(anchors[1]));
    let tail = context.for_output_range(118..512).expect("tail");
    assert_eq!(tail.tempos(), &[anchors[1]]);
    assert_eq!(
        tail.beat_at(SessionFrame::new(250)),
        context.beat_at(SessionFrame::new(250))
    );
    assert!(context.for_output_range(0..513).is_none());
}

#[kithara::test]
fn range_slices_across_two_tempo_boundaries_keep_every_active_law() {
    let first = SessionAnchor::new(SessionFrame::new(0), SessionBeat::default(), 2.0, rate())
        .expect("anchor");
    let second = first
        .retarget_tempo(SessionFrame::new(100), 1.0)
        .expect("first step");
    let third = second
        .retarget_tempo(SessionFrame::new(250), 3.0)
        .expect("second step");
    let anchors = [first, second, third];
    let context = RenderContext::new(output(0, 512), &anchors).expect("spans");

    let across = context.for_output_range(50..400).expect("across both");
    assert_eq!(across.tempos(), &anchors);
    assert_eq!(
        across.next_tempo(SessionFrame::new(50)),
        Some(SessionFrame::new(100))
    );
    assert_eq!(
        across.next_tempo(SessionFrame::new(100)),
        Some(SessionFrame::new(250))
    );
    assert_eq!(across.next_tempo(SessionFrame::new(250)), None);

    let before_boundary = context
        .for_output_range(100..250)
        .expect("open before third");
    assert_eq!(before_boundary.tempos(), &[second]);
    assert_eq!(
        before_boundary.anchor_at(SessionFrame::new(249)),
        Some(second)
    );

    let mid = context.for_output_range(100..251).expect("middle laws");
    assert_eq!(mid.tempos(), &[second, third]);
    assert_eq!(mid.anchor_at(SessionFrame::new(100)), Some(second));
    assert_eq!(mid.anchor_at(SessionFrame::new(249)), Some(second));
    assert_eq!(mid.anchor_at(SessionFrame::new(250)), Some(third));

    let after = context.for_output_range(251..512).expect("final law");
    assert_eq!(after.tempos(), &[third]);
    assert_eq!(after.anchor_at(SessionFrame::new(400)), Some(third));
}

#[kithara::test]
fn beat_progress_matches_under_another_callback_partition() {
    let step = 117_i64;
    let anchors = anchors_with_step_at(step);
    let context = RenderContext::new(output(0, 512), &anchors).expect("spans");
    let mut takes = Vec::new();
    for block in [64_usize, 97, 251] {
        let mut take = Vec::new();
        let mut at = 0_usize;
        while at < 512 {
            let end = (at + block).min(512);
            let slice = context.for_output_range(at..end).expect("partition");
            for offset in at..end {
                let frame = SessionFrame::new(i64::try_from(offset).expect("frame"));
                take.push(f64::from(slice.beat_at(frame).expect("beat")));
            }
            at = end;
        }
        takes.push(take);
    }
    assert_eq!(takes[0], takes[1]);
    assert_eq!(takes[0], takes[2]);
    let boundary = f64::from(context.beat_at(SessionFrame::new(step)).expect("step beat"));
    assert_eq!(takes[0][usize::try_from(step).expect("idx")], boundary);
}

#[kithara::test]
fn borrowed_spans_reject_host_free_invalid_geometry() {
    let first = SessionAnchor::new(SessionFrame::new(0), SessionBeat::default(), 2.0, rate())
        .expect("anchor");
    let late = SessionAnchor::new(SessionFrame::new(64), SessionBeat::default(), 2.0, rate())
        .expect("late");
    let wrong_rate = SessionAnchor::new(
        SessionFrame::new(0),
        SessionBeat::default(),
        2.0,
        NonZeroU32::new(44_100).expect("rate"),
    )
    .expect("rate");
    let dup = first
        .retarget_tempo(SessionFrame::new(0), 1.0)
        .expect("same frame");
    assert!(RenderContext::new(output(0, 128), &[late]).is_none());
    assert!(RenderContext::new(output(0, 128), &[first, wrong_rate]).is_none());
    assert!(RenderContext::new(output(0, 128), &[first, dup]).is_none());
    let physical = RenderContext::new(output(0, 128), &[]).expect("physical");
    assert!(physical.tempos().is_empty());
    assert!(physical.beat_at(SessionFrame::new(0)).is_none());
    assert!(physical.next_tempo(SessionFrame::new(0)).is_none());
}

#[kithara::test]
fn callback_path_queries_never_allocate() {
    let anchors = anchors_with_step_at(117);
    let context = RenderContext::new(output(0, 512), &anchors).expect("spans");
    assert_no_alloc(|| {
        let slice = context.for_output_range(91..400).expect("slice");
        assert_eq!(slice.tempos().len(), 2);
        assert_eq!(slice.anchor_at(SessionFrame::new(116)), Some(anchors[0]));
        assert_eq!(slice.anchor_at(SessionFrame::new(117)), Some(anchors[1]));
        assert_eq!(
            slice.next_tempo(SessionFrame::new(91)),
            Some(SessionFrame::new(117))
        );
        let _ = slice.beat_at(SessionFrame::new(200)).expect("beat");
        let tail = context.for_output_range(118..512).expect("tail");
        assert_eq!(tail.tempos().len(), 1);
        let _ = tail.beat_at(SessionFrame::new(250)).expect("tail beat");
    });
}
