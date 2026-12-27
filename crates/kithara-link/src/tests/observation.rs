use kithara_command::When;
use kithara_play::{CrossfadeSettings, FadeDir, Player, SyncObservation, TrackCommand};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_test_utils::kithara;

use super::fixtures::{
    Command, Deck, Rig, Sequence, answer, assert_scheduled, consume, deck, grid, load, position,
    sound, sounding, synced, trajectory,
};
use crate::{LinkedPlayer, SyncStatus};

fn observation(deck: &Deck) -> SyncObservation {
    let snapshot = deck.snapshot();
    let sync = snapshot.as_ref().sync.expect("linked observation");
    assert_eq!(sync.status, snapshot.sync);
    sync
}

fn tick(deck: &mut Deck, rig: &mut Rig) {
    let now = rig.now;
    rig.run(|out| deck.tick(now, out));
}

#[kithara::test]
fn a_grid_answer_and_a_start_receipt_do_not_prove_consumption() {
    let (mut deck, control) = deck(trajectory(120.0, 4));
    let mut rig = Rig::new(0);
    let loading = load(&mut deck, &mut rig, 0);
    rig.apply(&mut deck, loading, 0);
    control.clear();
    rig.run(|out| deck.sync(true, out)).expect("request");
    let waiting = observation(&deck);
    assert!(waiting.requested);
    assert!(matches!(waiting.status, SyncStatus::WaitingForGrid { .. }));
    answer(&mut deck, &mut rig, grid(24_000, 0, Some((4, 0)), 960_000));
    rig.apply(&mut deck, control.commands()[0].0, 0);
    assert_eq!(observation(&deck).status, SyncStatus::Preparing);
    let mut roots = Sequence::new();
    let epoch = SessionEpoch::new(1);
    let later = (epoch, roots.next());
    rig.revision = Some(later);
    let at = SessionFrame::new(96_000);
    let seq = rig
        .run(|out| deck.apply(TrackCommand::Play { at: When::At(at) }, out))
        .expect("play")
        .expect("entry");
    let scheduled = observation(&deck);
    assert_eq!(scheduled.status, SyncStatus::Scheduled { at });
    assert_eq!(scheduled.accepted, None);
    rig.revision = Some((epoch, roots.next()));
    rig.apply(&mut deck, seq, i64::from(at));
    assert_eq!(observation(&deck), scheduled);
    sound(&control, &mut rig, 96_000, 0);
    assert_eq!(observation(&deck).accepted, Some(later));
    assert_eq!(observation(&deck).status, SyncStatus::On);
    control.edit(|script| script.snapshot.consumed_epoch = None);
    assert_eq!(observation(&deck).accepted, None);
    control.edit(|script| script.snapshot.consumed_epoch = Some(SessionEpoch::new(2)));
    assert_eq!(observation(&deck).accepted, None);
    assert_ne!(observation(&deck).status, SyncStatus::On);
}

#[kithara::test]
fn the_consumed_operation_selects_the_tempo_revision() {
    let (mut deck, control, mut rig, _) = sounding();
    let mut roots = Sequence::new();
    let epoch = SessionEpoch::new(1);
    let first = (epoch, roots.next());
    let second = (epoch, roots.next());
    for (revision, frame, bpm) in [(first, 48_000, 125.0), (second, 96_000, 130.0)] {
        let at = SessionFrame::new(frame);
        rig.revision = Some(revision);
        rig.run(|out| deck.retime(&trajectory(bpm, 4), &[at], out));
        let sent = control.commands();
        let [(seq, Command::Speed(_, When::At(target)))] = sent.as_slice() else {
            panic!("one timed correction");
        };
        assert_eq!(*target, at);
        rig.apply(&mut deck, *seq, frame);
        tick(&mut deck, &mut rig);
        control.clear();
    }
    assert_eq!(observation(&deck).accepted, None);
    for (frame, revision) in [(48_000, first), (95_999, first), (96_000, second)] {
        consume(&control, frame);
        rig.now = SessionFrame::new(i64::from(frame));
        tick(&mut deck, &mut rig);
        assert_eq!(observation(&deck).accepted, Some(revision));
        if frame == 48_000 {
            let mark = deck.snapshot().as_ref().mark;
            control.edit(|script| {
                let slot = script.snapshot.mark.as_mut().expect("slot mark");
                slot.lane.segment = slot.lane.segment.next();
                script.snapshot.consumed_epoch = None;
            });
            tick(&mut deck, &mut rig);
            assert_eq!(observation(&deck).accepted, None);
            control.edit(|script| {
                script.snapshot.mark = mark;
                script.snapshot.consumed_epoch = Some(epoch);
            });
            tick(&mut deck, &mut rig);
            assert_eq!(observation(&deck).accepted, Some(first));
        }
    }
    rig.observation.epoch = Some(SessionEpoch::new(2));
    tick(&mut deck, &mut rig);
    assert_eq!(observation(&deck).accepted, None);
    assert_eq!(observation(&deck).status, SyncStatus::Preparing);
}

#[kithara::test]
#[case::alignment(false)]
#[case::relocation(true)]
fn a_shifted_landing_takes_effect_after_the_applied_declick(#[case] seek: bool) {
    let (mut deck, control, mut rig, _) = sounding();
    let mut roots = Sequence::new();
    let epoch = SessionEpoch::new(1);
    let first = (epoch, roots.next());
    let second = (epoch, roots.next());
    if seek {
        rig.revision = Some(first);
        rig.run(|out| deck.retime(&trajectory(125.0, 4), &[SessionFrame::new(48_000)], out));
        rig.apply(&mut deck, control.commands()[0].0, 48_000);
        control.clear();
    } else {
        rig.run(|out| deck.sync(false, out)).expect("sync off");
    }
    rig.now = SessionFrame::new(95_872);
    rig.revision = Some(second);
    control.edit(|script| script.snapshot.declick = FrameCount::new(32));
    let seq = rig
        .run(|out| {
            if seek {
                deck.apply(
                    TrackCommand::Seek {
                        to: position(180_000),
                    },
                    out,
                )
            } else {
                deck.sync(true, out)
            }
        })
        .expect("admitted alignment")
        .expect("native operation");
    let commands = control.commands();
    let [(_, Command::Speed(..)), (_, Command::Jump(_, requested))] = commands.as_slice() else {
        panic!("one phase landing");
    };
    assert_eq!(*requested, SessionFrame::new(96_032));
    rig.apply(&mut deck, seq, 96_064);
    tick(&mut deck, &mut rig);
    for frame in [48_000, 96_032, 96_064, 96_095] {
        consume(&control, frame);
        tick(&mut deck, &mut rig);
        if seek {
            assert_eq!(observation(&deck).accepted, Some(first));
        } else {
            assert_scheduled(&deck, SessionFrame::new(96_096));
        }
    }
    consume(&control, 96_096);
    tick(&mut deck, &mut rig);
    assert_eq!(observation(&deck).accepted, Some(second));
    assert_eq!(observation(&deck).status, SyncStatus::On);
}

#[kithara::test]
#[case::exact(false)]
#[case::next(true)]
fn a_fade_that_resumes_after_a_pending_stop_keeps_its_revision(#[case] next: bool) {
    let (mut deck, control, mut rig, _) = sounding();
    let stop = rig
        .run(|out| deck.apply(TrackCommand::Pause { at: When::Next }, out))
        .expect("pause")
        .expect("stop");
    let revision = (SessionEpoch::new(1), Sequence::new().next());
    rig.revision = Some(revision);
    let at = SessionFrame::new(128);
    let fade = TrackCommand::Fade {
        at: if next { When::Next } else { When::At(at) },
        envelope: kithara_render::mock::envelope(CrossfadeSettings::default()),
        dir: FadeDir::In,
    };
    let start = rig
        .run(|out| deck.apply(fade, out))
        .expect("fade")
        .expect("resume");
    if next {
        assert_eq!(observation(&deck).status, SyncStatus::Preparing);
        assert_eq!(observation(&deck).accepted, None);
    } else {
        assert_scheduled(&deck, at);
    }
    rig.revision = None;
    rig.apply(&mut deck, stop, 0);
    rig.apply(&mut deck, start, 128);
    assert_scheduled(&deck, at);
    consume(&control, 128);
    tick(&mut deck, &mut rig);
    assert_eq!(observation(&deck).accepted, Some(revision));
    assert_eq!(observation(&deck).status, SyncStatus::On);
}

#[kithara::test]
fn a_silent_track_has_no_actual_program() {
    let (deck, _, _, _) = synced(grid(24_000, 0, None, 960_000));
    assert_eq!(
        observation(&deck),
        SyncObservation {
            requested: true,
            status: SyncStatus::Preparing,
            accepted: None,
        }
    );
}
