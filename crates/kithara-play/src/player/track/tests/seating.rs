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
        answers.push((seq, outcome));
    }
    answers
}

#[kithara::test(native, tokio, flash(false))]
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
    let seat = match first {
        Ok(Some(seq)) => seq,
        Err(PlayError::NotReady) => {
            with_mixer(&mut mixer, &mut source.dispatcher, frame(64), |out| {
                selected.apply(TrackCommand::Seat { slot: A, at }, out)
            })
            .expect("the observed predecessor permits the seat")
            .expect("the timed seat has a receipt")
        }
        result => panic!("timed seat admission: {result:?}"),
    };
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
