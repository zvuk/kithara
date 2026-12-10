use kithara_play::Track;
use kithara_signal::FrameCount;
use kithara_test_utils::kithara;

use super::fixtures::sounding;
use crate::LinkedPlayer;

/// A lane whose ring lead is full has one more packet rendered, so a batch's
/// lead is that lane's prepared frontier. A shared tempo proposal is voted for
/// in a lane service before its frame: placed on the batch lead it is due the
/// moment a full lane first reads it and expires before its peers vote.
#[kithara::test]
fn a_shared_tempo_frame_leaves_a_full_lane_its_packet_to_vote_in() {
    let (deck, control, mut rig, _) = sounding();
    let (ring, latency, packet) = (
        FrameCount::new(5_631),
        FrameCount::new(64),
        FrameCount::new(512),
    );
    control.edit(|script| {
        script.snapshot.ring_depth = ring;
        script.snapshot.engine_latency = latency;
        script.snapshot.packet = packet;
    });
    let (admission, batch, bounds) = rig.run_pass(|_out, pass| {
        (
            pass.admission_frame(),
            LinkedPlayer::lead(&deck, pass.delivery).expect("a sounding lane leads its batches"),
            Track::tempo_bounds(&deck, pass),
        )
    });
    let batch_frames = rig.delivery.get() + ring.get() + latency.get();

    assert_eq!(
        batch,
        FrameCount::new(batch_frames),
        "a batch lead is the delivery, the ring and the engine latency"
    );
    assert_eq!(bounds.participants, 1);
    assert_eq!(
        bounds.earliest,
        admission + batch + packet,
        "the shared frame lies one lane packet beyond the batch lead"
    );
}
