use std::num::NonZeroU32;

use ::kithara::{
    signal::{OutputContext, SessionEpoch, SessionFrame},
    sync::{SessionAnchor, SessionBeat},
    warp::RenderContext,
};
use kithara_test_utils::kithara;

#[kithara::test]
fn slicing_keeps_the_earlier_law_and_each_interior_boundary() {
    let rate = NonZeroU32::new(48_000).expect("rate");
    let first = SessionAnchor::new(SessionFrame::new(0), SessionBeat::default(), 2.0, rate)
        .expect("anchor");
    let second = first
        .retarget_tempo(SessionFrame::new(117), 1.0)
        .expect("step");
    let anchors = [first, second];
    let output = OutputContext::new(
        SessionFrame::new(0)..SessionFrame::new(512),
        rate,
        SessionEpoch::new(0),
        None,
    )
    .expect("range");
    let context = RenderContext::new(output, &anchors).expect("spans");
    let slice = context
        .for_output_range(91..400)
        .expect("slice across step");
    assert_eq!(slice.tempos(), &anchors);
    assert_eq!(slice.anchor_at(SessionFrame::new(116)), Some(first));
    assert_eq!(slice.anchor_at(SessionFrame::new(117)), Some(second));
    let tail = context.for_output_range(118..512).expect("tail");
    assert_eq!(tail.tempos(), &[second]);
    assert_eq!(
        tail.beat_at(SessionFrame::new(250)),
        context.beat_at(SessionFrame::new(250))
    );
    assert!(context.for_output_range(0..513).is_none());
}
