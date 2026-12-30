use std::num::NonZeroUsize;

use kithara_command::{Outcome, Publication, Rejection, Seq, When};
use kithara_play::{
    HostedDeck, PlayError, Player, Settled, TempoProposal, Track, TrackCommand, TrackSnapshot,
    TrackStatus,
};
use kithara_signal::{FrameCount, SessionEpoch, SessionFrame};
use kithara_sync::{Slew, SlewCause, SpeedCurve, slew};
use kithara_test_utils::kithara;

use super::fixtures::{
    Command, Control, Deck, Rig, Sequence, answer, assert_scheduled, consume, consume_next, grid,
    horizon, load, loaded, observation, position, sound, sounding, source_grid, trajectory,
};
use crate::{LinkedPlayer, SyncStatus};

fn silent() -> (Deck, Control, Rig, Seq) {
    let (mut deck, control, mut rig, loading) = loaded(grid(24_000, 0, Some((4, 0)), 960_000));
    rig.delivery = FrameCount::new(0);
    let seq = rig
        .run(|out| LinkedPlayer::sync(&mut deck, true, out))
        .expect("sync")
        .expect("cue");
    rig.apply(&mut deck, seq, 0);
    control.clear();
    (deck, control, rig, loading)
}

fn assert_track_unchanged(actual: &TrackSnapshot, expected: &TrackSnapshot) {
    assert_eq!(actual.item, expected.item);
    assert_eq!(actual.slot, expected.slot);
    assert_eq!(actual.position, expected.position);
    assert_eq!(actual.status, expected.status);
    assert_eq!(actual.speed, expected.speed);
    assert_eq!(actual.mark, expected.mark);
    assert_eq!(actual.pending_lane, expected.pending_lane);
}

#[kithara::test]
#[case::same_grid(false)]
#[case::replaced_grid(true)]
fn a_published_tempo_child_still_defers_an_unrelated_pending_lane(#[case] replace_grid: bool) {
    let (mut deck, control, mut rig, root) = sounding();
    let at = SessionFrame::new(48_000);
    let revision = (SessionEpoch::new(1), root);
    let (mut decision, mut participants) = Publication::new(NonZeroUsize::MIN);
    let mut proposal = TempoProposal {
        revision,
        trajectory: &trajectory(125.0, 4),
        at,
        participants: &mut participants,
    };
    rig.run(|out| Track::prepare_tempo(&mut deck, &mut proposal, out))
        .expect("prepared vote");
    assert_eq!(deck.snapshot().sync, SyncStatus::Preparing);
    assert_eq!(observation(&deck).accepted, None);
    decision.publish().expect("prepared proposal");
    if replace_grid {
        control.edit(|script| script.snapshot.lane_room = 0);
        answer(&mut deck, &mut rig, grid(24_000, 12, Some((4, 0)), 960_000));
    }
    rig.run(|out| Player::tick(&mut deck, at, out));
    assert_scheduled(&deck, at);
    assert!(
        rig.run_pass(|_out, pass| Track::tempo_bounds(&deck, pass).ready),
        "a published tempo child admits the next vote"
    );
    control.edit(|script| script.snapshot.pending_lane = true);
    assert!(
        !rig.run_pass(|_out, pass| Track::tempo_bounds(&deck, pass).ready),
        "an unrelated pending lane command defers the next vote"
    );
    let seq = control.commands()[0].0;
    rig.apply(&mut deck, seq, i64::from(at));
    consume(&control, 48_000);
    rig.run(|out| Player::tick(&mut deck, at, out));
    assert_eq!(observation(&deck).accepted, Some(revision));
}

#[kithara::test]
fn an_unsynced_track_drains_lane_feedback_without_corrections() {
    let (mut deck, control, mut rig, _) = loaded(grid(24_000, 0, None, 960_000));
    assert!(!deck.synced());
    for _ in 0..64 {
        let seq = rig
            .run(|out| {
                deck.apply(
                    TrackCommand::SetSpeed {
                        speed: SpeedCurve::Constant(1.25),
                        at: When::Next,
                    },
                    out,
                )
            })
            .expect("speed")
            .expect("lane sequence");
        rig.apply(&mut deck, seq, 0);
        rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
        assert!(
            control.edit(|script| script.speeds.is_empty()),
            "an idle correction owner must still collect producer feedback"
        );
    }
}

#[kithara::test]
fn a_parent_fact_commits_the_member_observation_it_was_staged_on() {
    let (mut deck, control, mut rig, _) = sounding();
    let at = SessionFrame::new(36_000);
    let mut host = trajectory(120.0, 4);
    let beat = host.beat_at(at);
    host.push(
        at,
        kithara_host::api::Tempo::new(150.0).expect("parent tempo"),
    )
    .expect("future parent tempo");
    assert_eq!(host.beat_at(at), beat);
    rig.run(|out| {
        LinkedPlayer::retime(&mut deck, &host, &[at], out);
    });
    let staged = control.commands();
    assert_eq!(staged.len(), 1);
    assert!(
        matches!(staged[0].1, Command::Speed(_, When::At(frame)) if frame == SessionFrame::new(36_000))
    );
    let seq = staged[0].0;
    let loading = load(&mut deck, &mut rig, 0);
    rig.apply(&mut deck, loading, 0);
    answer(&mut deck, &mut rig, grid(24_000, 0, None, 24_000));
    let before = deck.snapshot();
    assert!(matches!(
        rig.apply(&mut deck, seq, 36_000),
        Settled::Pending
    ));
    assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
    assert_eq!(deck.snapshot().sync, before.sync);
}

#[kithara::test]
fn a_member_grid_publication_fences_installing_and_arming() {
    let (mut deck, control, mut rig, _) = silent();
    for first in [12_000, 24_000] {
        let old = rig
            .run(|out| {
                deck.apply(
                    TrackCommand::Play {
                        at: When::At(SessionFrame::new(96_000)),
                    },
                    out,
                )
            })
            .expect("entry")
            .expect("start");
        control.clear();
        answer(
            &mut deck,
            &mut rig,
            grid(24_000, first, Some((4, 0)), 960_000),
        );
        let replacement = control.commands();
        assert_eq!(replacement.len(), 2);
        assert_eq!(replacement[0].0, replacement[1].0);
        assert_ne!(replacement[0].0, old);
        let before = deck.snapshot();
        assert!(matches!(
            rig.apply(&mut deck, old, 96_000),
            Settled::Rejected {
                reason: Rejection::Stale,
                ..
            }
        ));
        assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
        assert_eq!(deck.snapshot().sync, before.sync);
        rig.apply(&mut deck, replacement[0].0, 0);
        control.clear();
    }
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    let commands = control.commands();
    assert_eq!(commands.len(), 1);
    assert!(matches!(commands[0].1, Command::Play(_)));
    let before = deck.snapshot();
    assert!(
        matches!(rig.settle(&mut deck, commands[0].0, &Outcome::Rejected(Rejection::Stale)), Settled::Rejected { seq, reason: Rejection::Stale } if seq == commands[0].0)
    );
    assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
    control.clear();
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert!(control.commands().is_empty());
    assert!(matches!(
        rig.apply(&mut deck, commands[0].0, 96_000),
        Settled::Pending
    ));
}

#[kithara::test]
fn a_receipt_under_other_facts_or_an_older_operation_commits_nothing() {
    let (mut deck, control, mut rig, _) = silent();
    let old = rig
        .run(|out| {
            deck.apply(
                TrackCommand::Play {
                    at: When::At(SessionFrame::new(96_000)),
                },
                out,
            )
        })
        .expect("entry")
        .expect("start");
    rig.run(|out| {
        LinkedPlayer::retime(
            &mut deck,
            &trajectory(150.0, 4),
            &[SessionFrame::new(36_000)],
            out,
        );
    });
    let replacement = control.commands().last().expect("replacement").0;
    let held = deck.snapshot();
    assert!(matches!(
        rig.apply(&mut deck, old, 96_000),
        Settled::Rejected {
            reason: Rejection::Stale,
            ..
        }
    ));
    assert_track_unchanged(deck.snapshot().as_ref(), held.as_ref());
    let loading = load(&mut deck, &mut rig, 6_000);
    rig.apply(&mut deck, loading, 0);
    let held = deck.snapshot();
    assert!(matches!(
        rig.apply(&mut deck, replacement, 96_000),
        Settled::Pending
    ));
    assert_track_unchanged(deck.snapshot().as_ref(), held.as_ref());
    assert_eq!(deck.snapshot().sync, held.sync);
}

#[kithara::test]
fn arming_an_absent_member_is_rejected() {
    let (mut deck, _, mut rig, _) = silent();
    let start = rig
        .run(|out| deck.apply(TrackCommand::Play { at: When::Next }, out))
        .expect("entry")
        .expect("start");
    let loading = load(&mut deck, &mut rig, 0);
    rig.apply(&mut deck, loading, 0);
    let held = deck.snapshot();
    assert!(matches!(rig.apply(&mut deck, start, 0), Settled::Pending));
    assert_track_unchanged(deck.snapshot().as_ref(), held.as_ref());
    assert_eq!(deck.snapshot().sync, held.sync);
}

#[kithara::test]
#[case::direct(None)]
#[case::abort(Some(false))]
#[case::admit(Some(true))]
fn a_replacement_hides_the_old_start_only_on_admission(#[case] group: Option<bool>) {
    let (mut deck, control, mut rig, _) = silent();
    let first = SessionFrame::new(96_000);
    let later = SessionFrame::new(192_000);
    let at = When::At(first);
    let old = rig
        .run(|out| deck.apply(TrackCommand::Play { at }, out))
        .expect("play")
        .expect("start");
    let at = When::At(later);
    let next = if let Some(admit) = group {
        rig.run(|out| out.together(at, |out| deck.apply(TrackCommand::Play { at }, out)))
            .expect("group");
        assert_scheduled(&deck, first);
        if !admit {
            deck.finish_group(Err(&mut Vec::new()));
            assert_scheduled(&deck, first);
            rig.apply(&mut deck, old, 96_000);
            assert_scheduled(&deck, first);
            return;
        }
        let next = control.commands()[1].0;
        deck.finish_group(Ok(next));
        next
    } else {
        rig.run(|out| deck.apply(TrackCommand::Play { at }, out))
            .expect("replacement")
            .expect("scheduled start")
    };
    assert_ne!(old, next);
    assert_scheduled(&deck, later);
    assert!(matches!(
        rig.settle(&mut deck, old, &Outcome::Rejected(Rejection::Stale)),
        Settled::Rejected { seq, .. } if seq == old
    ));
    assert_scheduled(&deck, later);
    rig.apply(&mut deck, next, 192_000);
    assert_scheduled(&deck, later);
}

#[kithara::test]
fn a_repeat_changes_the_accepted_program_only_after_the_next_segment_plays() {
    use kithara_render::bridge::{DeckPart, Slot};

    let (mut deck, control, mut rig, _) = silent();
    let [initial, repeated] = Sequence::revisions();
    rig.revision = Some(initial);
    let play = rig
        .run(|out| deck.apply(TrackCommand::Play { at: When::Next }, out))
        .expect("play")
        .expect("start");
    rig.apply(&mut deck, play, 0);
    sound(&control, &mut rig, 0, 1);
    let slot = Slot::new(0);
    rig.revision = Some(repeated);
    let repeat = rig
        .run(|out| deck.apply(TrackCommand::PlayAfter { track: slot }, out))
        .expect("repeat")
        .expect("deferred adoption");
    consume(&control, 32);
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(observation(&deck).accepted, Some(initial));
    assert_eq!(deck.snapshot().sync, SyncStatus::On);

    let segment = deck.snapshot().as_ref().segment.next();
    control.edit(|script| {
        script.snapshot.mark = None;
        script.snapshot.segment = segment;
    });
    let at = SessionFrame::new(64);
    rig.settle_parts(
        &mut deck,
        repeat,
        &Outcome::Applied { at, data: () },
        vec![DeckPart::Adopt { slot, segment }],
    );
    assert_eq!(observation(&deck).accepted, None);
    sound(&control, &mut rig, 64, 0);
    control.edit(|script| {
        script
            .snapshot
            .mark
            .as_mut()
            .expect("next mark")
            .lane
            .segment = segment;
    });
    assert_scheduled(&deck, at);
    consume_next(&control);
    assert_eq!(observation(&deck).accepted, Some(repeated));
}

#[kithara::test]
#[case::rejected(false)]
#[case::applied(true)]
fn a_later_entry_preserves_the_consumed_revision_until_it_plays(#[case] applied: bool) {
    let (mut deck, control, mut rig, _) = silent();
    let [initial, replacement] = Sequence::revisions();
    rig.revision = Some(initial);
    let first = rig
        .run(|out| {
            deck.apply(
                TrackCommand::Play {
                    at: When::At(SessionFrame::new(96_000)),
                },
                out,
            )
        })
        .expect("first entry")
        .expect("start");
    rig.revision = Some(replacement);
    let second = rig
        .run(|out| {
            deck.apply(
                TrackCommand::Play {
                    at: When::At(SessionFrame::new(192_000)),
                },
                out,
            )
        })
        .expect("replacement entry")
        .expect("start");
    assert_ne!(first, second);
    assert_eq!(
        control.commands(),
        [
            (first, Command::Play(When::At(SessionFrame::new(96_000)))),
            (second, Command::Play(When::At(SessionFrame::new(192_000))))
        ]
    );
    assert_eq!(deck.snapshot().as_ref().status, TrackStatus::Loaded);
    assert!(
        matches!(rig.apply(&mut deck, first, 96_000), Settled::Applied { seq, at } if seq == first && at == SessionFrame::new(96_000))
    );
    assert_eq!(
        deck.snapshot().as_ref().status,
        TrackStatus::Playing {
            since: SessionFrame::new(96_000)
        }
    );
    sound(&control, &mut rig, 96_000, 0);
    assert_scheduled(&deck, SessionFrame::new(96_000));
    consume_next(&control);
    assert_eq!(observation(&deck).accepted, Some(initial));
    if !applied {
        assert!(matches!(
            rig.settle(&mut deck, second, &Outcome::Rejected(Rejection::Late)),
            Settled::Rejected { seq, .. } if seq == second
        ));
        assert_eq!(observation(&deck).accepted, Some(initial));
        return;
    }
    assert!(
        matches!(rig.apply(&mut deck, second, 192_000), Settled::Applied { seq, at } if seq == second && at == SessionFrame::new(192_000))
    );
    assert_eq!(
        deck.snapshot().as_ref().status,
        TrackStatus::Playing {
            since: SessionFrame::new(192_000)
        }
    );
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(observation(&deck).accepted, Some(initial));
    consume(&control, 192_000);
    rig.now = SessionFrame::new(192_128);
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(observation(&deck).accepted, Some(initial));
    consume_next(&control);
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(observation(&deck).accepted, Some(replacement));
    assert_eq!(deck.snapshot().sync, SyncStatus::On);
}

#[kithara::test]
fn a_tempo_retarget_continues_the_audible_source_without_a_new_beat() {
    let (mut deck, control, mut rig, _) = sounding();
    rig.now = SessionFrame::new(48_000);
    control.edit(|script| {
        script.snapshot.position = position(48_000);
        script.snapshot.status = TrackStatus::Playing {
            since: SessionFrame::new(48_000),
        };
    });
    consume(&control, 48_000);
    let before = deck.snapshot();
    rig.run(|out| {
        LinkedPlayer::retime(
            &mut deck,
            &trajectory(120.0, 4),
            &[SessionFrame::new(96_000)],
            out,
        );
    });
    let commands = control.commands();
    assert_eq!(commands.len(), 1);
    assert!(
        matches!(commands[0].1, Command::Speed(_, When::At(frame)) if frame == SessionFrame::new(96_000))
    );
    assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
    assert_scheduled(&deck, SessionFrame::new(96_000));
    rig.apply(&mut deck, commands[0].0, 96_000);
    rig.now = SessionFrame::new(192_000);
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_scheduled(&deck, SessionFrame::new(96_000));
    assert_eq!(deck.snapshot().as_ref().position, position(48_000));
    assert_eq!(deck.snapshot().as_ref().status, before.as_ref().status);
    assert_eq!(deck.snapshot().as_ref().speed, 1.0);
}

#[kithara::test]
fn a_rejected_retarget_returns_the_member_to_its_applied_map() {
    let (mut deck, control, mut rig, _) = sounding();
    let before = deck.snapshot();
    rig.run(|out| {
        LinkedPlayer::retime(
            &mut deck,
            &trajectory(150.0, 4),
            &[SessionFrame::new(96_000)],
            out,
        );
    });
    let commands = control.commands();
    assert_eq!(commands.len(), 1);
    assert!(
        matches!(rig.settle(&mut deck, commands[0].0, &Outcome::Rejected(Rejection::Late)), Settled::Rejected { seq, reason: Rejection::Late } if seq == commands[0].0)
    );
    assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
    control.clear();
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    let retry = control.commands();
    let [(_, Command::Speed(_, When::At(at)))] = retry.as_slice() else {
        panic!("one timed retry");
    };
    assert_scheduled(&deck, *at);
    assert!(matches!(
        rig.apply(&mut deck, commands[0].0, 96_000),
        Settled::Pending
    ));
    assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
}

#[kithara::test]
fn a_tempo_commit_retargets_only_the_member_holding_no_prepared_map() {
    let mut members = Vec::new();
    for audible in [true, true, false] {
        let (deck, control, mut rig, _) = if audible { sounding() } else { silent() };
        rig.delivery = FrameCount::new(0);
        members.push((deck, control, rig));
    }
    let (deck, _, rig) = &mut members[2];
    let start = rig
        .run(|out| {
            deck.apply(
                TrackCommand::Play {
                    at: When::At(SessionFrame::new(288_000)),
                },
                out,
            )
        })
        .expect("silent entry")
        .expect("start");
    for (index, (deck, control, rig)) in members.iter_mut().enumerate() {
        control.clear();
        let before = deck.snapshot();
        rig.run(|out| {
            LinkedPlayer::retime(
                deck,
                &trajectory(150.0, 4),
                &[SessionFrame::new(96_000)],
                out,
            );
        });
        let commands = control.commands();
        if index < 2 {
            assert_eq!(commands.len(), 1);
            assert!(
                matches!(commands[0].1, Command::Speed(_, When::At(frame)) if frame == SessionFrame::new(96_000))
            );
            assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
        } else {
            assert_eq!(commands.len(), 2);
            assert_eq!(commands[0].0, commands[1].0);
            assert_ne!(commands[0].0, start);
            assert_eq!(commands[1].1, Command::Seek(position(0)));
            assert!(matches!(
                rig.apply(deck, start, 288_000),
                Settled::Rejected {
                    reason: Rejection::Stale,
                    ..
                }
            ));
            assert_eq!(deck.snapshot().as_ref().status, TrackStatus::Loaded);
        }
    }
    assert_ne!(
        members[0].0.snapshot().as_ref().item,
        members[1].0.snapshot().as_ref().item
    );
}

#[kithara::test]
fn a_presented_retarget_locks_the_member_on_its_new_map() {
    let (mut deck, control, mut rig, root) = sounding();
    let revision = (SessionEpoch::new(1), root);
    rig.revision = Some(revision);
    rig.run(|out| {
        LinkedPlayer::retime(
            &mut deck,
            &trajectory(150.0, 4),
            &[SessionFrame::new(96_000)],
            out,
        );
    });
    let commands = control.commands();
    assert_eq!(commands.len(), 1);
    assert_scheduled(&deck, SessionFrame::new(96_000));
    rig.apply(&mut deck, commands[0].0, 96_000);
    rig.now = SessionFrame::new(192_000);
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(
        deck.snapshot().sync,
        SyncStatus::Scheduled {
            at: SessionFrame::new(96_000)
        },
        "Applied can precede its audible frame"
    );
    consume(&control, 95_999);
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_scheduled(&deck, SessionFrame::new(96_000));
    consume(&control, 96_000);
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(deck.snapshot().as_ref().speed, 1.25);
    assert_eq!(deck.snapshot().as_ref().position, position(0));
    assert_eq!(
        deck.snapshot().as_ref().status,
        TrackStatus::Playing {
            since: SessionFrame::new(0)
        }
    );
    let frames = match deck.snapshot().sync {
        SyncStatus::Correcting { remaining } => remaining,
        status => panic!("retarget correction missing: {status:?}"),
    };
    rig.now = SessionFrame::new(96_000) + frames;
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(
        deck.snapshot().sync,
        SyncStatus::Correcting { remaining: frames },
        "owner clock cannot retire unconsumed correction"
    );
    consume(
        &control,
        u32::try_from(i64::from(rig.now)).expect("correction endpoint"),
    );
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(deck.snapshot().sync, SyncStatus::On);
    assert_eq!(observation(&deck).accepted, Some(revision));
    assert_eq!(deck.snapshot().as_ref().speed, 1.25);
}

fn active_refinement() -> (Deck, Control, Rig, Seq, FrameCount) {
    let (mut deck, control, mut rig, load) = sounding();
    answer(&mut deck, &mut rig, grid(24_000, 12, Some((4, 0)), 960_000));
    let sent = control.commands();
    let Command::Speed(_, When::At(at)) = &sent[0].1 else {
        panic!("timed source refinement");
    };
    let at = *at;
    assert_eq!(deck.snapshot().sync, SyncStatus::Scheduled { at });
    rig.apply(&mut deck, sent[0].0, i64::from(at));
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(deck.snapshot().sync, SyncStatus::Scheduled { at });
    consume(
        &control,
        u32::try_from(i64::from(at)).expect("refinement frame"),
    );
    rig.now = at;
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    let SyncStatus::Correcting { remaining } = deck.snapshot().sync else {
        panic!("consumed source refinement");
    };
    assert!(
        remaining.get() > 256,
        "fixture must leave room for its pending replacement"
    );
    control.clear();
    (deck, control, rig, load, remaining)
}

#[kithara::test]
fn a_pending_refinement_preserves_the_current_correction() {
    for rejected in [false, true] {
        let (mut deck, control, mut rig, _, first_frames) = active_refinement();
        let first_at = rig.now;
        let active = deck.snapshot().sync;
        let observed = deck.snapshot().as_ref().mark;
        control.edit(|script| script.snapshot.mark = None);
        assert_eq!(
            deck.snapshot().sync,
            SyncStatus::Preparing,
            "missing mark cannot publish active correction"
        );
        control.edit(|script| script.snapshot.mark = observed);
        assert_eq!(
            deck.snapshot().sync,
            active,
            "retaining metadata permits the same consumed law to return"
        );
        control.edit(|script| {
            script
                .snapshot
                .mark
                .as_mut()
                .expect("consumed mark")
                .lane
                .segment = kithara_signal::SegmentId::FIRST.next();
        });
        assert_eq!(
            deck.snapshot().sync,
            SyncStatus::Preparing,
            "foreign mark cannot publish active correction"
        );
        control.edit(|script| script.snapshot.mark = observed);
        assert_eq!(deck.snapshot().sync, active);
        answer(&mut deck, &mut rig, grid(24_000, 24, Some((4, 0)), 960_000));
        let sent = control.commands();
        let Command::Speed(_, When::At(at)) = &sent[0].1 else {
            panic!("timed replacement");
        };
        let at = *at;
        assert!(at > first_at);
        assert_eq!(
            deck.snapshot().sync,
            active,
            "pending replacement must preserve the consumed law"
        );
        if rejected {
            rig.settle(&mut deck, sent[0].0, &Outcome::Rejected(Rejection::Late));
            control.clear();
            rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
            assert_eq!(
                deck.snapshot().sync,
                active,
                "rejected replacement must preserve the consumed law"
            );
            assert_eq!(
                control.commands().len(),
                1,
                "Late still replans its own correction"
            );
        } else {
            rig.apply(&mut deck, sent[0].0, i64::from(at));
            rig.now = at + FrameCount::new(48_000);
            rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
            assert_eq!(
                deck.snapshot().sync,
                active,
                "future Applied and owner time cannot replace consumed law"
            );
        }
        let elapsed = usize::try_from(at.frames_since(first_at).expect("ordered replacement"))
            .expect("elapsed");
        consume(
            &control,
            u32::try_from(i64::from(at) - 1).expect("before replacement"),
        );
        rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
        assert_eq!(
            deck.snapshot().sync,
            SyncStatus::Correcting {
                remaining: FrameCount::new(first_frames.get() - elapsed + 1)
            }
        );
        consume(&control, u32::try_from(i64::from(at)).expect("replacement"));
        rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
        if rejected {
            assert_eq!(
                deck.snapshot().sync,
                SyncStatus::Correcting {
                    remaining: FrameCount::new(first_frames.get() - elapsed)
                }
            );
        } else {
            let SyncStatus::Correcting { remaining } = deck.snapshot().sync else {
                panic!("replacement must activate at its consumed frame");
            };
            assert_ne!(
                remaining.get(),
                first_frames.get() - elapsed,
                "fixture must distinguish replacement law"
            );
        }
    }
}

#[kithara::test]
#[case::owner_tick(false, 0)]
#[case::outer_drain(true, 0)]
#[case::shifted_lane_owner_tick(false, 96_000)]
#[case::shifted_lane_outer_drain(true, 96_000)]
fn a_correction_follows_its_actual_applied_receipt_frame(
    #[case] outer_drain: bool,
    #[case] lane_origin: u64,
) {
    let (mut deck, control, mut rig, _) = sounding();
    control.edit(|script| {
        script
            .snapshot
            .mark
            .as_mut()
            .expect("consumed mark")
            .lane
            .frame = lane_origin;
    });
    answer(&mut deck, &mut rig, grid(24_000, 12, Some((4, 0)), 960_000));
    let sent = control.commands();
    let Command::Speed(_, When::At(requested)) = &sent[0].1 else {
        panic!("timed correction");
    };
    let requested = *requested;
    let actual = requested + FrameCount::new(7);
    control.edit(|script| {
        script
            .snapshot
            .mark
            .as_mut()
            .expect("consumed mark")
            .lane
            .frame += 48_000;
    });
    rig.apply(&mut deck, sent[0].0, i64::from(actual));
    if outer_drain {
        let receipt = std::iter::from_fn(|| deck.lane_receipt()).find(|receipt| {
            matches!(receipt, Settled::Applied { seq, .. } | Settled::Rejected { seq, .. } if *seq == sent[0].0)
        });
        let Some(Settled::Applied { at, .. }) = receipt else {
            panic!("accepted lane correction");
        };
        assert_eq!(
            at.frame,
            lane_origin + u64::try_from(i64::from(actual)).expect("positive actual frame")
        );
        assert_eq!(at.segment, kithara_signal::SegmentId::FIRST);
    }
    consume(
        &control,
        u32::try_from(i64::from(requested)).expect("requested correction frame"),
    );
    rig.now = actual + FrameCount::new(48_000);
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(
        deck.snapshot().sync,
        SyncStatus::Scheduled { at: actual },
        "requested frame is not evidence of actual application"
    );
    consume(
        &control,
        u32::try_from(i64::from(actual) - 1).expect("before actual correction"),
    );
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(deck.snapshot().sync, SyncStatus::Scheduled { at: actual });
    consume(
        &control,
        u32::try_from(i64::from(actual)).expect("actual correction frame"),
    );
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert!(
        matches!(deck.snapshot().sync, SyncStatus::Correcting { remaining } if remaining.get() > 0)
    );
    assert!(
        matches!(&control.commands()[0].1, Command::Speed(_, When::At(at)) if *at == requested),
        "command target remains independently observable"
    );
}

#[kithara::test]
#[case::sync(false)]
#[case::seek(true)]
fn a_timed_alignment_without_a_consumed_mark_can_be_retried(#[case] seek: bool) {
    let (mut deck, control, mut rig, _) = sounding();
    if !seek {
        rig.run(|out| deck.sync(false, out)).expect("sync off");
    }
    let mark = deck.snapshot().as_ref().mark;
    control.edit(|script| script.snapshot.mark = None);
    let before = deck.snapshot();
    let refused = rig.run(|out| {
        if seek {
            deck.apply(
                TrackCommand::Seek {
                    to: position(36_000),
                },
                out,
            )
        } else {
            deck.sync(true, out)
        }
    });
    assert!(matches!(refused, Err(PlayError::NotReady)));
    assert!(control.commands().is_empty());
    assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
    assert_eq!(deck.snapshot().sync, before.sync);
    control.edit(|script| script.snapshot.mark = mark);
    let sent = rig
        .run(|out| {
            if seek {
                deck.apply(
                    TrackCommand::Seek {
                        to: position(36_000),
                    },
                    out,
                )
            } else {
                deck.sync(true, out)
            }
        })
        .expect("the consumed mark permits retry")
        .expect("alignment batch");
    assert!(matches!(
        control.commands().as_slice(),
        [(speed, Command::Speed(_, When::At(at))), (jump, Command::Jump(_, landing))]
            if *speed == sent && *jump == sent && at == landing
    ));
    assert!(matches!(deck.snapshot().sync, SyncStatus::Scheduled { .. }));
}

#[kithara::test]
fn a_segment_change_invalidates_a_correction_before_its_old_mark_returns() {
    let (mut deck, control, mut rig, _) = sounding();
    let mark = deck.snapshot().as_ref().mark;
    control.edit(|script| script.snapshot.mark = None);
    answer(&mut deck, &mut rig, grid(24_000, 12, Some((4, 0)), 960_000));
    assert!(
        control.commands().is_empty(),
        "no correction can invent a missing consumed Segment"
    );
    assert_eq!(deck.snapshot().sync, SyncStatus::Preparing);
    control.edit(|script| script.snapshot.mark = mark);
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    let sent = control.commands();
    let Command::Speed(_, When::At(at)) = &sent[0].1 else {
        panic!("timed correction");
    };
    let at = *at;
    rig.apply(&mut deck, sent[0].0, i64::from(at));
    consume(
        &control,
        u32::try_from(i64::from(at)).expect("correction frame"),
    );
    control.edit(|script| {
        script.snapshot.segment = kithara_signal::SegmentId::FIRST.next();
        script
            .snapshot
            .mark
            .as_mut()
            .expect("consumed mark")
            .lane
            .segment = kithara_signal::SegmentId::FIRST.next();
    });
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(deck.snapshot().sync, SyncStatus::Preparing);
    control.edit(|script| {
        script
            .snapshot
            .mark
            .as_mut()
            .expect("consumed mark")
            .lane
            .segment = kithara_signal::SegmentId::FIRST;
    });
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(
        deck.snapshot().sync,
        SyncStatus::Preparing,
        "obsolete segment correction cannot return"
    );
}

#[kithara::test]
fn an_older_applied_receipt_cannot_replace_a_newer_consumed_correction() {
    for (delay, after_expiry) in [(0, false), (0, true), (64, false), (64, true)] {
        let (mut deck, control, mut rig, _) = sounding();
        answer(&mut deck, &mut rig, grid(24_000, 12, Some((4, 0)), 960_000));
        let older = control.commands()[0].0;
        rig.now = SessionFrame::new(delay);
        answer(&mut deck, &mut rig, grid(24_000, 24, Some((4, 0)), 960_000));
        let sent = control.commands();
        let Command::Speed(_, When::At(at)) = &sent[1].1 else {
            panic!("timed replacement");
        };
        let at = *at;
        rig.apply(&mut deck, sent[1].0, i64::from(at));
        consume(
            &control,
            u32::try_from(i64::from(at)).expect("replacement frame"),
        );
        rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
        let active = deck.snapshot().sync;
        let SyncStatus::Correcting { remaining } = active else {
            panic!("newer consumed correction");
        };
        let Command::Speed(_, When::At(older_at)) = &sent[0].1 else {
            panic!("older timed correction");
        };
        if after_expiry {
            consume(
                &control,
                u32::try_from(i64::from(at + remaining)).expect("correction endpoint"),
            );
            rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
            assert_eq!(deck.snapshot().sync, SyncStatus::On);
            rig.apply(&mut deck, older, i64::from(*older_at));
            rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
            assert_eq!(
                deck.snapshot().sync,
                SyncStatus::On,
                "older receipt cannot reactivate after consumed expiry"
            );
            continue;
        }
        rig.apply(&mut deck, older, i64::from(*older_at));
        rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
        assert_eq!(
            deck.snapshot().sync,
            active,
            "order is physical frame then Seq, independent of receipt order"
        );
        let end = at + remaining;
        consume(
            &control,
            u32::try_from(i64::from(end)).expect("correction endpoint"),
        );
        rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
        assert_eq!(deck.snapshot().sync, SyncStatus::On);
    }
}

#[kithara::test]
fn an_armed_preparation_survives_a_tempo_commit_and_then_converges() {
    let (mut deck, control, mut rig, _) = silent();
    let armed = rig
        .run(|out| {
            deck.apply(
                TrackCommand::Play {
                    at: When::At(SessionFrame::new(96_000)),
                },
                out,
            )
        })
        .expect("entry")
        .expect("start");
    control.clear();
    rig.run(|out| {
        LinkedPlayer::retime(
            &mut deck,
            &trajectory(150.0, 4),
            &[SessionFrame::new(0)],
            out,
        );
    });
    let commands = control.commands();
    assert_eq!(commands.len(), 2);
    assert!(matches!(
        rig.apply(&mut deck, armed, 96_000),
        Settled::Rejected {
            reason: Rejection::Stale,
            ..
        }
    ));
    assert_eq!(deck.snapshot().as_ref().status, TrackStatus::Loaded);
    rig.apply(&mut deck, commands[0].0, 0);
    control.clear();
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    let replacement = control.commands();
    assert_eq!(replacement.len(), 1);
    assert_ne!(replacement[0].0, armed);
    assert_eq!(
        replacement[0].1,
        Command::Play(When::At(SessionFrame::new(0)))
    );
    assert!(
        matches!(rig.apply(&mut deck, replacement[0].0, 0), Settled::Applied { seq, .. } if seq == replacement[0].0)
    );
    assert_scheduled(&deck, SessionFrame::new(0));
}

#[kithara::test]
fn stale_host_seek_topology_commits_nothing() {
    let (mut deck, control, mut rig, old_load) = sounding();
    let seek = rig
        .run(|out| deck.apply(TrackCommand::Seek { to: position(0) }, out))
        .expect("seek")
        .expect("jump");
    let loading = load(&mut deck, &mut rig, 0);
    rig.apply(&mut deck, loading, 0);
    assert_ne!(loading, old_load);
    assert_ne!(loading, seek);
    control.clear();
    let held = deck.snapshot();
    assert!(matches!(rig.apply(&mut deck, seek, 128), Settled::Pending));
    assert_track_unchanged(deck.snapshot().as_ref(), held.as_ref());
    assert_eq!(deck.snapshot().sync, held.sync);
    assert!(control.commands().is_empty());
}

#[kithara::test]
fn stale_host_seek_member_grid_stamp_commits_nothing() {
    let (mut deck, control, mut rig, _) = silent();
    let old = rig
        .run(|out| {
            deck.apply(
                TrackCommand::Play {
                    at: When::At(SessionFrame::new(96_000)),
                },
                out,
            )
        })
        .expect("entry")
        .expect("start");
    control.clear();
    answer(&mut deck, &mut rig, grid(24_000, 12_000, None, 960_000));
    assert_eq!(control.commands().len(), 2);
    let held = deck.snapshot();
    assert!(matches!(
        rig.apply(&mut deck, old, 96_000),
        Settled::Rejected {
            reason: Rejection::Stale,
            ..
        }
    ));
    assert_track_unchanged(deck.snapshot().as_ref(), held.as_ref());
    assert_eq!(deck.snapshot().sync, held.sync);
}

#[kithara::test]
fn stale_host_seek_owner_grid_stamp_commits_nothing_without_topology_change() {
    let (mut deck, control, mut rig, _) = silent();
    let old = rig
        .run(|out| {
            deck.apply(
                TrackCommand::Play {
                    at: When::At(SessionFrame::new(288_000)),
                },
                out,
            )
        })
        .expect("entry")
        .expect("start");
    let item = deck.snapshot().as_ref().item;
    control.clear();
    rig.run(|out| {
        LinkedPlayer::retime(
            &mut deck,
            &trajectory(150.0, 4),
            &[SessionFrame::new(96_000)],
            out,
        );
    });
    assert_eq!(control.commands().len(), 2);
    assert_ne!(control.commands()[0].0, old);
    let held = deck.snapshot();
    assert!(matches!(
        rig.apply(&mut deck, old, 288_000),
        Settled::Rejected {
            reason: Rejection::Stale,
            ..
        }
    ));
    assert_eq!(deck.snapshot().as_ref().item, item);
    assert_track_unchanged(deck.snapshot().as_ref(), held.as_ref());
    assert_eq!(deck.snapshot().sync, held.sync);
}

#[kithara::test]
fn an_armed_member_keeps_its_arm_across_a_grid_replacement() {
    let (mut deck, control, mut rig, _) = sounding();
    rig.now = SessionFrame::new(12_000);
    let applied = deck.snapshot();
    let at = SessionFrame::new(96_000);
    let mut host = trajectory(120.0, 4);
    let beat = host.beat_at(at);
    host.push(
        at,
        kithara_host::api::Tempo::new(130.0).expect("parent tempo"),
    )
    .expect("future parent tempo");
    assert_eq!(host.beat_at(at), beat);
    rig.run(|out| {
        LinkedPlayer::retime(&mut deck, &host, &[at], out);
    });
    let armed = control.commands()[0].0;
    control.clear();
    let armed_snapshot = deck.snapshot();
    let start = rig.now + LinkedPlayer::lead(&deck, rig.delivery).expect("lane lead");
    let (media, from) = Track::planned(&deck, start, host.sample_rate()).expect("planned source");
    let drift = SlewCause::Drift { from };
    let uncovered = grid(24_000, 12_000, Some((4, 0)), 960_000);
    assert!(matches!(
        slew(
            &host,
            &source_grid(&uncovered),
            media,
            start,
            0.001,
            drift,
            horizon()
        ),
        Some(Slew::Corrects { .. })
    ));
    answer(&mut deck, &mut rig, uncovered);
    assert!(
        matches!(control.commands().as_slice(), [(_, Command::Speed(..))]),
        "a revised grid corrects speed and preserves the sounding position"
    );
    control.clear();
    assert_track_unchanged(deck.snapshot().as_ref(), armed_snapshot.as_ref());
    assert_scheduled(&deck, start);
    let revised = grid(24_000, 12, Some((4, 0)), 960_000);
    answer(&mut deck, &mut rig, revised.clone());
    let replacement = control.commands();
    assert_eq!(replacement.len(), 1);
    assert_ne!(replacement[0].0, armed);
    let Command::Speed(SpeedCurve::ApproachSteps(steps), When::At(command_start)) =
        &replacement[0].1
    else {
        panic!("grid refinement must preserve the analytic rate with finite correction segments");
    };
    assert_eq!(*command_start, start);
    assert!(steps.len() > 1);
    assert_eq!(steps[0].0, 0);
    assert!(steps.windows(2).all(|pair| pair[0].0 < pair[1].0));
    let transition = at.frames_since(start).expect("future Host target");
    let (_, law) = steps
        .iter()
        .find(|(offset, _)| *offset == transition)
        .expect("Host target keeps its physical frame");
    assert_eq!(law.initial(), 1.0);
    assert_eq!(law.target(), 130.0 / 120.0);
    assert_eq!(law.time_constant(), 240.0);
    let reached = 130.0 / 120.0 - (10.0 / 120.0) * (-1.0_f64).exp();
    assert!((law.rate_at(240.0).expect("5ms rate") - reached).abs() < 1e-12);
    assert_track_unchanged(deck.snapshot().as_ref(), applied.as_ref());
    assert_scheduled(&deck, start);
    let Some(Slew::Corrects {
        curve: expected_curve,
        frames: frame_count,
        ..
    }) = slew(
        &host,
        &source_grid(&revised),
        media,
        start,
        0.001,
        drift,
        horizon(),
    )
    else {
        panic!("bounded revised correction");
    };
    assert_eq!(SpeedCurve::ApproachSteps(steps.clone()), expected_curve);
    let remaining = FrameCount::new(usize::try_from(frame_count).expect("correction frames"));
    assert!(remaining.get() > 0);
    rig.apply(&mut deck, replacement[0].0, i64::from(start));
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_scheduled(&deck, start);
    consume(
        &control,
        u32::try_from(i64::from(start)).expect("correction start"),
    );
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(deck.snapshot().sync, SyncStatus::Correcting { remaining });
    let end = start + remaining;
    assert!(end < at);
    let frames = u64::try_from(remaining.get()).expect("correction frame count");
    let mut advance = 0.0;
    for (index, (offset, law)) in steps.iter().enumerate() {
        if *offset >= frames {
            break;
        }
        let through = steps
            .get(index + 1)
            .map_or(frames, |(next, _)| (*next).min(frames));
        advance += law
            .advance(f64::from(
                u32::try_from(through - offset).expect("bounded law span"),
            ))
            .expect("law area");
    }
    let markers = &revised.as_raw().beats;
    let source_beat = (media.as_secs_f64() + advance / 48_000.0 - markers[0].at)
        / (markers[1].at - markers[0].at);
    assert!((source_beat - f64::from(host.beat_at(end))).abs() < 1e-12);
}

#[kithara::test]
fn free_leaves_the_beat_timeline() {
    let (mut deck, control, mut rig, _) = sounding();
    rig.now = SessionFrame::new(96_000);
    control.edit(|script| {
        script.snapshot.position = position(96_000);
        script.snapshot.status = TrackStatus::Playing {
            since: SessionFrame::new(96_000),
        };
    });
    let before = deck.snapshot();
    assert_eq!(
        rig.run(|out| LinkedPlayer::sync(&mut deck, false, out))
            .expect("free"),
        None
    );
    assert_eq!(deck.snapshot().sync, SyncStatus::Off);
    assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
    assert!(control.commands().is_empty());
    rig.run(|out| {
        LinkedPlayer::retime(
            &mut deck,
            &trajectory(126.0, 4),
            &[SessionFrame::new(120_000)],
            out,
        );
    });
    assert!(control.commands().is_empty());
    assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
}

#[kithara::test]
fn rejected_free_geometry_receipt_clears_the_exact_preparing_state() {
    let (mut deck, control, mut rig, _) = sounding();
    let before = deck.snapshot();
    rig.run(|out| {
        LinkedPlayer::retime(
            &mut deck,
            &trajectory(150.0, 4),
            &[SessionFrame::new(96_000)],
            out,
        );
    });
    let seq = control.commands()[0].0;
    rig.run(|out| LinkedPlayer::sync(&mut deck, false, out))
        .expect("free");
    control.clear();
    assert!(
        matches!(rig.settle(&mut deck, seq, &Outcome::Rejected(Rejection::Stale)), Settled::Rejected { seq: rejected, reason: Rejection::Stale } if rejected == seq)
    );
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(deck.snapshot().sync, SyncStatus::Off);
    assert_track_unchanged(deck.snapshot().as_ref(), before.as_ref());
    assert!(control.commands().is_empty());
    assert!(matches!(
        rig.apply(&mut deck, seq, 96_000),
        Settled::Pending
    ));
}

#[kithara::test]
fn an_armed_member_keeps_the_timeline_from_being_left() {
    let (mut deck, control, mut rig, _) = silent();
    let start = rig
        .run(|out| {
            deck.apply(
                TrackCommand::Play {
                    at: When::At(SessionFrame::new(96_000)),
                },
                out,
            )
        })
        .expect("entry")
        .expect("start");
    control.clear();
    assert_eq!(
        rig.run(|out| LinkedPlayer::sync(&mut deck, false, out))
            .expect("off while pending"),
        None
    );
    assert_eq!(deck.snapshot().sync, SyncStatus::Off);
    assert!(control.commands().is_empty());
    assert!(
        matches!(rig.apply(&mut deck, start, 96_000), Settled::Applied { seq, at } if seq == start && at == SessionFrame::new(96_000))
    );
    assert_eq!(
        deck.snapshot().as_ref().status,
        TrackStatus::Playing {
            since: SessionFrame::new(96_000)
        }
    );
    assert_eq!(deck.snapshot().sync, SyncStatus::Off);
}
