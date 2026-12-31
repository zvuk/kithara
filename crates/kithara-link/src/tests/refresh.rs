use kithara_command::{Rejection, Seq, When};
use kithara_host::{HostOwner, ResolvedLaunch, api::Tempo, resolve_launch};
use kithara_play::{
    Bound, HostedDeck, PlayError, Player, Position, Settled, Track, TrackClock, TrackCommand,
    TrackReceipt, TrackStatus,
};
use kithara_render::bridge::{DeckEvent, Slot};
use kithara_signal::{FrameCount, SessionFrame};
use kithara_sync::SpeedCurve;
use kithara_test_utils::{bufpool::TestPools, kithara};

use super::{
    fixtures::{
        Command, Control, Deck, Rig, answer, deck, grid, load, position, provisional, sound,
        sounding, source_grid, synced, trajectory,
    },
    host_fixture::{host, register, tempo},
};
use crate::{LinkedPlayer, SourceGrid, SyncStatus, TempoTrajectory, entry};

fn pending(beat_frames: u32, cue: u32, start: i64) -> (Deck, Control, Rig, Seq, Seq) {
    let (mut deck, control) = deck(trajectory(120.0, 4));
    let mut rig = Rig::new(30_000);
    rig.delivery = FrameCount::new(0);
    rig.run(|out| LinkedPlayer::sync(&mut deck, true, out))
        .expect("sync");
    let loading = load(&mut deck, &mut rig, cue);
    rig.apply(&mut deck, loading, 30_000);
    control.clear();
    answer(&mut deck, &mut rig, grid(beat_frames, 0, None, 480_000));
    let prepared = control.commands()[0].0;
    rig.apply(&mut deck, prepared, 30_000);
    control.clear();
    let seq = rig
        .run(|out| {
            deck.apply(
                TrackCommand::Play {
                    at: When::At(SessionFrame::new(start)),
                },
                out,
            )
        })
        .expect("entry")
        .expect("start");
    control.clear();
    (deck, control, rig, loading, seq)
}

#[kithara::test]
fn a_tempo_commit_before_the_activation_moves_it_onto_the_live_beat() {
    let (mut deck, control, mut rig, _, old) = pending(24_000, 30_000, 48_000);
    assert_eq!(deck.snapshot().as_ref().position, position(48_000));
    let mut host = trajectory(120.0, 4);
    host.push(SessionFrame::new(36_000), Tempo::new(150.0).expect("tempo"))
        .expect("step");
    rig.now = SessionFrame::new(36_000);
    rig.run(|out| LinkedPlayer::retime(&mut deck, &host, &[SessionFrame::new(36_000)], out));
    let commands = control.commands();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].0, commands[1].0);
    assert_ne!(commands[0].0, old);
    assert_eq!(
        commands[0].1,
        Command::Speed(SpeedCurve::Constant(1.25), When::Next)
    );
    assert_eq!(commands[1].1, Command::Seek(position(48_000)));
    assert!(matches!(
        rig.apply(&mut deck, old, 48_000),
        Settled::Rejected {
            reason: Rejection::Stale,
            ..
        }
    ));
    assert_eq!(deck.snapshot().as_ref().status, TrackStatus::Loaded);
    rig.apply(&mut deck, commands[0].0, 36_000);
    control.clear();
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    let starts = control.commands();
    assert_eq!(starts.len(), 1);
    assert_eq!(
        starts[0].1,
        Command::Play(When::At(SessionFrame::new(45_648)))
    );
    assert_eq!(f64::from(host.beat_at(SessionFrame::new(45_648))), 2.0);
    assert!(f64::from(host.beat_at(SessionFrame::new(45_647))) < 2.0);
    assert!(f64::from(host.beat_at(SessionFrame::new(45_649))) > 2.0);
    assert_eq!(deck.snapshot().as_ref().position, position(48_000));
}

#[kithara::test]
fn every_pending_member_moves_in_one_transaction_onto_its_own_map() {
    let mut members = [
        pending(24_000, 30_000, 48_000),
        pending(20_000, 10_000, 48_000),
    ];
    let mut host = trajectory(120.0, 4);
    host.push(SessionFrame::new(36_000), Tempo::new(150.0).expect("tempo"))
        .expect("step");
    for (deck, control, rig, _, old) in &mut members {
        rig.now = SessionFrame::new(36_000);
        let source = deck.snapshot().as_ref().position;
        rig.run(|out| LinkedPlayer::retime(deck, &host, &[SessionFrame::new(36_000)], out));
        let commands = control.commands();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].0, commands[1].0);
        assert!(commands[0].0 > *old);
        assert_eq!(commands[1].1, Command::Seek(source));
        assert!(matches!(
            rig.apply(deck, *old, 48_000),
            Settled::Rejected {
                reason: Rejection::Stale,
                ..
            }
        ));
        rig.apply(deck, commands[0].0, 36_000);
        assert_eq!(deck.snapshot().as_ref().position, source);
        assert_eq!(
            deck.entry(Bound::AtOrAfter(SessionFrame::new(36_000))),
            Some(SessionFrame::new(45_648))
        );
    }
    assert_ne!(
        members[0].0.snapshot().as_ref().item,
        members[1].0.snapshot().as_ref().item
    );
    assert_ne!(
        (
            members[0].0.snapshot().as_ref().item,
            members[0].1.commands()[0].0
        ),
        (
            members[1].0.snapshot().as_ref().item,
            members[1].1.commands()[0].0
        )
    );
    assert_eq!(members[0].0.snapshot().as_ref().speed, 1.25);
    assert_eq!(members[1].0.snapshot().as_ref().speed, 25.0 / 24.0);
}

#[kithara::test]
fn an_activation_pushed_past_its_window_is_withdrawn() {
    let (mut deck, control, mut rig, _, old) = pending(24_000, 30_000, 48_000);
    let mut host = trajectory(120.0, 4);
    host.push(SessionFrame::new(36_000), Tempo::new(90.0).expect("tempo"))
        .expect("step");
    rig.now = SessionFrame::new(36_000);
    rig.run(|out| LinkedPlayer::retime(&mut deck, &host, &[SessionFrame::new(36_000)], out));
    let commands = control.commands();
    assert_eq!(commands.len(), 2);
    assert_eq!(
        deck.entry(Bound::AtOrAfter(SessionFrame::new(36_000))),
        None,
        "the replacement needs its own readiness receipt"
    );
    rig.apply(&mut deck, commands[0].0, 36_000);
    assert_eq!(
        deck.entry(Bound::AtOrAfter(SessionFrame::new(36_000))),
        Some(SessionFrame::new(51_920))
    );
    assert_eq!(
        deck.entry(Bound::AtOrBefore(SessionFrame::new(48_000))),
        Some(SessionFrame::new(24_000))
    );
    assert!(matches!(
        rig.apply(&mut deck, old, 48_000),
        Settled::Rejected {
            reason: Rejection::Stale,
            ..
        }
    ));
    assert_eq!(deck.snapshot().as_ref().status, TrackStatus::Loaded);
    assert_eq!(deck.snapshot().as_ref().position, position(48_000));
}

#[kithara::test]
fn a_replaced_member_grid_withdraws_its_preparation() {
    let (mut deck, control, mut rig, _, old) = pending(24_000, 30_000, 48_000);
    answer(&mut deck, &mut rig, grid(24_000, 12_000, None, 480_000));
    let commands = control.commands();
    assert_eq!(commands.len(), 2);
    assert_ne!(commands[0].0, old);
    assert_eq!(commands[0].0, commands[1].0);
    let held = deck.snapshot();
    assert!(matches!(
        rig.apply(&mut deck, old, 48_000),
        Settled::Rejected {
            reason: Rejection::Stale,
            ..
        }
    ));
    assert_eq!(deck.snapshot().as_ref().position, held.as_ref().position);
    assert_eq!(deck.snapshot().as_ref().status, held.as_ref().status);
    assert_eq!(deck.snapshot().sync, held.sync);
}

#[kithara::test]
fn a_local_tempo_commit_moves_the_pending_member() {
    let (mut host, _) = host();
    let (deck, control, _, _, old) = pending(24_000, 30_000, 48_000);
    let (_, probe) = register(&mut host, deck, &control);
    tempo(&mut host, 150.0, 36_000).expect("Host tempo");
    let commands = control.commands();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[0].0, commands[1].0);
    assert_ne!(commands[0].0, old);
    assert_eq!(commands[1].1, Command::Seek(position(48_000)));
    assert_eq!(
        f64::from(probe.trajectory().beat_at(SessionFrame::new(45_648))),
        2.0
    );
    assert_eq!(
        probe
            .trajectory()
            .frame_at(kithara_sync::SessionBeat::new(2.0).expect("entry beat")),
        SessionFrame::new(45_648)
    );
}

#[kithara::test]
fn a_root_tempo_reaches_the_pending_member_two_levels_down() {
    let (mut host, _) = host();
    let (deck, control, _, _, old) = pending(24_000, 30_000, 48_000);
    let (id, probe) = register(&mut host, deck, &control);
    tempo(&mut host, 150.0, 36_000).expect("root tempo");
    let commands = control.commands();
    assert_eq!(commands.len(), 2);
    assert_ne!(commands[0].0, old);
    assert_eq!(commands[1].1, Command::Seek(position(48_000)));
    assert_eq!(
        f64::from(probe.trajectory().beat_at(SessionFrame::new(45_648))),
        2.0
    );
    assert!(SessionFrame::new(45_648) < SessionFrame::new(48_000));
    host.with_deck(id, &mut |deck, out, pass| deck.tick(pass, out))
        .expect("registered descendant");
    probe.read(|observation| {
        assert_eq!(observation.snapshot.as_ref().position, position(48_000));
        assert_eq!(observation.snapshot.as_ref().status, TrackStatus::Loaded);
    });
}

#[kithara::test]
fn leaving_the_timeline_withdraws_every_preparation() {
    let (mut deck, control) = deck(trajectory(120.0, 4));
    let mut rig = Rig::new(0);
    rig.run(|out| LinkedPlayer::sync(&mut deck, true, out))
        .expect("sync");
    let loading = load(&mut deck, &mut rig, 30_000);
    rig.apply(&mut deck, loading, 0);
    assert_eq!(
        rig.run(|out| deck.apply(TrackCommand::Play { at: When::Next }, out))
            .expect("waiting entry"),
        None
    );
    assert_eq!(
        deck.snapshot().sync,
        SyncStatus::WaitingForGrid {
            required: position(30_000)
        }
    );
    control.clear();
    assert_eq!(
        rig.run(|out| LinkedPlayer::sync(&mut deck, false, out))
            .expect("free"),
        None
    );
    answer(&mut deck, &mut rig, grid(24_000, 0, None, 480_000));
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert!(control.commands().is_empty());
    assert_eq!(deck.snapshot().sync, SyncStatus::Off);
    assert_eq!(deck.snapshot().as_ref().status, TrackStatus::Loaded);
    assert_eq!(deck.snapshot().as_ref().position, position(30_000));
}

#[kithara::test]
fn a_child_refusing_the_segment_keeps_every_preparation() {
    let (mut host, clock) = host();
    let mut held = Vec::new();
    for room in [32, 0] {
        let (deck, control, _, _, _) = pending(24_000, 30_000, 48_000);
        let (_, probe) = register(&mut host, deck, &control);
        control.edit(|script| script.snapshot.lane_room = room);
        let before = probe.read(|observation| observation.snapshot.clone());
        probe.clear();
        held.push((control, probe, before));
    }
    assert!(matches!(
        tempo(&mut host, 150.0, 36_000),
        Err(PlayError::Full("lane"))
    ));
    assert!(clock.edit(|script| script.sent.is_empty()));
    for (control, probe, before) in held {
        assert!(control.commands().is_empty());
        probe.read(|observation| {
            assert!(observation.trajectories.is_empty());
            assert_eq!(observation.snapshot.sync, before.sync);
            assert_eq!(
                observation.snapshot.as_ref().position,
                before.as_ref().position
            );
            assert_eq!(observation.snapshot.as_ref().status, before.as_ref().status);
            assert_eq!(
                observation.snapshot.as_ref().pending_lane,
                before.as_ref().pending_lane
            );
        });
    }
}

#[kithara::test]
#[case::recovery(true, true, true)]
#[case::closed_by_transport(false, true, true)]
#[case::stale_item(true, false, true)]
#[case::foreign_slot(true, true, false)]
fn sync_sends_no_alignment_when_pcm_recovers(
    #[case] recovered: bool,
    #[case] same_item: bool,
    #[case] same_slot: bool,
) {
    // The RT keeps a synced track on session time through the dropout.
    let (mut deck, control, mut rig, _) = sounding();
    let event = underrun_ended(&deck, recovered, same_item, same_slot);
    rig.now = SessionFrame::new(128);
    rig.run(|out| Player::settle(&mut deck, TrackReceipt::Event(event), out));
    assert!(control.commands().is_empty(), "{:?}", control.commands());
}

#[kithara::test]
fn a_synced_track_keeps_session_time_and_a_free_one_media_time() {
    let (mut deck, control) = deck(trajectory(120.0, 4));
    let mut rig = Rig::new(0);
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(control.edit(|script| script.clock), TrackClock::Media);

    rig.run(|out| LinkedPlayer::sync(&mut deck, true, out))
        .expect("sync");
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(control.edit(|script| script.clock), TrackClock::Session);

    rig.run(|out| LinkedPlayer::sync(&mut deck, false, out))
        .expect("free");
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(control.edit(|script| script.clock), TrackClock::Media);
}

#[kithara::test]
fn a_refused_clock_is_sent_on_the_next_pass() {
    let (mut deck, control) = deck(trajectory(120.0, 4));
    let mut rig = Rig::new(0);
    rig.run(|out| LinkedPlayer::sync(&mut deck, true, out))
        .expect("sync");
    control.edit(|script| script.clock_refusal = Some(PlayError::Full("deck")));
    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(control.edit(|script| script.clock), TrackClock::Media);

    rig.run_pass(|out, pass| HostedDeck::tick(&mut deck, pass, out));
    assert_eq!(control.edit(|script| script.clock), TrackClock::Session);
}

#[kithara::test]
fn sync_owns_the_clock_of_a_linked_track() {
    let (mut deck, control) = deck(trajectory(120.0, 4));
    let mut rig = Rig::new(0);
    assert!(matches!(
        rig.run(|out| deck.apply(TrackCommand::Clock(TrackClock::Session), out)),
        Err(PlayError::InvalidConfiguration { .. })
    ));
    assert_eq!(control.edit(|script| script.clock), TrackClock::Media);
}

#[kithara::test]
fn a_recovered_underrun_keeps_a_seek_waiting_for_the_grid() {
    // Only a grid a later revision can extend leaves a seek past its end waiting.
    let (mut deck, control, mut rig, _) =
        synced(provisional(&grid(24_000, 0, Some((4, 0)), 960_000)));
    sound(&control, &mut rig, 0, 0);
    let beyond = position(2_000_000);
    assert_eq!(
        rig.run(|out| deck.apply(TrackCommand::Seek { to: beyond }, out))
            .expect("seek waits for the grid"),
        None
    );
    let event = underrun_ended(&deck, true, true, true);
    rig.now = SessionFrame::new(128);
    rig.run(|out| Player::settle(&mut deck, TrackReceipt::Event(event), out));
    assert!(control.commands().is_empty());
    assert_eq!(
        deck.snapshot().sync,
        SyncStatus::WaitingForGrid { required: beyond }
    );
}

fn underrun_ended(deck: &Deck, recovered: bool, same_item: bool, same_slot: bool) -> DeckEvent {
    let track = deck.snapshot().track;
    DeckEvent::UnderrunEnded {
        slot: if same_slot {
            track.slot.expect("resident slot")
        } else {
            Slot::new(1)
        },
        item: if same_item {
            track.item
        } else {
            kithara_events::TrackId::allocate()
        },
        at: SessionFrame::new(128),
        position: Some(track.position),
        frames: 128,
        recovered,
    }
}

#[kithara::test]
fn output_demand_is_forwarded_through_link_decorators() {
    let (linked, control) = deck(trajectory(120.0, 4));
    assert!(!Track::wants_output(&linked));
    assert!(!HostedDeck::wants_output(&linked));
    control.edit(|script| script.snapshot.status = TrackStatus::Loading);
    assert!(Track::wants_output(&linked));
    assert!(HostedDeck::wants_output(&linked));
    let hosted: crate::LinkedHostDeck<TestPools> = crate::LinkedHostDeck::Linked(Box::new(linked));
    assert!(HostedDeck::wants_output(&hosted));
    control.edit(|script| script.snapshot.status = TrackStatus::Paused { at: position(0) });
    assert!(!HostedDeck::wants_output(&hosted));
    let (ordinary, control) = super::fixtures::ordinary();
    let hosted: crate::LinkedHostDeck<TestPools> =
        crate::LinkedHostDeck::Ordinary(Box::new(ordinary));
    assert!(!HostedDeck::wants_output(&hosted));
    control.edit(|script| script.snapshot.pending_lane = true);
    assert!(HostedDeck::wants_output(&hosted));
}

#[kithara::test]
fn launch_matches_link_entry() {
    fn shared_period(host_bars: u16, meter_bars: Option<u16>) -> f64 {
        let mut period = host_bars;
        let mut remainder = meter_bars.unwrap_or(1);
        while remainder != 0 {
            (period, remainder) = (remainder, period % remainder);
        }
        f64::from(period)
    }

    fn phase(host: &TempoTrajectory, source: &SourceGrid, cue: Position, period: f64) -> f64 {
        let rate = f64::from(host.sample_rate().get());
        let beat = source
            .beat_at_frame(cue.as_secs_f64() * rate)
            .expect("invariant: the cue lies on the answered grid");
        beat.rem_euclid(period)
    }

    fn launched(
        host: &TempoTrajectory,
        origin: f64,
        period: f64,
        start: SessionFrame,
    ) -> SessionFrame {
        match kithara_host::resolve_launch(
            host,
            origin,
            Some(period),
            start..SessionFrame::new(i64::MAX),
        ) {
            Ok(ResolvedLaunch { frame, .. }) => frame,
            Err(reject) => panic!("the window admits a launch: {reject}"),
        }
    }

    let constant = trajectory(120.0, 4);
    let source = source_grid(&grid(24_000, 0, None, 480_000));
    let period = shared_period(4, None);
    let cue = position(30_000);
    let origin = phase(&constant, &source, cue, period);
    assert_eq!(
        entry(
            &constant,
            &source,
            cue,
            Bound::AtOrAfter(SessionFrame::new(48_000))
        ),
        Some(SessionFrame::new(54_000))
    );
    assert_eq!(
        launched(&constant, origin, period, SessionFrame::new(48_000)),
        SessionFrame::new(54_000)
    );

    let mut stepped = trajectory(120.0, 4);
    stepped
        .push(
            SessionFrame::new(36_000),
            Tempo::new(150.0).expect("invariant: the fixture tempo is a positive rate"),
        )
        .expect("invariant: the step frame is free after the anchor");
    let cue = position(48_000);
    let origin = phase(&stepped, &source, cue, period);
    assert_eq!(
        entry(
            &stepped,
            &source,
            cue,
            Bound::AtOrAfter(SessionFrame::new(36_000))
        ),
        Some(SessionFrame::new(45_648))
    );
    assert_eq!(
        launched(&stepped, origin, period, SessionFrame::new(36_000)),
        SessionFrame::new(45_648)
    );

    let mut ramped = trajectory(120.0, 4);
    ramped
        .push(
            SessionFrame::new(47_400),
            Tempo::new(150.0).expect("invariant: the fixture tempo is a positive rate"),
        )
        .expect("invariant: the step frame is free after the anchor");
    let origin = phase(&ramped, &source, cue, period);
    let mid_ramp = launched(&ramped, origin, period, SessionFrame::new(45_000));
    assert_eq!(
        Some(mid_ramp),
        entry(
            &ramped,
            &source,
            cue,
            Bound::AtOrAfter(SessionFrame::new(45_000))
        )
    );
    let tempo = ramped.tempo_at(mid_ramp).beats_per_minute();
    assert!((120.0..150.0).contains(&tempo));

    let mut slowed = trajectory(120.0, 4);
    slowed
        .push(
            SessionFrame::new(36_000),
            Tempo::new(90.0).expect("invariant: the fixture tempo is a positive rate"),
        )
        .expect("invariant: the step frame is free after the anchor");
    let origin = phase(&slowed, &source, cue, period);
    assert_eq!(
        entry(
            &slowed,
            &source,
            cue,
            Bound::AtOrAfter(SessionFrame::new(36_000))
        ),
        Some(SessionFrame::new(51_920))
    );
    assert_eq!(
        launched(&slowed, origin, period, SessionFrame::new(36_000)),
        SessionFrame::new(51_920)
    );
    assert_eq!(
        entry(
            &slowed,
            &source,
            cue,
            Bound::AtOrAfter(SessionFrame::new(24_000))
        ),
        Some(SessionFrame::new(24_000))
    );
    assert_eq!(
        launched(&slowed, origin, period, SessionFrame::new(24_000)),
        SessionFrame::new(24_000)
    );

    let metered_source = source_grid(&grid(24_000, 0, Some((4, 0)), 480_000));
    let bar_period = shared_period(4, Some(4));
    let origin = phase(&stepped, &metered_source, cue, bar_period);
    assert_eq!(
        entry(
            &stepped,
            &metered_source,
            cue,
            Bound::AtOrAfter(SessionFrame::new(36_000))
        ),
        Some(SessionFrame::new(45_648))
    );
    assert_eq!(
        launched(&stepped, origin, bar_period, SessionFrame::new(36_000)),
        SessionFrame::new(45_648)
    );

    let origin = phase(&constant, &source, position(30_000), period) - period;
    assert_eq!(
        entry(
            &constant,
            &source,
            position(30_000),
            Bound::AtOrAfter(SessionFrame::new(30_000))
        ),
        Some(SessionFrame::new(30_000))
    );
    assert_eq!(
        launched(&constant, origin, period, SessionFrame::new(30_000)),
        SessionFrame::new(30_000)
    );
}
