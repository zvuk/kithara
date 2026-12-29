use kithara_command::When;
use kithara_events::TrackId;
use kithara_signal::SegmentId;
use kithara_test_utils::kithara;

use super::core::{
    A, B, BLOCK, LEVEL, assert_applied_at, at, constant_half, frame_at, mixer_without_declick,
    outcome_of, pcm, receipts, render, render_frames, send, send_on,
};
use crate::{
    CrossfadeCurve,
    CrossfadeLength::Seconds,
    CrossfadeSettings,
    bridge::{DeckPart, Fade, Returned, SlotState, TrackClock},
};

fn playing_old(old: Box<crate::PcmReceiver>) -> (crate::mock::TestMixer, crate::mock::TestEnds) {
    let (mut mixer, mut ends) = mixer_without_declick();
    send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Attach {
                slot: A,
                item_id: TrackId::allocate(),
                pcm: old,
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Declick,
            },
        ],
    );
    render(&mut mixer, 0);
    drop(receipts(&mut ends));
    (mixer, ends)
}

#[kithara::test(tokio)]
#[case::same_slot(true)]
#[case::free_slot(false)]
async fn cut_enters_after_fade(constant_half: &'static [u8], #[case] same_slot: bool) {
    const FADE: usize = 176;
    const OFFSET: usize = 100;
    let old = pcm(constant_half, 60.0);
    let old_ptr = std::ptr::from_ref(old.as_ref());
    let (mut mixer, mut ends) = playing_old(old);
    let incoming = if same_slot { A } else { B };
    let settings = CrossfadeSettings::new(Seconds(0.004), CrossfadeCurve::Linear, 0.0, 0.5)
        .expect("linear entry");
    let entry = if same_slot {
        DeckPart::Replace {
            slot: incoming,
            item_id: TrackId::allocate(),
            pcm: pcm(constant_half, 60.0),
            segment: SegmentId::FIRST,
        }
    } else {
        DeckPart::Attach {
            slot: incoming,
            item_id: TrackId::allocate(),
            pcm: pcm(constant_half, 60.0),
            segment: SegmentId::FIRST,
        }
    };
    let basis = if same_slot {
        vec![(A, None)]
    } else {
        vec![(A, None), (incoming, None)]
    };
    let cut = send_on(
        &mut ends,
        at(BLOCK + OFFSET),
        &basis,
        vec![
            DeckPart::MaterialCut {
                from: A,
                entry: frame_at(BLOCK + OFFSET + FADE),
            },
            entry,
            DeckPart::Start {
                slot: incoming,
                fade: Fade::Crossfade(crate::mock::envelope(settings)),
            },
        ],
    );
    let boundary = BLOCK + OFFSET + FADE;
    let following = send_on(
        &mut ends,
        at(boundary),
        &[(incoming, Some(cut))],
        vec![DeckPart::Clock {
            slot: incoming,
            clock: TrackClock::Media,
        }],
    );
    let mut left = render_frames(&mut mixer, BLOCK, OFFSET + FADE - 1);
    assert!(receipts(&mut ends).is_empty());
    left.extend(render_frames(
        &mut mixer,
        BLOCK + OFFSET + FADE - 1,
        BLOCK - OFFSET - FADE + 1,
    ));
    for (index, sample) in left[OFFSET..OFFSET + FADE].iter().enumerate() {
        let progress = num_traits::cast::<usize, f32>(index + 1).unwrap()
            / num_traits::cast::<usize, f32>(FADE).unwrap();
        assert!(
            (*sample - LEVEL * (1.0 - progress)).abs() < 1e-5,
            "{index}: {sample}"
        );
    }
    assert!(left[OFFSET + FADE].abs() < 1e-6);
    assert!((left[OFFSET + 2 * FADE] - LEVEL).abs() < 1e-5);
    assert!(
        !ends
            .events
            .drain()
            .any(|event| matches!(event, crate::bridge::DeckEvent::Faded { .. }))
    );
    let replies = receipts(&mut ends);
    let (_, outcome, parts) = replies
        .iter()
        .find(|(seq, ..)| *seq == cut)
        .expect("cut receipt");
    assert_applied_at(outcome, boundary);
    assert_applied_at(outcome_of(&replies, following), boundary);
    if same_slot {
        assert!(parts.iter().any(|part| matches!(part, DeckPart::Returned(Returned::Pcm { pcm, .. }) if std::ptr::eq(pcm.as_ref(), old_ptr))));
    } else {
        assert_eq!(mixer.track(A).unwrap().state(), SlotState::Stopped);
    }
    let mark = mixer
        .track(incoming)
        .unwrap()
        .mark(frame_at(2 * BLOCK))
        .unwrap();
    assert_eq!(
        mark.lane.frame,
        u64::try_from(BLOCK - OFFSET - FADE).unwrap()
    );
    render(&mut mixer, 2 * BLOCK);
    assert!(receipts(&mut ends).is_empty());
}

#[kithara::test(tokio)]
async fn refused_material_batch_leaves_the_sounding_slot_unchanged(constant_half: &'static [u8]) {
    let (mut mixer, mut ends) = playing_old(pcm(constant_half, 60.0));
    let cut = send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::MaterialCut {
                from: A,
                entry: frame_at(BLOCK + 176),
            },
            DeckPart::Start {
                slot: B,
                fade: Fade::Declick,
            },
        ],
    );
    let left = render(&mut mixer, BLOCK);
    assert!(left.iter().all(|sample| (*sample - LEVEL).abs() < 1e-6));
    let replies = receipts(&mut ends);
    assert!(matches!(
        outcome_of(&replies, cut),
        kithara_command::Outcome::Rejected(_)
    ));
    assert_eq!(mixer.track(A).unwrap().state(), SlotState::Playing);
}

#[kithara::test(tokio)]
#[case::epoch(0)]
#[case::superseded(1)]
#[case::boundary_stop(2)]
async fn cancelled_cut_recovers(constant_half: &'static [u8], #[case] mode: u8) {
    let (mut mixer, mut ends) = playing_old(pcm(constant_half, 60.0));
    let cut = send_on(
        &mut ends,
        When::Next,
        &[(A, None)],
        vec![
            DeckPart::MaterialCut {
                from: A,
                entry: frame_at(BLOCK + 176),
            },
            DeckPart::Replace {
                slot: A,
                item_id: TrackId::allocate(),
                pcm: pcm(constant_half, 60.0),
                segment: SegmentId::FIRST,
            },
            DeckPart::Start {
                slot: A,
                fade: Fade::Declick,
            },
        ],
    );
    let elapsed = if mode == 2 { 176 } else { 1 };
    render_frames(&mut mixer, BLOCK, elapsed);
    assert!(receipts(&mut ends).is_empty());
    if mode > 0 {
        let slot = A;
        let fade = Fade::Declick;
        let part = if mode == 2 {
            DeckPart::Stop { slot, fade }
        } else {
            DeckPart::Start { slot, fade }
        };
        send_on(&mut ends, When::Next, &[(A, None)], vec![part]);
    }
    let epoch = kithara_signal::SessionEpoch::new(u64::from(mode == 0));
    super::core::render_frames_in(&mut mixer, epoch, BLOCK + elapsed, 1);
    let replies = receipts(&mut ends);
    assert_eq!(replies.len(), 1 + usize::from(mode > 0));
    assert!(matches!(
        outcome_of(&replies, cut),
        kithara_command::Outcome::Rejected(_)
    ));
    if mode == 0 {
        assert!(matches!(
            outcome_of(&replies, cut),
            kithara_command::Outcome::Rejected(kithara_command::Rejection::Refused(
                crate::bridge::DeckRefusal::AxisRestarted
            ))
        ));
    }
    let recovered = super::core::render_frames_in(&mut mixer, epoch, BLOCK + elapsed + 1, BLOCK);
    assert!(
        recovered[BLOCK / 2..]
            .iter()
            .all(|sample| (*sample - if mode == 2 { 0.0 } else { LEVEL }).abs() < 1e-6)
    );
    assert_eq!(
        mixer.track(A).unwrap().state(),
        if mode == 2 {
            SlotState::Stopped
        } else {
            SlotState::Playing
        }
    );
    assert!(receipts(&mut ends).is_empty());
}
