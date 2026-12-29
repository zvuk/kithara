use kithara_command::When;
use kithara_events::TrackId;
use kithara_signal::SegmentId;
use kithara_test_utils::kithara;

use super::core::{
    A, B, BLOCK, LEVEL, assert_applied_at, at, constant_half, frame_at, mixer_without_declick, pcm,
    receipts, render, render_frames, send, send_on,
};
use crate::{
    CrossfadeCurve,
    CrossfadeLength::Seconds,
    CrossfadeSettings,
    bridge::{DeckPart, Fade, Returned, SlotState},
};

#[kithara::test(tokio)]
#[case::same_slot(true)]
#[case::free_slot(false)]
async fn material_cut_enters_once_after_a_linear_fade(
    constant_half: &'static [u8],
    #[case] same_slot: bool,
) {
    const FADE: usize = 176;
    const OFFSET: usize = 100;
    let (mut mixer, mut ends) = mixer_without_declick();
    let old = pcm(constant_half, 60.0);
    let old_ptr = std::ptr::from_ref(old.as_ref());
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
            DeckPart::MaterialCut { from: A },
            entry,
            DeckPart::Start {
                slot: incoming,
                fade: Fade::Crossfade(crate::mock::envelope(settings)),
            },
        ],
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
    assert_applied_at(outcome, BLOCK + OFFSET + FADE);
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
    let (mut mixer, mut ends) = mixer_without_declick();
    send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Attach {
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
    render(&mut mixer, 0);
    drop(receipts(&mut ends));
    let cut = send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::MaterialCut { from: A },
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
        super::core::outcome_of(&replies, cut),
        kithara_command::Outcome::Rejected(_)
    ));
    assert_eq!(mixer.track(A).unwrap().state(), SlotState::Playing);
}

#[kithara::test(tokio)]
async fn output_epoch_change_retires_a_parked_material_cut(constant_half: &'static [u8]) {
    let (mut mixer, mut ends) = mixer_without_declick();
    send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::Attach {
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
    render(&mut mixer, 0);
    drop(receipts(&mut ends));
    let cut = send(
        &mut ends,
        When::Next,
        vec![
            DeckPart::MaterialCut { from: A },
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
    render_frames(&mut mixer, BLOCK, 1);
    assert!(receipts(&mut ends).is_empty());
    super::core::render_frames_in(
        &mut mixer,
        kithara_signal::SessionEpoch::new(1),
        BLOCK + 1,
        1,
    );
    let replies = receipts(&mut ends);
    assert!(matches!(
        super::core::outcome_of(&replies, cut),
        kithara_command::Outcome::Rejected(kithara_command::Rejection::Refused(
            crate::bridge::DeckRefusal::AxisRestarted
        ))
    ));
    render(&mut mixer, BLOCK + 2);
    assert!(receipts(&mut ends).is_empty());
}
