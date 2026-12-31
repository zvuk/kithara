use kithara_command::Target;
use kithara_render::rt::StreamShape;

use super::*;

async fn opened_on_mixer(track: &mut Track, source: &mut Rig, mixer: &mut mock::MixerRig) {
    with_mixer(mixer, &mut source.dispatcher, frame(0), |out| {
        track.apply(
            TrackCommand::Load {
                item: item(),
                position: Position::ZERO,
            },
            out,
        )
    })
    .expect("the source load is admitted");
    let opened = opened_fixture(source, "seating.wav").await;
    let receipt = source.open(Ok(opened)).expect("the source opens");
    with_mixer(mixer, &mut source.dispatcher, frame(0), |out| {
        track.settle(TrackReceipt::Loaded(receipt), out)
    });
}

fn settle_receivers(
    mixer: &mut mock::MixerRig,
    source: &mut Rig,
    now: SessionFrame,
    tracks: &mut [&mut Track],
) -> Vec<(Seq, Outcome<DeckProtocol>)> {
    let mut answers = Vec::new();
    while let Some(receipt) = mixer.ring.receipt() {
        let kithara_command::ScopedReceipt::Scope(_, receipt) = receipt else {
            continue;
        };
        answers.push(settle_receiver(mixer, source, now, tracks, receipt));
    }
    answers
}

fn settle_receiver(
    mixer: &mut mock::MixerRig,
    source: &mut Rig,
    now: SessionFrame,
    tracks: &mut [&mut Track],
    receipt: Receipt<DeckProtocol>,
) -> (Seq, Outcome<DeckProtocol>) {
    let seq = receipt.seq();
    let (outcome, mut batch) = receipt.into();
    with_mixer(mixer, &mut source.dispatcher, now, |out| {
        for track in tracks.iter_mut() {
            track.settle(
                TrackReceipt::Deck {
                    seq,
                    outcome: &outcome,
                    batch: &mut batch,
                },
                out,
            );
        }
    });
    (seq, outcome)
}

fn receiver_receipt(mixer: &mut mock::MixerRig, wanted: Seq) -> Receipt<DeckProtocol> {
    loop {
        let kithara_command::ScopedReceipt::Scope(_, receipt) =
            mixer.ring.receipt().expect("the native receiver answers")
        else {
            continue;
        };
        if receipt.seq() == wanted {
            return receipt;
        }
    }
}

async fn opened_pair(config: DeckMixerConfig) -> (Rig, mock::MixerRig, Track, Track) {
    let mut source = rig();
    let shape = StreamShape::new(NonZeroU32::new(64).expect("quantum"), mock::SAMPLE_RATE);
    let mut mixer = mock::MixerRig::new(config, shape, &pools()).expect("real renderer");
    let mut predecessor = track(A);
    let mut selected = track(A);
    selected.seat = Seat::Unseated;
    opened_on_mixer(&mut predecessor, &mut source, &mut mixer).await;
    opened_on_mixer(&mut selected, &mut source, &mut mixer).await;
    let mut pcm = [[0.0; 64]; 2];
    let [left, right] = &mut pcm;
    mixer
        .block(frame(0), [left, right])
        .expect("the predecessor attaches");
    settle_receivers(
        &mut mixer,
        &mut source,
        frame(64),
        &mut [&mut predecessor, &mut selected],
    );
    (source, mixer, predecessor, selected)
}

#[kithara::test(native, tokio)]
async fn a_rejected_timed_seat_keeps_its_prepared_source_and_pending_start() {
    let (mut source, mut mixer, mut predecessor, mut selected) =
        opened_pair(DeckMixerConfig::default()).await;
    let mut pcm = [[0.0; 64]; 2];
    let seat = with_mixer(&mut mixer, &mut source.dispatcher, frame(64), |out| {
        selected.apply(TrackCommand::Play { at: When::Next }, out)?;
        selected.apply(
            TrackCommand::Seat {
                slot: A,
                at: When::At(frame(128)),
            },
            out,
        )
    })
    .expect("the selected seat is admitted")
    .expect("the seat has a receipt");
    let [left, right] = &mut pcm;
    mixer
        .block(frame(192), [left, right])
        .expect("the selected entry misses its frame");
    let answers = settle_receivers(
        &mut mixer,
        &mut source,
        frame(256),
        &mut [&mut predecessor, &mut selected],
    );
    assert!(answers.iter().any(|(seq, outcome)| {
        *seq == seat && matches!(outcome, Outcome::Rejected(Rejection::Late))
    }));
    assert_eq!(selected.status(), TrackStatus::Loaded);
    assert!(!selected.attached());
    assert!(!selected.source_closed());
    with_mixer(&mut mixer, &mut source.dispatcher, frame(256), |out| {
        selected.apply(
            TrackCommand::Seat {
                slot: B,
                at: When::Next,
            },
            out,
        )
    })
    .expect("the prepared receiver can take another slot");
    let [left, right] = &mut pcm;
    mixer
        .block(frame(256), [left, right])
        .expect("the retained start sounds the selected receiver");
    settle_receivers(
        &mut mixer,
        &mut source,
        frame(320),
        &mut [&mut predecessor, &mut selected],
    );
    assert!(pcm.iter().flatten().any(|sample| sample.abs() > 0.001));
    assert!(matches!(selected.status(), TrackStatus::Playing { .. }));
    assert_eq!(
        mixer.ends.snapshot.read().slots[A.index()]
            .binding
            .expect("the predecessor keeps its slot")
            .item(),
        predecessor.item
    );
}

#[kithara::test(native, tokio)]
async fn a_rejected_replacement_clears_queued_transport_before_reseating() {
    let (mut source, mut mixer, mut predecessor, mut selected) =
        opened_pair(DeckMixerConfig::default()).await;
    let seat = with_mixer(&mut mixer, &mut source.dispatcher, frame(64), |out| {
        let seat = selected.apply(
            TrackCommand::Seat {
                slot: A,
                at: When::At(frame(128)),
            },
            out,
        )?;
        selected.apply(TrackCommand::Pause { at: When::Next }, out)?;
        Ok::<_, PlayError>(seat)
    })
    .expect("seat and pause are admitted")
    .expect("seat sequence");
    assert!(!selected.playback_commands.is_empty());
    let mut pcm = [[0.0; 64]; 2];
    let [left, right] = &mut pcm;
    mixer.block(frame(192), [left, right]).expect("late seat");
    let receipt = receiver_receipt(&mut mixer, seat);
    assert!(matches!(receipt.outcome(), Outcome::Rejected(_)));
    settle_receiver(
        &mut mixer,
        &mut source,
        frame(256),
        &mut [&mut selected],
        receipt,
    );
    assert!(selected.playback_commands.is_empty());
    assert_eq!(selected.status(), TrackStatus::Loaded);
    let reseat = with_mixer(&mut mixer, &mut source.dispatcher, frame(256), |out| {
        selected.apply(
            TrackCommand::Seat {
                slot: B,
                at: When::At(frame(384)),
            },
            out,
        )
    })
    .expect("the receiver can be reseated")
    .expect("reseat sequence");
    let [left, right] = &mut pcm;
    mixer
        .block(frame(384), [left, right])
        .expect("reseat lands");
    let receipt = receiver_receipt(&mut mixer, reseat);
    assert!(matches!(receipt.outcome(), Outcome::Applied { .. }));
    with_mixer(&mut mixer, &mut source.dispatcher, frame(448), |out| {
        selected.apply(TrackCommand::Release, out)
    })
    .expect("cancel while the landing receipt is held");
    assert!(selected.seat.releasing());
    settle_receiver(
        &mut mixer,
        &mut source,
        frame(448),
        &mut [&mut selected],
        receipt,
    );
    with_mixer(&mut mixer, &mut source.dispatcher, frame(448), |out| {
        selected.tick(frame(448), out);
    });
    let [left, right] = &mut pcm;
    mixer
        .block(frame(448), [left, right])
        .expect("detach lands");
    settle_receivers(
        &mut mixer,
        &mut source,
        frame(512),
        &mut [&mut predecessor, &mut selected],
    );
    assert_eq!(selected.status(), TrackStatus::Released);
    assert!(!selected.attached());
    assert!(
        mixer.ends.snapshot.read().slots[B.index()]
            .binding
            .is_none()
    );
}

#[kithara::test(native, tokio)]
async fn a_rejected_replacement_clears_adoptions_while_its_source_is_unready() {
    let (mut source, mut mixer, _predecessor, mut selected) =
        opened_pair(DeckMixerConfig::default()).await;
    let (sender, _inbox) = lane();
    replace_lane_sender(&mut selected.lane, sender);
    let seat = with_mixer(&mut mixer, &mut source.dispatcher, frame(64), |out| {
        let seat = selected.apply(
            TrackCommand::Seat {
                slot: A,
                at: When::At(frame(128)),
            },
            out,
        )?;
        selected.apply(
            TrackCommand::SetHostRate {
                rate: mock::SAMPLE_RATE,
            },
            out,
        )?;
        Ok::<_, PlayError>(seat)
    })
    .expect("seat and source adoption are admitted")
    .expect("seat sequence");
    assert!(!selected.adoptions.inflight.is_empty());
    assert!(!selected.segment.ready);
    selected.adoptions.newest_epoch = Some(selected.adoptions.inflight[0].caller);
    selected.mark = Some(SlotMark {
        session: frame(64),
        lane: LaneFrame::default(),
        position: Duration::ZERO,
    });
    selected.resume = selected.mark;
    selected.repeat = true;
    let mut pcm = [[0.0; 64]; 2];
    let [left, right] = &mut pcm;
    mixer
        .block(frame(192), [left, right])
        .expect("refused seat");
    let receipt = receiver_receipt(&mut mixer, seat);
    assert!(matches!(receipt.outcome(), Outcome::Rejected(_)));
    settle_receiver(
        &mut mixer,
        &mut source,
        frame(256),
        &mut [&mut selected],
        receipt,
    );
    assert!(selected.adoptions.inflight.is_empty());
    assert_eq!(selected.adoptions.newest_epoch, None);
    assert_eq!(selected.mark, None);
    assert_eq!(selected.resume, None);
    assert!(!selected.repeat);
    assert_eq!(selected.status(), TrackStatus::Loading);
    assert!(!selected.source_closed());
}

#[kithara::test(native, tokio)]
async fn a_stop_receipt_cannot_settle_an_unlanded_replacement() {
    let mut declick = DeckMixerConfig::default().declick();
    declick.smooth_seconds = 0.0;
    let config = DeckMixerConfig::builder().declick(declick).build();
    let (mut source, mut mixer, mut predecessor, mut selected) = opened_pair(config).await;
    with_mixer(&mut mixer, &mut source.dispatcher, frame(64), |out| {
        predecessor.apply(TrackCommand::Play { at: When::Next }, out)
    })
    .expect("the predecessor starts");
    let mut pcm = [[0.0; 64]; 2];
    let [left, right] = &mut pcm;
    mixer.block(frame(64), [left, right]).expect("old audio");
    settle_receivers(
        &mut mixer,
        &mut source,
        frame(128),
        &mut [&mut predecessor, &mut selected],
    );
    assert!(mixer.ends.snapshot.read().slots[A.index()].position > 0.0);
    assert_eq!(selected.position, Position::ZERO);
    let (seat, stop) = with_mixer(&mut mixer, &mut source.dispatcher, frame(128), |out| {
        let seat = selected.apply(
            TrackCommand::Seat {
                slot: A,
                at: When::At(frame(256)),
            },
            out,
        )?;
        let stop = selected.apply(TrackCommand::Pause { at: When::Next }, out)?;
        Ok::<_, PlayError>((seat.expect("seat sequence"), stop.expect("stop sequence")))
    })
    .expect("future replacement and immediate stop are admitted");
    let mut answers = Vec::new();
    for at in [128, 192, 256] {
        let [left, right] = &mut pcm;
        mixer.block(frame(at), [left, right]).expect("native block");
        answers.extend(settle_receivers(
            &mut mixer,
            &mut source,
            frame(at + 64),
            &mut [&mut predecessor, &mut selected],
        ));
    }
    let stop_index = answers
        .iter()
        .position(|(seq, outcome)| *seq == stop && matches!(outcome, Outcome::Applied { .. }));
    let seat_index = answers.iter().position(|(seq, outcome)| {
        *seq == seat && matches!(outcome, Outcome::Rejected(Rejection::Stale))
    });
    assert!(
        matches!((stop_index, seat_index), (Some(stop), Some(seat)) if stop < seat),
        "FIFO Stop must precede the stale replacement: {answers:?}"
    );
    assert_eq!(selected.position, Position::ZERO);
    assert_eq!(selected.status(), TrackStatus::Loaded);
    assert!(!selected.attached());
}

#[kithara::test(native, tokio)]
async fn a_timed_seat_survives_an_earlier_attachment_missing_from_the_snapshot() {
    let mut source = rig();
    let shape = StreamShape::new(
        NonZeroU32::new(64).expect("render quantum"),
        mock::SAMPLE_RATE,
    );
    let mut mixer =
        mock::MixerRig::new(DeckMixerConfig::default(), shape, &pools()).expect("real renderer");
    let mut predecessor = track(A);
    let mut selected = track(A);
    selected.seat = Seat::Unseated;
    opened_on_mixer(&mut predecessor, &mut source, &mut mixer).await;
    opened_on_mixer(&mut selected, &mut source, &mut mixer).await;
    assert_eq!(selected.status(), TrackStatus::Loaded);
    assert_eq!(
        mixer.ends.snapshot.read().slots[A.index()].state,
        SlotState::Empty
    );
    let at = When::At(frame(128));
    let first = with_mixer(&mut mixer, &mut source.dispatcher, frame(0), |out| {
        assert!(out.deck_basis(A, at).is_some(), "the predecessor is queued");
        selected.apply(TrackCommand::Seat { slot: A, at }, out)
    });

    let mut pcm = [[0.0; 64]; 2];
    let [left, right] = &mut pcm;
    mixer
        .block(frame(0), [left, right])
        .expect("the predecessor attaches");
    let answers = settle_receivers(
        &mut mixer,
        &mut source,
        frame(64),
        &mut [&mut predecessor, &mut selected],
    );
    assert!(
        answers
            .iter()
            .all(|(_, outcome)| matches!(outcome, Outcome::Applied { .. }))
    );
    assert_eq!(
        mixer.ends.snapshot.read().slots[A.index()]
            .binding
            .expect("predecessor binding")
            .item(),
        predecessor.item
    );
    let seat = first
        .expect("accept despite the pending attachment")
        .expect("seat receipt");
    let [left, right] = &mut pcm;
    mixer
        .block(frame(64), [left, right])
        .expect("the predecessor remains held");
    let [left, right] = &mut pcm;
    mixer
        .block(frame(128), [left, right])
        .expect("the selected seat executes");
    let answers = settle_receivers(
        &mut mixer,
        &mut source,
        frame(192),
        &mut [&mut predecessor, &mut selected],
    );
    assert!(
        answers.iter().any(|(seq, outcome)| *seq == seat
            && matches!(outcome, Outcome::Applied { at, .. } if *at == frame(128))),
        "the renderer must accept the selected receiver: {answers:?}"
    );
    assert_eq!(
        mixer.ends.snapshot.read().slots[A.index()]
            .binding
            .expect("selected binding")
            .item(),
        selected.item
    );
    assert_eq!(selected.status(), TrackStatus::Loaded);
    with_mixer(&mut mixer, &mut source.dispatcher, frame(192), |out| {
        selected.apply(TrackCommand::Play { at: When::Next }, out)
    })
    .expect("the selected receiver can start");
    let [left, right] = &mut pcm;
    mixer
        .block(frame(192), [left, right])
        .expect("actual selected audio");
    assert!(pcm.iter().flatten().any(|sample| sample.abs() > 0.001));
}

#[kithara::test(native, tokio)]
async fn a_timed_seat_survives_a_queued_detachment() {
    let mut source = rig();
    let shape = StreamShape::new(NonZeroU32::new(64).expect("quantum"), mock::SAMPLE_RATE);
    let mut mixer =
        mock::MixerRig::new(DeckMixerConfig::default(), shape, &pools()).expect("real renderer");
    let mut old = track(A);
    let mut selected = track(A);
    selected.seat = Seat::Unseated;
    opened_on_mixer(&mut old, &mut source, &mut mixer).await;
    opened_on_mixer(&mut selected, &mut source, &mut mixer).await;
    render_seat_block(&mut mixer, 0);
    settle_receivers(
        &mut mixer,
        &mut source,
        frame(64),
        &mut [&mut old, &mut selected],
    );
    with_mixer(&mut mixer, &mut source.dispatcher, frame(64), |out| {
        old.apply(TrackCommand::Release, out)
            .expect("release old receiver");
        selected.apply(
            TrackCommand::Seat {
                slot: A,
                at: When::At(frame(128)),
            },
            out,
        )
    })
    .expect("admit the selected seat without snapshot deferral");
    render_seat_block(&mut mixer, 64);
    render_seat_block(&mut mixer, 128);
    let answers = settle_receivers(
        &mut mixer,
        &mut source,
        frame(192),
        &mut [&mut old, &mut selected],
    );
    assert!(
        answers
            .iter()
            .all(|(_, outcome)| matches!(outcome, Outcome::Applied { .. })),
        "seat after detach: {answers:?}"
    );
    assert_eq!(
        mixer.ends.snapshot.read().slots[A.index()]
            .binding
            .expect("selected binding")
            .item(),
        selected.item
    );
}

fn render_seat_block(mixer: &mut mock::MixerRig, at: i64) {
    let mut pcm = [[0.0; 64]; 2];
    let [left, right] = &mut pcm;
    mixer.block(frame(at), [left, right]).expect("render block");
}

#[kithara::test(native, tokio)]
#[case::attachment(false)]
#[case::detachment(true)]
async fn a_settled_receipt_does_not_make_an_older_snapshot_authoritative(#[case] detach: bool) {
    let mut source = rig();
    let shape = StreamShape::new(NonZeroU32::new(64).expect("quantum"), mock::SAMPLE_RATE);
    let mut mixer =
        mock::MixerRig::new(DeckMixerConfig::default(), shape, &pools()).expect("renderer");
    let mut old = track(A);
    let mut selected = track(A);
    selected.seat = Seat::Unseated;
    opened_on_mixer(&mut old, &mut source, &mut mixer).await;
    opened_on_mixer(&mut selected, &mut source, &mut mixer).await;
    let mut stale = mixer.ends.snapshot.read().clone();
    render_seat_block(&mut mixer, 0);
    settle_receivers(
        &mut mixer,
        &mut source,
        frame(64),
        &mut [&mut old, &mut selected],
    );
    if detach {
        stale = mixer.ends.snapshot.read().clone();
        with_mixer(&mut mixer, &mut source.dispatcher, frame(64), |out| {
            old.apply(TrackCommand::Release, out)
        })
        .expect("release");
    }
    render_seat_block(&mut mixer, 64);
    settle_receivers(
        &mut mixer,
        &mut source,
        frame(128),
        &mut [&mut old, &mut selected],
    );
    let output = mock::output(None).get();
    let planned_tempo = mock::planned_tempo();
    let mut scope = mixer.ring.scope(mixer.scope).expect("scope");
    let mut out = Outbox::new(&mut scope, &mut source.dispatcher).in_pass(crate::DeckPass {
        mix: DeckMixSettings::default(),
        suspended: false,
        now: frame(128),
        delivery: FrameCount::new(0),
        deck_delivery: FrameCount::new(0),
        output: &output,
        deck: &stale,
        tempo_revision: None,
        planned_tempo: &planned_tempo,
    });
    selected
        .apply(
            TrackCommand::Seat {
                slot: A,
                at: When::At(frame(128)),
            },
            &mut out,
        )
        .expect("admit the seat from an older observation");
    render_seat_block(&mut mixer, 128);
    let answers = settle_receivers(
        &mut mixer,
        &mut source,
        frame(192),
        &mut [&mut old, &mut selected],
    );
    assert!(
        answers
            .iter()
            .all(|(_, outcome)| matches!(outcome, Outcome::Applied { .. })),
        "snapshot lag: {answers:?}"
    );
    assert_eq!(
        mixer.ends.snapshot.read().slots[A.index()]
            .binding
            .expect("selected binding")
            .item(),
        selected.item
    );
}
