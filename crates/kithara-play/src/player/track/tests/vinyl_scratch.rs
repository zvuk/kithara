use kithara_platform::CancelToken;
use kithara_render::LaneCommand;

use super::{
    A, DeckEvent, FrameCount, LaneFrame, PlayError, PlaybackFault, Player, Position, Rejection,
    Rig, SpeedCurve, Track, TrackCommand, TrackReceipt, TrackStatus, command_at_zero, frame,
    in_pass, kithara, lane_applied, lane_commands, playing_prepared, rig, seated, track,
};
use crate::player::scratch::{ScratchCommand, ScratchRefusal, ScratchRoute, ZeroSpeedBehavior};

fn platter(speed: f32) -> ScratchCommand {
    ScratchCommand::Platter {
        speed,
        zero: ZeroSpeedBehavior::DronePad,
    }
}

fn send_scratch(player: &mut Track, rig: &mut Rig, command: ScratchCommand, at: i64) {
    in_pass(rig, frame(0), |out| {
        player.apply_scratch(command, frame(at), out)
    })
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
    let result = in_pass(&mut rig, frame(0), |out| {
        player.apply_scratch(platter(-1.0), frame(12), out)
    });
    assert!(matches!(
        result,
        Err(PlayError::Scratch(ScratchRefusal::Uncached))
    ));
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
    assert_eq!(
        request.route,
        ScratchRoute::Vinyl {
            speed: -1.25,
            zero: ZeroSpeedBehavior::DronePad,
        }
    );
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
    assert!(
        matches!(due.commands(), [request] if matches!(request.route, ScratchRoute::Warp { .. }))
    );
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
    inbox
        .next_due(frame(0), 16)
        .expect("replacement")
        .refuse(ScratchRefusal::Uncached);
    let state = player.scratch_snapshot();
    assert_eq!(state.pending, 0);
    assert_eq!(
        state.rejected,
        Some(Rejection::Refused(ScratchRefusal::Uncached))
    );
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
    assert!(matches!(
        result,
        Err(PlayError::Scratch(ScratchRefusal::Retired))
    ));
}

#[kithara::test]
fn wide_crosses_the_floor_without_an_intermediate_receipt() {
    let (mut player, mut lane) = playing_prepared(Position::ZERO);
    let mut rig = rig();
    let mut inbox = player.bind_scratch(&CancelToken::never());
    for (at, speed) in [(12, 0.06), (14, 0.0), (16, 1.25)] {
        send_scratch(
            &mut player,
            &mut rig,
            ScratchCommand::Wide {
                speed,
                zero: ZeroSpeedBehavior::Silence,
            },
            at,
        );
    }
    assert_eq!(player.scratch_snapshot().pending, 3);
    inbox.drain();
    for at in [12, 14, 16] {
        let due = inbox.next_due(frame(at), 1).expect("scheduled WIDE edit");
        assert_eq!(due.at(), frame(at));
        due.apply(80.25);
    }
    assert_eq!(player.scratch_snapshot().pending, 0);
    assert_eq!(player.projected_settings().speed(), 1.25);
    assert_eq!(player.segment.speed, 1.25);
    assert_eq!(player.snapshot().speed, 1.25);
    command_at_zero(
        &mut player,
        &mut rig,
        TrackCommand::Seek {
            to: Position::from_secs(2),
        },
    );
    assert!(matches!(
        lane_commands(&mut lane).as_slice(),
        [LaneCommand::Segment { speed: SpeedCurve::Constant(speed), .. }] if *speed == 1.25
    ));
}

#[kithara::test]
fn terminal_events_retire_the_current_gesture() {
    let at = frame(20);
    for event in [
        DeckEvent::Failed {
            slot: A,
            at,
            fault: PlaybackFault::Source(kithara_audio::TrackFailureKind::SourceCancelled),
        },
        DeckEvent::Ended { slot: A, at },
        DeckEvent::Faded { slot: A, at },
    ] {
        let mut player = playing();
        let mut rig = rig();
        let mut inbox = player.bind_scratch(&CancelToken::never());
        send_scratch(&mut player, &mut rig, platter(-1.0), 12);
        inbox.drain();
        let due = inbox.next_due(frame(12), 1).expect("platter");
        in_pass(&mut rig, at, |out| {
            player.settle(TrackReceipt::Event(event), out)
        });
        assert!(due.commands().iter().all(|edit| edit.cancel.is_cancelled()));
        due.apply(18.5);
        assert_eq!(player.scratch_snapshot(), crate::ScratchSnapshot::default());
    }
}

#[kithara::test]
#[case::jump(false, true)]
#[case::align(true, true)]
#[case::refused_jump(false, false)]
#[case::refused_align(true, false)]
fn relocation_retires_only_on_confirmed_landing(#[case] align: bool, #[case] applied: bool) {
    let (mut player, mut lane) = playing_prepared(Position::ZERO);
    let mut rig = rig();
    let mut inbox = player.bind_scratch(&CancelToken::never());
    send_scratch(&mut player, &mut rig, platter(-1.0), 12);
    inbox.drain();
    let due = inbox.next_due(frame(12), 1).expect("platter");
    let token = due.commands().first().expect("request").cancel.clone();
    due.apply(20.0);
    let at = frame(96_000);
    let to = Position::from_secs(1);
    let command = if align {
        TrackCommand::Align {
            to,
            speed: SpeedCurve::Constant(1.5),
            at,
        }
    } else {
        TrackCommand::Jump { to, at }
    };
    command_at_zero(&mut player, &mut rig, command);
    assert!(!token.is_cancelled());
    lane.drain();
    let start = LaneFrame {
        segment: player.segment.id,
        frame: 0,
    };
    let due = lane.next_due(start, 96_001).expect("relocation");
    if applied {
        due.apply(lane_applied(None, None));
    } else {
        due.refuse(kithara_audio::TrackFailureKind::SourceCancelled);
    }
    player.settle_lane();
    player.advance_scratch(frame(95_999));
    assert!(!token.is_cancelled());
    player.advance_scratch(at);
    assert_eq!(token.is_cancelled(), applied);
}

#[kithara::test]
#[case::align_after_warp(60, true, false, 1.5)]
#[case::align_before_warp(80, false, false, 1.25)]
#[case::warp_before_align(60, false, false, 1.5)]
#[case::late_align(80, false, true, 1.25)]
fn seek_inherits_the_last_speed_by_frame(
    #[case] warp_at: i64,
    #[case] drain_align: bool,
    #[case] drain_warp: bool,
    #[case] expected: f32,
) {
    let (mut player, mut lane) = playing_prepared(Position::ZERO);
    player.geometry.declick = FrameCount::new(32);
    let mut rig = rig();
    let mut inbox = player.bind_scratch(&CancelToken::never());
    send_scratch(
        &mut player,
        &mut rig,
        ScratchCommand::Wide {
            speed: 1.25,
            zero: ZeroSpeedBehavior::Silence,
        },
        warp_at,
    );
    inbox.drain();
    let warp = inbox.next_due(frame(warp_at), 1).expect("Warp");
    command_at_zero(
        &mut player,
        &mut rig,
        TrackCommand::Align {
            to: Position::from_secs(1),
            speed: SpeedCurve::Constant(1.5),
            at: frame(100),
        },
    );
    lane.drain();
    let start = LaneFrame {
        segment: player.segment.id,
        frame: 68,
    };
    let align = lane.next_due(start, 1).expect("Align");
    if drain_warp {
        warp.apply(80.25);
        player.settle_lane();
        assert_eq!(player.projected_settings().speed(), expected);
        align.apply(lane_applied(None, None));
    } else {
        align.apply(lane_applied(None, None));
        if drain_align {
            player.settle_lane();
        }
        warp.apply(80.25);
    }
    player.settle_lane();
    assert_eq!(player.projected_settings().speed(), expected);
    player.advance_scratch(frame(100));
    command_at_zero(
        &mut player,
        &mut rig,
        TrackCommand::Seek {
            to: Position::from_secs(2),
        },
    );
    assert!(matches!(
        lane_commands(&mut lane).as_slice(),
        [LaneCommand::Segment { speed: SpeedCurve::Constant(speed), .. }] if *speed == expected
    ));
}

#[kithara::test]
#[case::overlap(110, 110)]
#[case::adjacent(132, 100)]
fn scratch_ends_at_the_first_effective_landing(#[case] second: i64, #[case] exit: i64) {
    let (mut player, mut lane) = playing_prepared(Position::ZERO);
    player.geometry.declick = FrameCount::new(32);
    let mut rig = rig();
    let mut inbox = player.bind_scratch(&CancelToken::never());
    send_scratch(&mut player, &mut rig, platter(-1.0), 12);
    inbox.drain();
    let due = inbox.next_due(frame(12), 1).expect("platter");
    let token = due.commands().first().expect("request").cancel.clone();
    due.apply(20.0);
    for at in [100, second] {
        command_at_zero(
            &mut player,
            &mut rig,
            TrackCommand::Jump {
                to: Position::from_secs(1),
                at: frame(at),
            },
        );
    }
    lane.drain();
    let start = LaneFrame {
        segment: player.segment.id,
        frame: 0,
    };
    for _ in 0..2 {
        lane.next_due(start, 133)
            .expect("jump")
            .apply(lane_applied(None, None));
    }
    player.settle_lane();
    player.advance_scratch(frame(exit - 1));
    assert!(!token.is_cancelled());
    player.advance_scratch(frame(exit));
    assert!(token.is_cancelled());
}

#[kithara::test]
#[case::confirmed_before_landing(80, true, true)]
#[case::confirmed_after_landing(120, true, false)]
#[case::queued_before_landing(80, false, true)]
#[case::queued_after_landing(120, false, false)]
fn jump_only_retires_gestures_that_start_by_landing(
    #[case] start: i64,
    #[case] jump_first: bool,
    #[case] cancelled: bool,
) {
    let (mut player, mut lane) = playing_prepared(Position::ZERO);
    player.geometry.declick = FrameCount::new(32);
    let mut rig = rig();
    let mut inbox = player.bind_scratch(&CancelToken::never());
    if !jump_first {
        send_scratch(&mut player, &mut rig, platter(-1.0), start);
    }
    command_at_zero(
        &mut player,
        &mut rig,
        TrackCommand::Jump {
            to: Position::from_secs(1),
            at: frame(100),
        },
    );
    lane.drain();
    let from = LaneFrame {
        segment: player.segment.id,
        frame: 68,
    };
    lane.next_due(from, 1)
        .expect("jump")
        .apply(lane_applied(None, None));
    player.settle_lane();
    if jump_first {
        send_scratch(&mut player, &mut rig, platter(-1.0), start);
    } else if start > 100 {
        player.advance_scratch(frame(100));
    }
    inbox.drain();
    let due = inbox.next_due(frame(start), 1).expect("platter");
    let token = due.commands().first().expect("request").cancel.clone();
    due.apply(20.0);
    player.settle_lane();
    player.advance_scratch(frame(start));
    assert!(!token.is_cancelled());
    player.advance_scratch(frame(start.max(100)));
    assert_eq!(token.is_cancelled(), cancelled);
}

#[kithara::test]
#[case::warp_then_platter(true, false)]
#[case::platter_then_platter(false, false)]
#[case::reverse_submission(true, true)]
fn jump_retires_only_the_gesture_before_landing(#[case] warp: bool, #[case] reverse: bool) {
    let (mut player, mut lane) = playing_prepared(Position::ZERO);
    player.geometry.declick = FrameCount::new(32);
    let mut rig = rig();
    let mut inbox = player.bind_scratch(&CancelToken::never());
    let first = if warp {
        ScratchCommand::Wide {
            speed: 1.25,
            zero: ZeroSpeedBehavior::Silence,
        }
    } else {
        platter(-1.0)
    };
    let mut edits = [(first, 60), (platter(0.5), 120)];
    if reverse {
        edits.reverse();
    }
    for (command, at) in edits {
        send_scratch(&mut player, &mut rig, command, at);
    }
    command_at_zero(
        &mut player,
        &mut rig,
        TrackCommand::Jump {
            to: Position::from_secs(1),
            at: frame(100),
        },
    );
    inbox.drain();
    let early = inbox.next_due(frame(60), 1).expect("first edit");
    let token = early.commands().first().expect("request").cancel.clone();
    early.apply(24.5);
    lane.drain();
    let from = LaneFrame {
        segment: player.segment.id,
        frame: 68,
    };
    lane.next_due(from, 1)
        .expect("jump")
        .apply(lane_applied(None, None));
    player.settle_lane();
    player.advance_scratch(frame(99));
    assert!(!token.is_cancelled());
    player.advance_scratch(frame(100));
    assert!(token.is_cancelled());
    let state = player.scratch_snapshot();
    assert_eq!(state.pending, 1);
    assert!(state.applied.is_none());
    let later = inbox.next_due(frame(120), 1).expect("future platter");
    assert!(
        later
            .commands()
            .iter()
            .all(|edit| !edit.cancel.is_cancelled())
    );
    later.apply(87.5);
    let state = player.scratch_snapshot();
    assert_eq!(state.pending, 0);
    assert_eq!(state.applied.expect("platter").at, frame(120));
}

#[kithara::test]
fn late_receipt_before_jump_cannot_consume_a_future_scrub() {
    let (mut player, mut lane) = playing_prepared(Position::ZERO);
    player.geometry.declick = FrameCount::new(32);
    let mut rig = rig();
    let mut inbox = player.bind_scratch(&CancelToken::never());
    send_scratch(&mut player, &mut rig, platter(0.0), 60);
    send_scratch(
        &mut player,
        &mut rig,
        ScratchCommand::Scrub {
            cursor_frames: 500.5,
            zero: ZeroSpeedBehavior::DronePad,
        },
        120,
    );
    command_at_zero(
        &mut player,
        &mut rig,
        TrackCommand::Jump {
            to: Position::from_secs(1),
            at: frame(100),
        },
    );
    inbox.drain();
    let early = inbox.next_due(frame(60), 1).expect("held receipt");
    lane.drain();
    let from = LaneFrame {
        segment: player.segment.id,
        frame: 68,
    };
    lane.next_due(from, 1)
        .expect("jump")
        .apply(lane_applied(None, None));
    player.settle_lane();
    player.advance_scratch(frame(100));
    assert!(
        early
            .commands()
            .iter()
            .all(|edit| edit.cancel.is_cancelled())
    );
    early.apply(12.5);
    let state = player.scratch_snapshot();
    assert_eq!(state.pending, 1);
    assert!(state.answered.is_none());
    let scrub = inbox.next_due(frame(120), 1).expect("scrub");
    assert!(
        scrub
            .commands()
            .iter()
            .all(|edit| !edit.cancel.is_cancelled())
    );
    scrub.apply(500.5);
    assert_eq!(
        player
            .scratch_snapshot()
            .applied
            .expect("scrub")
            .cursor_frames,
        500.5
    );
}
