use kithara_command::{Outcome::Rejected, Rejection::Refused, When};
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
    bridge::{
        DeckEvent, DeckPart, DeckRefusal, Fade, Returned, Slot, SlotState, SourceGeneration,
        TrackClock,
    },
};

const FADE: usize = 176;

fn install(slot: Slot, pcm: Box<crate::PcmReceiver>, replace: bool) -> DeckPart {
    let item_id = TrackId::allocate();
    let segment = SegmentId::FIRST;
    if replace {
        DeckPart::Replace {
            slot,
            item_id,
            pcm,
            segment,
        }
    } else {
        DeckPart::Attach {
            slot,
            item_id,
            pcm,
            segment,
        }
    }
}

fn start(slot: Slot) -> DeckPart {
    DeckPart::Start {
        slot,
        fade: Fade::Declick,
    }
}

fn marker(offset: usize) -> DeckPart {
    DeckPart::MaterialCut {
        from: A,
        entry: frame_at(BLOCK + offset + FADE),
    }
}

#[kithara::test]
fn material_cut_requires_the_active_generation_after_a_swap() {
    let live = SourceGeneration::INITIAL.checked_next().unwrap();
    let batch = [marker(0), DeckPart::SourceGuard(live)];
    let unguarded = live.validate(&batch[..1]);
    assert_eq!(unguarded, Err(DeckRefusal::StaleGeneration));
    assert_eq!(live.validate(&batch), Ok(()));
}

fn playing_old(old: Box<crate::PcmReceiver>) -> (crate::mock::TestMixer, crate::mock::TestEnds) {
    let (mut mixer, mut ends) = mixer_without_declick();
    let parts = vec![install(A, old, false), start(A)];
    send(&mut ends, When::Next, parts);
    render(&mut mixer, 0);
    drop(receipts(&mut ends));
    (mixer, ends)
}

#[kithara::test(tokio)]
#[case::same_slot(true)]
#[case::free_slot(false)]
async fn cut_enters_after_fade(constant_half: &'static [u8], #[case] same_slot: bool) {
    const OFFSET: usize = 100;
    let old = pcm(constant_half, 60.0);
    let old_ptr = std::ptr::from_ref(old.as_ref());
    let (mut mixer, mut ends) = playing_old(old);
    let slot = if same_slot { A } else { B };
    let settings = CrossfadeSettings::new(Seconds(0.004), CrossfadeCurve::Linear, 0.0, 0.5)
        .expect("linear entry");
    let entry = install(slot, pcm(constant_half, 60.0), same_slot);
    let basis = [(A, None), (B, None)];
    let basis = if same_slot { &basis[..1] } else { &basis[..] };
    let fade = Fade::Crossfade(crate::mock::envelope(settings));
    let parts = vec![marker(OFFSET), entry, DeckPart::Start { slot, fade }];
    let cut = send_on(&mut ends, at(BLOCK + OFFSET), basis, parts);
    let boundary = BLOCK + OFFSET + FADE;
    let clock = TrackClock::Media;
    let parts = vec![DeckPart::Clock { slot, clock }];
    let following = send_on(&mut ends, at(boundary), &[(slot, Some(cut))], parts);
    let before = OFFSET + FADE - 1;
    let mut left = render_frames(&mut mixer, BLOCK, before);
    assert!(receipts(&mut ends).is_empty());
    left.extend(render_frames(&mut mixer, BLOCK + before, BLOCK - before));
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
    let faded = |event| matches!(event, DeckEvent::Faded { .. });
    assert!(!ends.events.drain().any(faded));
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
    let track = mixer.track(slot).unwrap();
    let mark = track.mark(frame_at(2 * BLOCK)).unwrap();
    let played = u64::try_from(2 * BLOCK - boundary).unwrap();
    assert_eq!(mark.lane.frame, played);
    render(&mut mixer, 2 * BLOCK);
    assert!(receipts(&mut ends).is_empty());
}

#[kithara::test(tokio)]
async fn refused_material_batch_leaves_the_sounding_slot_unchanged(constant_half: &'static [u8]) {
    let (mut mixer, mut ends) = playing_old(pcm(constant_half, 60.0));
    let cut = send(&mut ends, When::Next, vec![marker(0), start(B)]);
    let left = render(&mut mixer, BLOCK);
    assert!(left.iter().all(|sample| (*sample - LEVEL).abs() < 1e-6));
    let replies = receipts(&mut ends);
    assert!(matches!(outcome_of(&replies, cut), Rejected(_)));
    assert_eq!(mixer.track(A).unwrap().state(), SlotState::Playing);
}

#[kithara::test(tokio)]
#[case::epoch(0)]
#[case::superseded(1)]
#[case::boundary_stop(2)]
async fn cancelled_cut_recovers(constant_half: &'static [u8], #[case] mode: u8) {
    let (mut mixer, mut ends) = playing_old(pcm(constant_half, 60.0));
    let entry = install(A, pcm(constant_half, 60.0), true);
    let parts = vec![marker(0), entry, start(A)];
    let cut = send_on(&mut ends, When::Next, &[(A, None)], parts);
    let elapsed = if mode == 2 { FADE } else { 1 };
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
    let outcome = outcome_of(&replies, cut);
    assert!(matches!(outcome, Rejected(_)));
    if mode == 0 {
        assert!(matches!(
            outcome,
            Rejected(Refused(DeckRefusal::AxisRestarted))
        ));
    }
    let recovered = super::core::render_frames_in(&mut mixer, epoch, BLOCK + elapsed + 1, BLOCK);
    let (level, state) = if mode == 2 {
        (0.0, SlotState::Stopped)
    } else {
        (LEVEL, SlotState::Playing)
    };
    let tail = &recovered[BLOCK / 2..];
    assert!(tail.iter().all(|sample| (*sample - level).abs() < 1e-6));
    assert_eq!(mixer.track(A).unwrap().state(), state);
    assert!(receipts(&mut ends).is_empty());
}
