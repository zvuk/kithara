use std::num::NonZeroUsize;

use kithara_audio::TrackFailureKind;
use kithara_command::Target;

use super::*;
use crate::Bound;

#[kithara::test]
fn a_late_lane_answer_is_published_with_its_owner_turn() {
    let mut rig = rig();
    let (mut track, mut inbox) = prepared_track();
    track.seat = Seat::Unseated;
    let seq = in_pass(&mut rig, frame(0), |out| {
        track.cue(Duration::from_secs(2), SpeedCurve::Constant(1.0), out)
    })
    .expect("cue admitted")
    .expect("native cue sequence");
    let segment = track.segment.id;
    let bound = Bound::AtOrAfter(frame(128));
    in_pass(&mut rig, frame(0), |out| track.tick(frame(0), out));
    assert_eq!(track_entry(&track, &mut rig, bound), None);
