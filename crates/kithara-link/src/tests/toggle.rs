use kithara_events::TrackId;
use kithara_host::{DeckId, HostOwner};
use kithara_play::{
    HostedDeck, PlayError, PlayWorker, PlayWorkerConfig, Player, PlayerConfig, PlayerFactory,
    ResourcePrep, SessionError, TrackFactory, TrackSettings,
};
use kithara_queue::{Queue, QueueConfig};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara,
};

use super::{
    fixtures::{Rig, grid, ordinary, provisional, sounding, trajectory},
    host_fixture::{Probe, host, register, register_ordinary},
};
use crate::{
    GridAnswer, LinkedConfig, LinkedFactory, LinkedHostCommand, LinkedHostDeck, LinkedPlayer,
    SyncStatus,
};

fn linked_queue() -> Queue<TestPools, LinkedFactory<PlayerFactory>> {
    let factory = LinkedFactory::new(
        LinkedConfig::builder()
            .inner(PlayerFactory)
            .trajectory(trajectory(120.0, 4))
            .build(),
    );
    let prep = ResourcePrep::builder()
        .worker(PlayWorker::new(PlayWorkerConfig::builder(pools()).build()))
        .build();
    Queue::new(QueueConfig::with_factory(factory).prep(prep).build())
}

#[kithara::test]
fn two_toggles_before_the_first_queue_publication_restore_the_default() {
    let (mut host, _) = host();
    let queue = linked_queue();
    let control = queue.control();
    let id = DeckId::allocate().expect("queue identity");
    host.register(id, Box::new(LinkedHostDeck::Linked(Box::new(queue))))
        .expect("linked queue");
    for expected in [true, false] {
        host.apply(LinkedHostCommand::ToggleSync { deck: id })
            .expect("toggle");
        assert_eq!(control.snapshot().sync_default, Some(false));
        host.with_deck(id, &mut |member, _, _| {
            let LinkedHostDeck::Linked(deck) = member else {
                panic!("linked queue");
            };
            assert_eq!(deck.sync_requested(), expected);
        })
        .expect("registered queue");
    }
    host.with_deck(id, &mut |deck, out, pass| deck.tick(pass, out))
        .expect("publish");
    assert_eq!(control.snapshot().sync_default, Some(false));
}

#[kithara::test]
fn a_new_track_inherits_intent_without_consumed_progress() {
    let mut queue = linked_queue();
    let mut rig = Rig::new(256);
    for requested in [true, false] {
        rig.run(|out| queue.sync(requested, out))
            .expect("set intent");
        rig.run_pass(|out, pass| HostedDeck::tick(&mut queue, pass, out));
        let view = queue.control().snapshot();
        assert_eq!(view.sync_default, Some(requested));
        assert_eq!(view.session_frame, Some(rig.now));
        assert!(view.track.is_none());
        let track = queue
            .factory()
            .track(PlayerConfig {
                item: TrackId::allocate(),
                slot: None,
                settings: TrackSettings::builder().speed(1.25).build(),
            })
            .expect("next item");
        let snapshot = track.snapshot();
        let sync = snapshot.track.sync.expect("linked track");
        assert_eq!(sync.requested, requested);
        assert_eq!(sync.accepted, None);
        assert_eq!(snapshot.track.consumed_epoch, None);
        if requested {
            assert!(matches!(sync.status, SyncStatus::WaitingForGrid { .. }));
        } else {
            assert_eq!(sync.status, SyncStatus::Off);
            assert_eq!(snapshot.track.speed, 1.25);
        }
    }
}

fn requested(probe: &Probe) -> bool {
    probe.read(|observation| {
        observation
            .snapshot
            .as_ref()
            .sync
            .expect("linked observation")
            .requested
    })
}

#[kithara::test]
#[case::initially_on(true)]
#[case::initially_off(false)]
fn two_toggles_without_a_snapshot_restore_the_owner_intent(#[case] initial: bool) {
    let (mut host, _) = host();
    let (deck, control, _, _) = sounding();
    let (id, probe) = register(&mut host, deck, &control);
    if !initial {
        host.apply(LinkedHostCommand::Sync {
            deck: id,
            on: false,
        })
        .expect("explicit off");
    }
    assert_eq!(requested(&probe), initial);
    probe.read(|observation| observation.frozen = true);
    for expected in [!initial, initial] {
        host.apply(LinkedHostCommand::ToggleSync { deck: id })
            .expect("toggle");
        host.with_deck(id, &mut |member, _, _| {
            let LinkedHostDeck::Linked(deck) = member else {
                panic!("linked member");
            };
            assert_eq!(deck.sync_requested(), expected);
        })
        .expect("registered member");
        assert_eq!(requested(&probe), initial);
    }
}

#[kithara::test]
fn explicit_sync_still_sets_the_owner_intent() {
    let (mut host, _) = host();
    let (deck, control, _, _) = sounding();
    let (id, probe) = register(&mut host, deck, &control);
    host.apply(LinkedHostCommand::Sync {
        deck: id,
        on: false,
    })
    .expect("explicit off");
    assert!(!requested(&probe));
    probe.read(|observation| assert_eq!(observation.snapshot.sync, SyncStatus::Off));
    host.apply(LinkedHostCommand::Sync { deck: id, on: true })
        .expect("explicit on");
    assert!(requested(&probe));
    host.apply(LinkedHostCommand::Sync { deck: id, on: true })
        .expect("repeated explicit on");
    assert!(requested(&probe));
}

#[kithara::test]
fn a_toggle_after_a_grid_refusal_clears_the_held_intent() {
    let (mut host, _) = host();
    let (deck, control, _, _) = sounding();
    let (id, probe) = register(&mut host, deck, &control);
    let item = probe.read(|observation| observation.snapshot.as_ref().item);
    host.apply(LinkedHostCommand::Grid {
        deck: id,
        answer: GridAnswer {
            item,
            model: Ok(provisional(&grid(120_000, 0, None, 960_000))),
        },
    })
    .expect("the provisional grid reaches its owner");
    probe.read(|observation| {
        assert_eq!(observation.snapshot.sync, SyncStatus::Unsyncable);
        assert!(
            observation
                .snapshot
                .as_ref()
                .sync
                .expect("linked observation")
                .requested
        );
    });
    host.apply(LinkedHostCommand::ToggleSync { deck: id })
        .expect("toggle held intent");
    assert!(!requested(&probe));
    probe.read(|observation| assert_eq!(observation.snapshot.sync, SyncStatus::Off));
}

#[kithara::test]
fn toggle_sync_refuses_ordinary_and_missing_members() {
    let (mut host, _) = host();
    let (plain, ordinary) = ordinary();
    let ordinary_id = register_ordinary(&mut host, plain);
    let missing = DeckId::allocate().expect("missing member identity");
    assert!(matches!(
        host.apply(LinkedHostCommand::ToggleSync { deck: ordinary_id }),
        Err(PlayError::InvalidParameter { name, .. }) if name == "sync"
    ));
    assert!(matches!(
        host.apply(LinkedHostCommand::ToggleSync { deck: missing }),
        Err(PlayError::Session(SessionError::DeckNotFound(id))) if id == missing
    ));
    assert!(ordinary.commands().is_empty());
}
