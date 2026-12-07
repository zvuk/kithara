use kithara_command::Target;

use super::*;

/// What a track publishes about its lane and its place on the deck.
#[derive(Clone, Debug, PartialEq)]
struct Published {
    slot: Option<Slot>,
    status: TrackStatus,
    duration: Option<Duration>,
    abr: bool,
    engine_latency: FrameCount,
    ring_depth: FrameCount,
    pending_lane: bool,
    attached: bool,
    declick: FrameCount,
}

fn published(track: &Track) -> Published {
    let snapshot = track.snapshot();
    Published {
        slot: snapshot.slot,
        status: snapshot.status,
        duration: snapshot.duration,
        abr: snapshot.abr.is_some(),
        engine_latency: snapshot.engine_latency,
        ring_depth: snapshot.ring_depth,
        pending_lane: snapshot.pending_lane,
        attached: snapshot.attached,
        declick: snapshot.declick,
    }
}

async fn open(track: &mut Track, rig: &mut Rig) -> Settled {
    let opened = opened_fixture(rig, "track").await;
    let receipt = rig
        .open(Ok(opened))
        .expect("the load reached the dispatcher");
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live deck scope")
}

fn lane_released(track: &mut Track, rig: &mut Rig) {
    rig.opens.drain();
    let due = rig.opens.next_due((), 1).expect("one lane release");
    assert!(matches!(due.commands(), [DispatcherCommand::Release(_)]));
    due.apply(Dispatched::Released);
    let receipt = rig.dispatcher.receipts().next().expect("release answer");
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live deck scope");
}

/// The track after its load went out: the lane geometry is known, nothing else is.
fn load_sent(idle: &Published, track: &Track) -> Published {
    let sent = published(track);
    assert!(sent.ring_depth > FrameCount::new(0));
    assert!(sent.declick > FrameCount::new(0));
    assert_eq!(
        sent,
        Published {
            status: TrackStatus::Loading,
            ring_depth: sent.ring_depth,
            declick: sent.declick,
            ..idle.clone()
        }
    );
    sent
}

#[kithara::test]
async fn a_seated_track_publishes_each_step_from_load_to_release() {
    let mut rig = rig();
    let mut track = track(A);
    let idle = published(&track);
    assert_eq!(
        idle,
        Published {
            slot: Some(A),
            status: TrackStatus::Idle,
            duration: None,
            abr: false,
            engine_latency: FrameCount::new(0),
            ring_depth: FrameCount::new(0),
            pending_lane: false,
            attached: false,
            declick: FrameCount::new(0),
        }
    );

    load(&mut track, &mut rig, Position::ZERO);
    let sent = load_sent(&idle, &track);

    open(&mut track, &mut rig).await;
    let opened = Published {
        duration: Some(Duration::from_millis(10)),
        attached: true,
        ..sent
    };
    assert_eq!(published(&track), opened, "the attach is on its way");

    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    let attached = Published {
        status: TrackStatus::Loaded,
        ..opened
    };
    assert_eq!(published(&track), attached);

    rig.with_outbox(|out| track.apply(TrackCommand::Release, out))
        .expect("live deck scope")
        .expect("the deck has room");
    assert_eq!(
        published(&track),
        attached,
        "the detach waits for its receipt"
    );

    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    let detached = Published {
        status: TrackStatus::Released,
        attached: false,
        ..attached
    };
    assert_eq!(
        published(&track),
        detached,
        "the slot and the track facts stay"
    );

    lane_released(&mut track, &mut rig);
    assert_eq!(published(&track), detached);
}

#[kithara::test]
async fn a_track_loaded_off_the_deck_publishes_its_seat_once_seated() {
    let mut rig = rig();
    let mut track = track(A);
    track.seat = Seat::Unseated;
    let unseated = published(&track);
    assert_eq!(unseated.slot, None);

    load(&mut track, &mut rig, Position::ZERO);
    let sent = load_sent(&unseated, &track);

    open(&mut track, &mut rig).await;
    let reserved = Published {
        status: TrackStatus::Loaded,
        duration: Some(Duration::from_millis(10)),
        ..sent
    };
    assert_eq!(published(&track), reserved, "ready, and off the deck");

    command_at_zero(
        &mut track,
        &mut rig,
        TrackCommand::Seat {
            slot: B,
            at: When::Next,
        },
    );
    let seating = Published {
        slot: Some(B),
        status: TrackStatus::Loading,
        attached: true,
        ..reserved
    };
    assert_eq!(published(&track), seating);

    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(
        published(&track),
        Published {
            status: TrackStatus::Loaded,
            ..seating
        }
    );
}

#[kithara::test]
#[case::committed(false)]
#[case::aborted_then_committed(true)]
async fn a_reserved_track_can_join_a_timed_start_in_a_vacated_slot(#[case] abort: bool) {
    let mut rig = rig();
    let mut track = track(A);
    track.seat = Seat::Unseated;
    load(&mut track, &mut rig, Position::ZERO);
    open(&mut track, &mut rig).await;
    assert_eq!(track.status(), TrackStatus::Loaded);
    assert!(!track.attached());
    let at = When::At(frame(128));

    if abort {
        let aborted = rig
            .with_outbox(|out| {
                assert_eq!(
                    out.pass().expect("observed deck").deck.slots[B.index()].state,
                    SlotState::Empty
                );
                out.together_owned(at, |out| {
                    track.apply(TrackCommand::Seat { slot: B, at }, out)?;
                    Err::<(), _>(PlayError::Full("deck"))
                })
            })
            .expect("live scope");
        let Err((error, mut parts)) = aborted else {
            panic!("the caller aborts the staged seat");
        };
        assert!(matches!(error, PlayError::Full("deck")));
        track.finish_group(Err(&mut parts));
        assert_eq!(track.status(), TrackStatus::Loaded);
        assert!(!track.attached());
        assert!(
            track
                .loading
                .as_ref()
                .is_some_and(|loading| loading.opened.is_some()),
            "an aborted timed attachment returns the same prepared PCM to its owner"
        );
    }

    let group = rig
        .with_outbox(|out| {
            assert_eq!(
                out.pass().expect("observed deck").deck.slots[B.index()].state,
                SlotState::Empty
            );
            out.together_owned(at, |out| {
                track.apply(TrackCommand::Seat { slot: B, at }, out)?;
                track.apply(
                    TrackCommand::Fade {
                        at,
                        envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
                        dir: FadeDir::In,
                    },
                    out,
                )?;
                Ok(())
            })
        })
        .expect("live scope");
    let seq = match group {
        Ok(((), Some(seq))) => {
            track.finish_group(Ok(seq));
            seq
        }
        Ok(((), None)) => panic!("the grouped attachment has a receipt"),
        Err((error, mut parts)) => {
            track.finish_group(Err(&mut parts));
            panic!("timed attachment: {error}");
        }
    };
    assert_eq!(
        track.seat.attaching().expect("staged attachment").caller,
        seq
    );
    let mut receipts = rig.block(frame(128), 0.0);
    let applied = receipts
        .iter()
        .find(|receipt| receipt.seq == seq)
        .expect("timed attachment receipt");
    assert!(matches!(applied.outcome, Outcome::Applied { at, .. } if at == frame(128)));
    assert_eq!(rig.mixer.held(B), Some(track.item));
    assert!(rig.mixer.receiver(B).is_some());
    settle(&mut track, &mut rig, &mut receipts);
    assert!(track.attached());
    assert_eq!(track.status(), TrackStatus::Playing { since: frame(128) });
}

#[kithara::test]
async fn a_full_timed_seat_keeps_prepared_pcm_for_the_next_seat() {
    let mut rig = rig();
    let mut track = track(A);
    track.seat = Seat::Unseated;
    load(&mut track, &mut rig, Position::ZERO);
    open(&mut track, &mut rig).await;
    let refused = rig
        .with_outbox(|out| {
            let available = out.deck_available();
            assert!(available > 0);
            for _ in 0..available {
                out.deck(
                    When::At(frame(128)),
                    vec![DeckPart::Clock {
                        slot: B,
                        clock: track.clock,
                    }],
                )
                .expect("fill the deck command queue");
            }
            assert_eq!(out.deck_available(), 0);
            track.seat_at(B, When::At(frame(128)), out)
        })
        .expect("live scope");
    assert!(matches!(refused, Err(PlayError::Full(_))), "{refused:?}");
    assert!(!track.attached());
    assert!(
        track
            .loading
            .as_ref()
            .is_some_and(|loading| loading.opened.is_some())
    );
    rig.block(frame(128), 0.0);
    let sent = rig
        .with_outbox(|out| track.seat_at(B, When::At(frame(256)), out))
        .expect("live scope")
        .expect("valid timed seat")
        .expect("attachment receipt");
    let mut receipts = rig.block(frame(256), 0.0);
    assert!(receipts.iter().any(|receipt| receipt.seq == sent
        && matches!(receipt.outcome, Outcome::Applied { at, .. } if at == frame(256))));
    settle(&mut track, &mut rig, &mut receipts);
    assert_eq!(rig.mixer.held(B), Some(track.item));
    assert!(track.attached());
}

#[kithara::test]
fn a_refused_open_returns_the_track_to_idle_with_its_lane_geometry() {
    let mut rig = rig();
    let mut track = track(A);
    let idle = published(&track);

    load(&mut track, &mut rig, Position::ZERO);
    let sent = load_sent(&idle, &track);
    let receipt = rig
        .open(Err(LoadRefusal::Cancelled))
        .expect("the load reached the dispatcher");
    rig.with_outbox(|out| track.settle(TrackReceipt::Loaded(receipt), out))
        .expect("live deck scope");

    assert_eq!(
        published(&track),
        Published {
            status: TrackStatus::Idle,
            ..sent
        }
    );
}

#[kithara::test]
async fn a_second_load_is_refused_and_publishes_nothing_new() {
    let mut rig = rig();
    let mut track = track(A);
    load(&mut track, &mut rig, Position::ZERO);
    open(&mut track, &mut rig).await;
    let mut receipts = rig.block(frame(0), 0.0);
    settle(&mut track, &mut rig, &mut receipts);
    let attached = published(&track);

    let refused = rig
        .with_outbox(|out| {
            track.apply(
                TrackCommand::Load {
                    item: item(),
                    position: Position::ZERO,
                },
                out,
            )
        })
        .expect("live deck scope");

    assert!(
        matches!(refused, Err(PlayError::Internal(_))),
        "{refused:?}"
    );
    assert_eq!(published(&track), attached);
}

#[kithara::test]
#[case::idle(TrackStatus::Idle)]
#[case::loaded(TrackStatus::Loaded)]
#[case::paused(TrackStatus::Paused { at: Position::ZERO })]
#[case::ended(TrackStatus::Ended { at: frame(64) })]
#[case::released(TrackStatus::Released)]
fn settled_tracks_do_not_want_output(#[case] status: TrackStatus) {
    let mut track = track(A);
    track.status = status;
    track.segment.ready = true;
    assert!(!track.wants_output());
}

#[kithara::test]
fn a_paused_future_lane_command_wants_output_only_after_play() {
    let mut rig = rig();
    let mut track = track(A);
    let (sender, _inbox) = lane();
    track.lane = Lane::Opening(sender);
    track.segment.ready = true;
    track.status = TrackStatus::Paused { at: Position::ZERO };
    track.resume = Some(SlotMark {
        session: frame(0),
        lane: LaneFrame {
            segment: track.segment.id,
            frame: 0,
        },
        position: Position::ZERO,
    });
    track
        .send_lane(
            LaneCommand::SetSpeed(SpeedCurve::Constant(1.25)),
            When::At(LaneFrame {
                segment: track.segment.id,
                frame: 256,
            }),
        )
        .expect("future native command");
    assert!(track.pending_resume_command().is_some());
    assert!(!track.wants_output());
    let previous = track.segment.id;
    rig.with_outbox(|out| track.apply(TrackCommand::Play { at: When::Next }, out))
        .expect("outbox")
        .expect("play");
    assert_ne!(track.segment.id, previous);
    assert!(track.wants_output());
}

#[kithara::test]
fn lane_readiness_and_pending_starts_want_output_until_settled() {
    let mut rig = rig();
    let mut track = track(A);
    let (sender, _inbox) = lane();
    track.lane = Lane::Opening(sender);
    track.status = TrackStatus::Loaded;
    rig.with_outbox(|out| track.segment(Position::ZERO, None, out))
        .expect("outbox")
        .expect("segment request");
    assert!(!track.segment.ready);
    assert!(track.wants_output());
    track.segment.ready = true;
    assert!(!track.wants_output());
    track.play = Some(When::Next);
    assert!(track.wants_output());
    track.play = None;
    assert!(!track.wants_output());
}
