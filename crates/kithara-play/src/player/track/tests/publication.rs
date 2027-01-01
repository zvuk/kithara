use std::num::NonZeroU64;

use kithara_audio::TrackFailureKind;
use kithara_command::{Publication, PublicationState};
use kithara_render::LaneApplied;
use kithara_signal::ExponentialApproach;

use super::*;

const TARGET: i64 = 1_000_000;

fn sounding() -> (Track, Inbox<LaneProtocol>) {
    let (mut track, inbox) = prepared_track();
    track.status = TrackStatus::Playing { since: frame(0) };
    track.mark = Some(SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: 0,
        },
        position: Position::ZERO,
    });
    (track, inbox)
}

fn propose(track: &mut Track, rig: &mut Rig) -> Seq {
    command_at_zero(
        track,
        rig,
        TrackCommand::AdmitSpeed {
            speed: SpeedCurve::Constant(2.0),
            at: frame(TARGET),
        },
    )
    .expect("one candidate sequence")
}

fn prepare(track: &Track, inbox: &mut Inbox<LaneProtocol>) {
    inbox.prepare_timed(
        LaneFrame {
            segment: track.segment.id,
            frame: 0,
        },
        |_| Ok(()),
    );
}

fn tick(track: &mut Track, rig: &mut Rig) {
    in_pass(rig, frame(0), |out| track.tick(frame(0), out));
}

fn settle_deck(track: &mut Track, rig: &mut Rig, receipt: Receipt<DeckProtocol>) -> Settled {
    let seq = receipt.seq();
    let (outcome, mut batch) = receipt.into();
    in_pass(rig, frame(0), |out| {
        track.settle(
            TrackReceipt::Deck {
                seq,
                outcome: &outcome,
                batch: &mut batch,
            },
            out,
        )
    })
}

#[kithara::test]
fn a_ready_candidate_changes_projection_only_when_the_owner_publishes() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let credits = track.lane.available();
    let seq = propose(&mut track, &mut rig);
    assert_eq!(track.projected().speed(), 1.0);
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .all(|op| op.seq != seq)
    );
    prepare(&track, &mut inbox);
    assert_eq!(track.projected().speed(), 1.0);
    tick(&mut track, &mut rig);
    assert_eq!(track.projected().speed(), 2.0);
    let at = LaneFrame {
        segment: track.segment.id,
        frame: u64::try_from(TARGET).expect("positive target"),
    };
    let due = inbox.next_due(at, 1).expect("accepted exact frame");
    assert_eq!(due.seq(), seq);
    assert_eq!(due.at(), at);
    assert!(matches!(
        due.commands(),
        [LaneCommand::SetSpeed(SpeedCurve::Constant(2.0))]
    ));
    due.apply(LaneApplied {
        source_basis: None,
        engine_latency: FrameCount::new(0),
        ready: None,
    });
    tick(&mut track, &mut rig);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Applied { seq: actual, at: actual_at }) if actual == seq && actual_at == at)
    );
    assert!(track.lane_receipt().is_none());
    assert_eq!(track.lane.available(), credits);
}

#[kithara::test]
#[case::refused(false)]
#[case::closed(true)]
fn candidate_refusal_returns_one_real_receipt_and_keeps_settings(#[case] closed: bool) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let credits = track.lane.available();
    let seq = propose(&mut track, &mut rig);
    if closed {
        drop(inbox);
    } else {
        inbox.prepare_timed(
            LaneFrame {
                segment: track.segment.id,
                frame: 0,
            },
            |_| Err(TrackFailureKind::Render),
        );
    }
    tick(&mut track, &mut rig);
    assert_eq!(track.projected().speed(), 1.0);
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .all(|op| op.seq != seq)
    );
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Rejected { seq: actual, .. }) if actual == seq)
    );
    assert!(track.lane_receipt().is_none());
    assert_eq!(track.lane.available(), credits);
}

#[derive(Clone, Copy, Debug)]
enum Conflict {
    Play,
    Pause,
    Seek,
    Align,
    Release,
    HostRate,
    Fade,
    PlayAfter,
}

#[kithara::test]
#[case::play_preparing(Conflict::Play, false)]
#[case::play_ready(Conflict::Play, true)]
#[case::pause_preparing(Conflict::Pause, false)]
#[case::pause_ready(Conflict::Pause, true)]
#[case::seek_preparing(Conflict::Seek, false)]
#[case::seek_ready(Conflict::Seek, true)]
#[case::align_preparing(Conflict::Align, false)]
#[case::align_ready(Conflict::Align, true)]
#[case::release_preparing(Conflict::Release, false)]
#[case::release_ready(Conflict::Release, true)]
#[case::host_rate_preparing(Conflict::HostRate, false)]
#[case::host_rate_ready(Conflict::HostRate, true)]
#[case::fade_preparing(Conflict::Fade, false)]
#[case::fade_ready(Conflict::Fade, true)]
#[case::chain_preparing(Conflict::PlayAfter, false)]
#[case::chain_ready(Conflict::PlayAfter, true)]
fn conflicting_transport_cancels_the_unpublished_candidate(
    #[case] kind: Conflict,
    #[case] ready: bool,
) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let seq = propose(&mut track, &mut rig);
    if ready {
        prepare(&track, &mut inbox);
    }
    let command = match kind {
        Conflict::Play => TrackCommand::Play { at: When::Next },
        Conflict::Pause => TrackCommand::Pause { at: When::Next },
        Conflict::Seek => TrackCommand::Seek {
            to: Position::from_secs(3),
        },
        Conflict::Align => TrackCommand::Align {
            to: Position::from_secs(3),
            speed: SpeedCurve::Constant(1.5),
            at: frame(TARGET + 100_000),
        },
        Conflict::Release => TrackCommand::Release,
        Conflict::HostRate => TrackCommand::SetHostRate {
            rate: mock::SAMPLE_RATE,
        },
        Conflict::Fade => TrackCommand::Fade {
            at: When::Next,
            envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
            dir: FadeDir::Out,
        },
        Conflict::PlayAfter => TrackCommand::PlayAfter { track: B },
    };
    command_at_zero(&mut track, &mut rig, command);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Rejected { seq: actual, reason: Rejection::Aborted }) if actual == seq)
    );
    assert!(track.lane_receipt().is_none());
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .all(|op| op.seq != seq)
    );
    if matches!(kind, Conflict::Align) {
        let When::At(at) = in_pass(&mut rig, frame(0), |out| {
            track.jump_when(frame(TARGET + 100_000), out)
        })
        .expect("native jump frame") else {
            panic!("fixed Align frame");
        };
        let due = inbox.next_due(at, 1).expect("one native Align batch");
        assert!(matches!(
            due.commands(),
            [
                LaneCommand::SetSpeed(SpeedCurve::Constant(1.5)),
                LaneCommand::Jump { .. }
            ]
        ));
        due.apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: None,
        });
    }
}

#[kithara::test]
#[case::late_pause(false)]
#[case::already_seated(true)]
fn refused_transport_preserves_the_ready_candidate(#[case] seat: bool) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let seq = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    let result = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            if seat {
                TrackCommand::Seat {
                    slot: B,
                    at: When::Next,
                }
            } else {
                TrackCommand::Pause {
                    at: When::At(frame(-1)),
                }
            },
            out,
        )
    });
    assert!(result.is_err());
    tick(&mut track, &mut rig);
    assert_eq!(track.projected().speed(), 2.0);
    let due = inbox
        .next_due(
            LaneFrame {
                segment: track.segment.id,
                frame: u64::try_from(TARGET).expect("positive target"),
            },
            1,
        )
        .expect("original candidate survives refusal");
    assert_eq!(due.seq(), seq);
    due.apply(LaneApplied {
        source_basis: None,
        engine_latency: FrameCount::new(0),
        ready: None,
    });
    tick(&mut track, &mut rig);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Applied { seq: actual, .. }) if actual == seq)
    );
    assert!(track.lane_receipt().is_none());
}

#[kithara::test]
fn a_delayed_owner_cannot_publish_after_the_native_deadline() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let credits = track.lane.available();
    let seq = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    let at = LaneFrame {
        segment: track.segment.id,
        frame: u64::try_from(TARGET).expect("target"),
    };
    assert!(inbox.next_due(at, 1).is_none());
    tick(&mut track, &mut rig);
    assert_eq!(track.projected().speed(), 1.0);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Rejected { seq: actual, reason: Rejection::Aborted }) if actual == seq)
    );
    assert!(track.lane_receipt().is_none());
    assert!(
        inbox
            .next_due(
                LaneFrame {
                    frame: at.frame + 1024,
                    ..at
                },
                1
            )
            .is_none()
    );
    tick(&mut track, &mut rig);
    assert!(track.lane_receipt().is_none());
    assert_eq!(track.lane.available(), credits);
}

#[kithara::test]
fn accepted_speed_retains_its_native_obligation_before_conflicting_seek() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let seq = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    let credits = track.lane.available();
    let scope = rig.scope;
    let deck_credits = rig.ring.scope(scope).expect("scope").available();
    let segment = track.segment.id;
    let result = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::Seek {
                to: Position::from_secs(3),
            },
            out,
        )
    });
    assert!(matches!(result, Err(PlayError::NotReady)));
    assert_eq!(track.segment.id, segment);
    assert_eq!(track.lane.available(), credits);
    assert_eq!(
        rig.ring.scope(scope).expect("scope").available(),
        deck_credits
    );
    inbox
        .next_due(
            LaneFrame {
                segment,
                frame: u64::try_from(TARGET).expect("target"),
            },
            1,
        )
        .expect("accepted speed remains executable")
        .apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: None,
        });
    tick(&mut track, &mut rig);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Applied { seq: actual, .. }) if actual == seq)
    );
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Seek {
            to: Position::from_secs(3),
        },
    );
    assert_ne!(track.segment.id, segment);
}

#[kithara::test]
#[case::current_target(SpeedCurve::Constant(1.0), 1.0)]
#[case::new_target(SpeedCurve::Constant(1.5), 1.5)]
#[case::curve(SpeedCurve::Ramp { to: 1.25, frames: NonZeroU64::new(128).expect("nonempty ramp") }, 1.25)]
fn an_immediate_speed_replaces_preparation_for_every_curve(
    #[case] speed: SpeedCurve,
    #[case] target: f32,
) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let old = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    let new = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::SetSpeed {
            speed,
            at: When::Next,
        },
    )
    .expect("immediate speed");
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Rejected { seq, reason: Rejection::Aborted }) if seq == old)
    );
    assert_eq!(track.projected().speed(), target);
    let due = inbox
        .next_due(
            LaneFrame {
                segment: track.segment.id,
                frame: 0,
            },
            1,
        )
        .expect("immediate native speed");
    assert_eq!(due.seq(), new);
    due.apply(LaneApplied {
        source_basis: None,
        engine_latency: FrameCount::new(0),
        ready: None,
    });
    tick(&mut track, &mut rig);
    assert!(matches!(track.lane_receipt(), Some(Settled::Applied { seq, .. }) if seq == new));
    assert!(track.lane_receipt().is_none());
}

#[kithara::test]
fn ordinary_timed_speeds_publish_the_native_plan_before_the_next_edit() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let first = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::SetSpeed {
            speed: SpeedCurve::Constant(1.5),
            at: When::At(frame(TARGET)),
        },
    )
    .expect("first native programme");
    assert!(track.lane_commands.admission.is_none());
    assert_eq!(track.projected().speed(), 1.5);
    assert_eq!(
        track
            .planned_law(frame(TARGET))
            .expect("accepted native law"),
        SpeedCurve::Constant(1.5)
    );
    let second = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::SetSpeed {
            speed: SpeedCurve::Constant(1.25),
            at: When::At(frame(TARGET + 128)),
        },
    )
    .expect("next programme builds on accepted history");
    assert_eq!(track.projected().speed(), 1.25);
    let level = |speed| ExponentialApproach::new(speed, speed, 0.0).expect("constant physical law");
    assert_eq!(
        track
            .planned_law(frame(TARGET))
            .expect("complete accepted suffix"),
        SpeedCurve::ApproachSteps(vec![(0, level(1.5)), (128, level(1.25))].into())
    );
    assert_eq!(
        track
            .planned_law(frame(TARGET + 128))
            .expect("next native law"),
        SpeedCurve::Constant(1.25)
    );
    assert!(!inbox.has_proposals());
    inbox.prepare_timed(
        LaneFrame {
            segment: track.segment.id,
            frame: 0,
        },
        |_| panic!("ordinary lane batches do not enter shared admission"),
    );
    for (seq, frame) in [(first, TARGET), (second, TARGET + 128)] {
        let at = LaneFrame {
            segment: track.segment.id,
            frame: u64::try_from(frame).expect("positive target"),
        };
        let due = inbox.next_due(at, 1).expect("exact native application");
        assert_eq!(due.seq(), seq);
        assert_eq!(due.at(), at);
        due.apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: None,
        });
    }
    track.settle_lane();
    for seq in [first, second] {
        assert!(
            matches!(track.lane_receipt(), Some(Settled::Applied { seq: actual, .. }) if actual == seq)
        );
    }
    assert!(track.lane_receipt().is_none());
}

#[kithara::test]
#[case::unchanged(Pitch::default())]
#[case::changed(Pitch::HELD)]
fn controls_admission_and_apply_both_refuse_a_published_obligation(#[case] pitch: Pitch) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    let change = TrackSettingsChange::Controls(kithara_warp::WarpControlsChange::Pitch(pitch));
    in_pass(&mut rig, frame(0), |out| {
        assert!(matches!(
            track.admit(change, When::Next, out),
            Err(PlayError::NotReady)
        ));
        assert!(matches!(
            track.apply(TrackCommand::Configure(change, When::Next), out),
            Err(PlayError::NotReady)
        ));
    });
    assert_eq!(track.projected().controls().pitch(), Pitch::default());
    assert!(track.speed_unanswered());
}

#[kithara::test]
#[case::unchanged(false)]
#[case::sent(true)]
fn only_sent_controls_cancel_unpublished_speed(#[case] changed: bool) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let seq = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    let pitch = if changed {
        Pitch::HELD
    } else {
        Pitch::default()
    };
    let change = TrackSettingsChange::Controls(kithara_warp::WarpControlsChange::Pitch(pitch));
    let sent = in_pass(&mut rig, frame(0), |out| {
        assert_eq!(
            track.admit(change, When::Next, out).expect("admission"),
            changed.then_some(0)
        );
        track
            .apply(TrackCommand::Configure(change, When::Next), out)
            .expect("apply")
    });
    assert_eq!(sent.is_some(), changed);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    if changed {
        assert!(
            matches!(track.lane_receipt(), Some(Settled::Rejected { seq: actual, reason: Rejection::Aborted }) if actual == seq)
        );
    } else {
        assert_eq!(track.projected().speed(), 2.0);
        assert!(track.speed_unanswered());
        assert!(track.lane_receipt().is_none());
    }
}

#[kithara::test]
#[case::fade(false)]
#[case::chain(true)]
fn stopping_transport_refuses_to_interrupt_a_published_speed(#[case] chain: bool) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    let command = if chain {
        TrackCommand::PlayAfter { track: B }
    } else {
        TrackCommand::Fade {
            at: When::Next,
            envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
            dir: FadeDir::Out,
        }
    };
    assert!(matches!(
        in_pass(&mut rig, frame(0), |out| track.apply(command, out)),
        Err(PlayError::NotReady)
    ));
    assert!(track.playback_commands.is_empty());
    assert!(track.speed_unanswered());
}

#[kithara::test]
fn an_outstanding_pause_refuses_new_speed_admission() {
    let (mut track, _inbox) = sounding();
    let mut rig = rig();
    command_at_zero(&mut track, &mut rig, TrackCommand::Pause { at: When::Next });
    assert!(matches!(track.status, TrackStatus::Playing { .. }));
    assert!(matches!(
        in_pass(&mut rig, frame(0), |out| track.apply(
            TrackCommand::AdmitSpeed {
                speed: SpeedCurve::Constant(2.0),
                at: frame(TARGET),
            },
            out
        )),
        Err(PlayError::NotReady)
    ));
    assert!(track.lane_commands.admission.is_none());
}

#[kithara::test]
fn a_ready_candidate_cannot_publish_from_a_paused_track() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    track.status = TrackStatus::Paused { at: Position::ZERO };
    tick(&mut track, &mut rig);
    assert_eq!(track.projected().speed(), 1.0);
    assert!(track.lane_commands.admission.is_none());
}

#[kithara::test]
#[case::faded(false)]
#[case::ended(true)]
fn terminal_deck_events_cancel_preparation_before_another_owner_tick(#[case] ended: bool) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let seq = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    let event = if ended {
        DeckEvent::Ended {
            slot: A,
            at: frame(128),
        }
    } else {
        DeckEvent::Faded {
            slot: A,
            at: frame(128),
        }
    };
    in_pass(&mut rig, frame(0), |out| {
        track.settle(TrackReceipt::Event(event), out)
    });
    assert!(track.lane_commands.admission.is_none());
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    assert_eq!(track.projected().speed(), 1.0);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Rejected { seq: actual, reason: Rejection::Aborted }) if actual == seq)
    );
    assert!(track.lane_receipt().is_none());
}

#[kithara::test]
#[case::queued(false)]
#[case::active_envelope(true)]
fn a_queued_or_active_fade_out_refuses_speed_admission_and_never_strands_faded_controls(
    #[case] active_envelope: bool,
) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let credits = track.lane.available();
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Fade {
            at: When::Next,
            envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
            dir: FadeDir::Out,
        },
    );
    if active_envelope {
        let receipt = answer_next(&mut rig, Ok(()));
        settle_deck(&mut track, &mut rig, receipt);
        assert!(track.playback_commands.is_empty());
        assert!(matches!(track.status, TrackStatus::Playing { .. }));
    }
    let (mut owner, mut participants) = Publication::new(std::num::NonZeroUsize::MIN);
    for command in [
        TrackCommand::AdmitSpeed {
            speed: SpeedCurve::Constant(2.0),
            at: frame(TARGET),
        },
        TrackCommand::ProposeSpeed {
            speed: SpeedCurve::Constant(2.0),
            at: frame(TARGET),
            participant: participants.pop().expect("vote"),
        },
    ] {
        let result = in_pass(&mut rig, frame(0), |out| track.apply(command, out));
        assert!(matches!(result, Err(PlayError::NotReady)));
    }
    assert_eq!(owner.publish(), Err(PublicationState::Aborted));
    assert!(track.lane_commands.admission.is_none());
    assert!(!track.speed_unanswered());
    assert!(!inbox.has_proposals());
    assert_eq!(track.lane.available(), credits);

    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    assert_eq!(track.projected().speed(), 1.0);
    assert!(!track.speed_unanswered());

    if !active_envelope {
        let receipt = answer_next(&mut rig, Ok(()));
        settle_deck(&mut track, &mut rig, receipt);
        let while_running = in_pass(&mut rig, frame(0), |out| {
            track.apply(
                TrackCommand::AdmitSpeed {
                    speed: SpeedCurve::Constant(2.0),
                    at: frame(TARGET),
                },
                out,
            )
        });
        assert!(matches!(while_running, Err(PlayError::NotReady)));
        assert!(track.lane_commands.admission.is_none());
    }

    in_pass(&mut rig, frame(0), |out| {
        track.settle(
            TrackReceipt::Event(DeckEvent::Faded {
                slot: A,
                at: frame(128),
            }),
            out,
        )
    });
    assert_eq!(track.status, TrackStatus::Faded { at: frame(128) });
    assert!(!track.speed_unanswered());

    let controls =
        TrackSettingsChange::Controls(kithara_warp::WarpControlsChange::Pitch(Pitch::HELD));
    in_pass(&mut rig, frame(0), |out| {
        assert_eq!(
            track
                .admit(controls, When::Next, out)
                .expect("controls admitted after Faded"),
            Some(0)
        );
        assert!(
            track
                .apply(TrackCommand::Configure(controls, When::Next), out)
                .expect("controls apply after Faded")
                .is_some()
        );
        assert!(
            track
                .apply(TrackCommand::Play { at: When::Next }, out)
                .expect("play after Faded")
                .is_some()
        );
        assert!(
            track
                .apply(
                    TrackCommand::Seek {
                        to: Position::from_secs(3),
                    },
                    out
                )
                .expect("seek after Faded")
                .is_some()
        );
    });
}

#[kithara::test]
#[case::fade_in_reverses_active_fade_out(true)]
#[case::rejected_queued_fade_out(false)]
fn reversing_or_rejecting_a_fade_out_reopens_speed_admission(#[case] reverse: bool) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Fade {
            at: When::Next,
            envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
            dir: FadeDir::Out,
        },
    );
    let while_queued = in_pass(&mut rig, frame(0), |out| {
        track.apply(
            TrackCommand::AdmitSpeed {
                speed: SpeedCurve::Constant(2.0),
                at: frame(TARGET),
            },
            out,
        )
    });
    assert!(matches!(while_queued, Err(PlayError::NotReady)));

    if reverse {
        let receipt = answer_next(&mut rig, Ok(()));
        settle_deck(&mut track, &mut rig, receipt);
        let while_active = in_pass(&mut rig, frame(0), |out| {
            track.apply(
                TrackCommand::AdmitSpeed {
                    speed: SpeedCurve::Constant(2.0),
                    at: frame(TARGET),
                },
                out,
            )
        });
        assert!(matches!(while_active, Err(PlayError::NotReady)));

        command_at_zero(
            &mut track,
            &mut rig,
            TrackCommand::Fade {
                at: When::Next,
                envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                dir: FadeDir::In,
            },
        );
        let before_fade_in_receipt = in_pass(&mut rig, frame(0), |out| {
            track.apply(
                TrackCommand::AdmitSpeed {
                    speed: SpeedCurve::Constant(2.0),
                    at: frame(TARGET),
                },
                out,
            )
        });
        assert!(matches!(before_fade_in_receipt, Err(PlayError::NotReady)));

        let receipt = answer_next(&mut rig, Ok(()));
        settle_deck(&mut track, &mut rig, receipt);
    } else {
        let receipt = answer_next(&mut rig, Err(DeckRefusal::Deferral));
        settle_deck(&mut track, &mut rig, receipt);
    }

    let seq = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    assert_eq!(track.projected().speed(), 2.0);
    let at = LaneFrame {
        segment: track.segment.id,
        frame: u64::try_from(TARGET).expect("positive target"),
    };
    inbox
        .next_due(at, 1)
        .expect("reopened speed candidate")
        .apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: None,
        });
    tick(&mut track, &mut rig);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Applied { seq: actual, .. }) if actual == seq)
    );
    assert!(track.lane_receipt().is_none());
}

#[kithara::test]
fn a_fade_receipt_after_faded_does_not_rearm_fade_exclusion() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Fade {
            at: When::Next,
            envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
            dir: FadeDir::Out,
        },
    );
    in_pass(&mut rig, frame(0), |out| {
        track.settle(
            TrackReceipt::Event(DeckEvent::Faded {
                slot: A,
                at: frame(128),
            }),
            out,
        )
    });
    assert_eq!(track.status, TrackStatus::Faded { at: frame(128) });
    let receipt = answer_next(&mut rig, Ok(()));
    settle_deck(&mut track, &mut rig, receipt);
    assert!(track.playback_commands.is_empty());
    assert!(!track.fading_out);

    command_at_zero(&mut track, &mut rig, TrackCommand::Play { at: When::Next });
    let receipt = answer_next(&mut rig, Ok(()));
    settle_deck(&mut track, &mut rig, receipt);
    assert!(matches!(track.status, TrackStatus::Playing { .. }));

    let seq = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    assert_eq!(track.projected().speed(), 2.0);
    let at = LaneFrame {
        segment: track.segment.id,
        frame: u64::try_from(TARGET).expect("positive target"),
    };
    inbox
        .next_due(at, 1)
        .expect("speed candidate after Faded and Start")
        .apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: None,
        });
    tick(&mut track, &mut rig);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Applied { seq: actual, .. }) if actual == seq)
    );
}

fn propose_shared(track: &mut Track, rig: &mut Rig) -> (Publication, Seq) {
    let (owner, mut participants) = Publication::new(std::num::NonZeroUsize::MIN);
    let seq = command_at_zero(
        track,
        rig,
        TrackCommand::ProposeSpeed {
            speed: SpeedCurve::Constant(2.0),
            at: frame(TARGET),
            participant: participants.pop().expect("vote"),
        },
    )
    .expect("one shared candidate");
    (owner, seq)
}

fn apply_target(track: &Track, inbox: &mut Inbox<LaneProtocol>) {
    let at = LaneFrame {
        segment: track.segment.id,
        frame: u64::try_from(TARGET).expect("positive target"),
    };
    inbox
        .next_due(at, 1)
        .expect("published shared frame")
        .apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: None,
        });
}

#[kithara::test]
fn a_shared_speed_published_before_its_receipt_settles_as_applied() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let (mut owner, seq) = propose_shared(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    owner.publish().expect("published by its votes");
    apply_target(&track, &mut inbox);
    let receipt = track.lane.receipt().expect("applied receipt");
    track.settle_lane_receipt(&receipt, true);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Applied { seq: actual, .. }) if actual == seq)
    );
    assert!(!track.speed_unanswered());
    assert_eq!(track.projected().speed(), 2.0);
}

#[kithara::test]
fn cancelling_a_published_shared_speed_accepts_it() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let (mut owner, seq) = propose_shared(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    owner.publish().expect("published by its votes");
    track.cancel_speed();
    assert!(track.speed_unanswered());
    assert_eq!(track.projected().speed(), 2.0);
    apply_target(&track, &mut inbox);
    tick(&mut track, &mut rig);
    assert!(
        matches!(track.lane_receipt(), Some(Settled::Applied { seq: actual, .. }) if actual == seq)
    );
}

#[kithara::test]
fn a_published_tempo_child_does_not_block_its_own_replacement() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let first = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    assert!(track.speed_unanswered());
    assert!(
        !track.pending_outside_tempo(),
        "the published child is the only open lane command"
    );
    let second = command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::AdmitSpeed {
            speed: SpeedCurve::Constant(1.5),
            at: frame(TARGET + 50_000),
        },
    )
    .expect("a later tempo replaces the published child");
    assert_ne!(second, first);
    assert!(track.speed_unanswered());
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .any(|operation| operation.seq == first && !operation.applied)
    );
    assert!(matches!(
        track.lane_commands.admission,
        Some(crate::player::publication::SpeedAdmission::Preparing(ref candidate))
            if candidate.seq == second && candidate.prior == Some(first)
    ));
}

#[kithara::test]
fn an_unrelated_lane_command_stays_outside_a_published_tempo_child() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    track
        .send_lane(
            LaneCommand::Jump {
                to: Duration::from_secs(1),
            },
            When::Next,
        )
        .expect("seek credit");
    let child = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    assert!(track.snapshot().pending_lane);
    assert!(
        track.pending_outside_tempo(),
        "the pending jump is not the published tempo child {child:?}"
    );
}

#[derive(Clone, Copy, Debug)]
enum ReplacementLoss {
    Guard,
    Abort,
    Receipt,
}

fn admit_later(track: &mut Track, rig: &mut Rig) -> Seq {
    command_at_zero(
        track,
        rig,
        TrackCommand::AdmitSpeed {
            speed: SpeedCurve::Constant(1.5),
            at: frame(TARGET + 50_000),
        },
    )
    .expect("a later tempo replaces the published child")
}

fn assert_prior_custody(track: &Track, prior: Seq) {
    assert!(
        track.speed_unanswered(),
        "the published child stays unanswered until its own receipt"
    );
    assert!(
        !track.pending_outside_tempo(),
        "the open prior is the published tempo child"
    );
    assert!(
        track.tempo_custody(),
        "custody lasts until the prior receipt"
    );
    assert!(matches!(
        track.lane_commands.admission,
        Some(crate::player::publication::SpeedAdmission::Awaiting(seq)) if seq == prior
    ));
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .any(|operation| operation.seq == prior && !operation.applied)
    );
    assert_eq!(track.projected().speed(), 2.0);
}

#[kithara::test]
#[case::guard(ReplacementLoss::Guard)]
#[case::abort(ReplacementLoss::Abort)]
#[case::receipt(ReplacementLoss::Receipt)]
fn abandoning_a_replacement_keeps_an_unreceipted_prior(#[case] loss: ReplacementLoss) {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let prior = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    assert_prior_custody(&track, prior);

    let replacement = match loss {
        ReplacementLoss::Abort => {
            let (mut owner, mut participants) = Publication::new(std::num::NonZeroUsize::MIN);
            let seq = command_at_zero(
                &mut track,
                &mut rig,
                TrackCommand::ProposeSpeed {
                    speed: SpeedCurve::Constant(1.5),
                    at: frame(TARGET + 50_000),
                    participant: participants.pop().expect("vote"),
                },
            )
            .expect("shared replacement");
            owner.withdraw().expect("unpublished replacement withdraws");
            assert_eq!(owner.state(), PublicationState::Aborted);
            seq
        }
        ReplacementLoss::Guard | ReplacementLoss::Receipt => admit_later(&mut track, &mut rig),
    };
    assert_ne!(replacement, prior);
    assert!(matches!(
        track.lane_commands.admission,
        Some(crate::player::publication::SpeedAdmission::Preparing(ref candidate))
            if candidate.seq == replacement && candidate.prior == Some(prior)
    ));

    match loss {
        ReplacementLoss::Guard => {
            track.status = TrackStatus::Paused { at: Position::ZERO };
            tick(&mut track, &mut rig);
        }
        ReplacementLoss::Abort => tick(&mut track, &mut rig),
        ReplacementLoss::Receipt => {
            inbox.prepare_timed(
                LaneFrame {
                    segment: track.segment.id,
                    frame: 0,
                },
                |_| Err(TrackFailureKind::Render),
            );
            track.settle_lane();
            assert!(matches!(
                track.lane_receipt(),
                Some(Settled::Rejected { seq, .. }) if seq == replacement
            ));
            assert!(track.lane_receipt().is_none());
        }
    }
    assert_prior_custody(&track, prior);

    apply_target(&track, &mut inbox);
    track.settle_lane();
    assert!(matches!(
        track.lane_receipt(),
        Some(Settled::Applied { seq, .. }) if seq == prior
    ));
    assert!(track.lane_receipt().is_none());
    assert!(!track.speed_unanswered());
    assert!(!track.pending_outside_tempo());
    assert!(!track.tempo_custody());
    assert!(track.lane_commands.admission.is_none());
    assert!(
        track
            .lane_commands
            .operations()
            .iter()
            .any(|operation| operation.seq == prior && operation.applied)
    );
}

#[kithara::test]
fn a_receipted_prior_stays_settled_when_its_replacement_is_invalidated() {
    let (mut track, mut inbox) = sounding();
    let mut rig = rig();
    let prior = propose(&mut track, &mut rig);
    prepare(&track, &mut inbox);
    tick(&mut track, &mut rig);
    let _replacement = admit_later(&mut track, &mut rig);
    apply_target(&track, &mut inbox);
    track.settle_lane();
    assert!(matches!(
        track.lane_receipt(),
        Some(Settled::Applied { seq, .. }) if seq == prior
    ));
    assert!(!track.speed_unanswered());
    assert!(track.lane_commands.admission.is_some());

    track.status = TrackStatus::Paused { at: Position::ZERO };
    tick(&mut track, &mut rig);
    assert!(!track.speed_unanswered());
    assert!(!track.tempo_custody());
    assert!(!track.pending_outside_tempo());
    assert!(track.lane_commands.admission.is_none());
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        task::{Wake, Waker},
    };

    use kithara_signal::SessionEpoch;

    use super::*;

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[kithara::test]
    #[case::same_epoch(false)]
    #[case::changed_epoch(true)]
    fn readiness_wakes_the_owner_and_epoch_change_refuses_publication(#[case] restart: bool) {
        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(wakes.clone());
        let (mut track, mut inbox) = sounding();
        let mut rig = rig();
        let output = mock::output(None).get();
        let mut deck = crate::DeckSnapshot {
            epoch: Some(SessionEpoch::new(1)),
            ..crate::DeckSnapshot::default()
        };
        let tempo = mock::planned_tempo();
        let mut with_owner = |deck: &crate::DeckSnapshot, track: &mut Track, command| {
            let pass = crate::DeckPass {
                mix: DeckMixSettings::default(),
                suspended: false,
                now: frame(0),
                delivery: FrameCount::new(0),
                deck_delivery: FrameCount::new(0),
                output: &output,
                deck,
                tempo_revision: None,
                planned_tempo: &tempo,
            };
            let deck_rig: &mut DeckRig<TestPools> = &mut rig;
            let mut scope = deck_rig.ring.scope(deck_rig.scope).expect("scope");
            let mut out = Outbox::new(&mut scope, &mut deck_rig.dispatcher)
                .in_pass(pass)
                .with_waker(waker.clone());
            if command {
                track
                    .apply(
                        TrackCommand::AdmitSpeed {
                            speed: SpeedCurve::Constant(2.0),
                            at: frame(TARGET),
                        },
                        &mut out,
                    )
                    .expect("candidate")
            } else {
                track.tick(frame(0), &mut out);
                None
            }
        };
        let seq = with_owner(&deck, &mut track, true).expect("candidate sequence");
        prepare(&track, &mut inbox);
        assert!(wakes.0.load(Ordering::SeqCst) > 0);
        if restart {
            deck.epoch = Some(SessionEpoch::new(2));
        }
        with_owner(&deck, &mut track, false);
        let at = LaneFrame {
            segment: track.segment.id,
            frame: u64::try_from(TARGET).expect("target"),
        };
        if restart {
            assert_eq!(track.projected().speed(), 1.0);
            assert!(inbox.next_due(at, 1).is_none());
            track.settle_lane();
            assert!(
                matches!(track.lane_receipt(), Some(Settled::Rejected { seq: actual, reason: Rejection::Aborted }) if actual == seq)
            );
        } else {
            assert_eq!(track.projected().speed(), 2.0);
            inbox
                .next_due(at, 1)
                .expect("accepted candidate")
                .apply(LaneApplied {
                    source_basis: None,
                    engine_latency: FrameCount::new(0),
                    ready: None,
                });
            track.settle_lane();
            assert!(
                matches!(track.lane_receipt(), Some(Settled::Applied { seq: actual, .. }) if actual == seq)
            );
        }
        assert!(track.lane_receipt().is_none());
    }

    struct InlinePreparation {
        inbox: std::sync::Mutex<Inbox<LaneProtocol>>,
        start: LaneFrame,
    }

    impl Wake for InlinePreparation {
        fn wake(self: Arc<Self>) {
            self.inbox
                .lock()
                .expect("worker inbox")
                .prepare_timed(self.start, |_| Ok(()));
        }
    }

    #[kithara::test]
    fn preparation_during_send_wakes_the_owner_before_its_first_poll() {
        let (mut track, inbox) = sounding();
        let worker = Arc::new(InlinePreparation {
            inbox: std::sync::Mutex::new(inbox),
            start: LaneFrame {
                segment: track.segment.id,
                frame: 0,
            },
        });
        let worker_waker = Waker::from(worker.clone());
        assert!(
            worker
                .inbox
                .lock()
                .expect("worker inbox")
                .poll_drain(&mut std::task::Context::from_waker(&worker_waker))
                .is_pending()
        );
        let wakes = Arc::new(Wakes::default());
        let mut rig = rig();
        let output = mock::output(None).get();
        let deck = crate::DeckSnapshot::default();
        let pass = crate::DeckPass {
            mix: DeckMixSettings::default(),
            suspended: false,
            now: frame(0),
            delivery: FrameCount::new(0),
            deck_delivery: FrameCount::new(0),
            output: &output,
            deck: &deck,
            tempo_revision: None,
            planned_tempo: &mock::planned_tempo(),
        };
        let deck_rig: &mut DeckRig<TestPools> = &mut rig;
        let mut scope = deck_rig.ring.scope(deck_rig.scope).expect("scope");
        let mut out = Outbox::new(&mut scope, &mut deck_rig.dispatcher)
            .in_pass(pass)
            .with_waker(Waker::from(wakes.clone()));
        let seq = track
            .apply(
                TrackCommand::AdmitSpeed {
                    speed: SpeedCurve::Constant(2.0),
                    at: frame(TARGET),
                },
                &mut out,
            )
            .expect("candidate")
            .expect("sequence");
        let Some(crate::player::publication::SpeedAdmission::Preparing(candidate)) =
            track.lane_commands.admission.as_ref()
        else {
            panic!("candidate is owned by Play")
        };
        assert_eq!(candidate.seq, seq);
        assert_eq!(candidate.decision.state(), PublicationState::Ready);
        assert_eq!(track.projected().speed(), 1.0);
        assert!(
            wakes.0.load(Ordering::SeqCst) > 0,
            "already-ready admission must schedule its owner"
        );
        track.tick(frame(0), &mut out);
        assert_eq!(track.projected().speed(), 2.0);
    }
}
