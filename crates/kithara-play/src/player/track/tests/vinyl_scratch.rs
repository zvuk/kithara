use kithara_platform::CancelToken;

use super::*;
use crate::player::scratch::{
    ScratchCommand, ScratchRefusal, ScratchRoute, ZeroSpeedBehavior,
};

fn platter(speed: f32) -> ScratchCommand {
    ScratchCommand::Platter {
        speed,
        zero: ZeroSpeedBehavior::DronePad,
    }
}

fn send_scratch(player: &mut Track, rig: &mut Rig, command: ScratchCommand, at: i64) {
    in_pass(rig, frame(0), |out| player.apply_scratch(command, frame(at), out))
        .expect("valid scratch edit");
}

fn playing() -> Track {
    let mut player = track(A);
    player.seat = seated(A);
    player.status = TrackStatus::Playing { since: frame(0) };
    player
}

#[kithara::test]
fn no_reader_preserves_warp() {
    let mut player = playing();
    let mut rig = rig();
    let before = player.snapshot();
    let result = in_pass(&mut rig, frame(0), |out| player.apply_scratch(platter(-1.0), frame(12), out));
    assert!(matches!(result, Err(PlayError::Scratch(ScratchRefusal::Uncached))));
    assert_eq!(player.snapshot().speed, before.speed);
    assert_eq!(player.snapshot().status, before.status);
}

#[kithara::test]
fn platter_uses_the_session_clock_and_only_receipts_move_the_cursor() {
    let mut player = playing();
    let mut rig = rig();
    let mut inbox = player.bind_scratch(&CancelToken::never());
    send_scratch(&mut player, &mut rig, platter(-1.25), 12);
    inbox.drain();
    assert!(inbox.next_due(frame(0), 12).is_none());
    let due = inbox.next_due(frame(12), 1).expect("scheduled platter");
    let request = due.commands().first().expect("one platter command");
    assert_eq!(request.item, player.item);
    assert_eq!(request.segment, player.segment.id);
    assert_eq!(request.route, ScratchRoute::Vinyl {
        speed: -1.25,
        zero: ZeroSpeedBehavior::DronePad,
    });
    assert!(player.scratch_snapshot().applied.is_none());
    due.apply(100.25);
    let state = player.scratch_snapshot();
    assert_eq!(state.applied.expect("applied").cursor_frames, 100.25);
    assert_eq!(state.pending, 0);
    send_scratch(
        &mut player,
        &mut rig,
        ScratchCommand::Wide {
            speed: kithara_sync::MIN_SPEED,
            zero: ZeroSpeedBehavior::Silence,
        },
        20,
    );
    inbox.drain();
    let due = inbox.next_due(frame(13), 8).expect("return to Warp");
    assert!(matches!(due.commands(), [request] if matches!(request.route, ScratchRoute::Warp { .. })));
    due.apply(90.25);
    let applied = player.scratch_snapshot().applied.expect("anchor");
    assert_eq!(applied.cursor_frames, 90.25);
    assert_eq!(applied.at, frame(20));
}

#[kithara::test]
fn cancelled_receipt_cannot_replace_a_new_request() {
    let mut player = playing();
    let mut rig = rig();
    let mut inbox = player.bind_scratch(&CancelToken::never());
    send_scratch(&mut player, &mut rig, platter(0.0), 12);
    inbox.drain();
    let old = inbox.next_due(frame(0), 16).expect("old command");
    command_at_zero(&mut player, &mut rig, TrackCommand::Supersede);
    assert!(old.commands().iter().all(|edit| edit.cancel.is_cancelled()));
    send_scratch(&mut player, &mut rig, platter(-2.0), 12);
    old.apply(42.0);
    assert!(player.scratch_snapshot().applied.is_none());
    assert_eq!(player.scratch_snapshot().pending, 1);
    inbox.drain();
    inbox.next_due(frame(0), 16).expect("replacement").refuse(ScratchRefusal::Uncached);
    let state = player.scratch_snapshot();
    assert_eq!(state.pending, 0);
    assert_eq!(state.rejected, Some(Rejection::Refused(ScratchRefusal::Uncached)));
    assert!(state.applied.is_none());
}

#[kithara::test]
fn parent_cancellation_retires_scrub_and_refuses_new_motion() {
    let mut player = playing();
    let mut rig = rig();
    let parent = CancelToken::never().child();
    let mut inbox = player.bind_scratch(&parent);
    send_scratch(
        &mut player,
        &mut rig,
        ScratchCommand::Scrub {
            cursor_frames: 71.5,
            zero: ZeroSpeedBehavior::DronePad,
        },
        12,
    );
    inbox.drain();
    let due = inbox.next_due(frame(0), 16).expect("scrub");
    parent.cancel();
    assert!(due.commands().iter().all(|edit| edit.cancel.is_cancelled()));
    due.apply(71.5);
    assert_eq!(player.scratch_snapshot(), crate::ScratchSnapshot::default());
    let result = in_pass(&mut rig, frame(0), |out| {
        player.apply_scratch(platter(0.5), frame(22), out)
    });
    assert!(matches!(result, Err(PlayError::Scratch(ScratchRefusal::Retired))));
}
