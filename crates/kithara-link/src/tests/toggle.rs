use kithara_host::{DeckId, HostOwner};
use kithara_play::{PlayError, SessionError};
use kithara_test_utils::kithara;

use super::{
    fixtures::{grid, ordinary, provisional, sounding},
    host_fixture::{Probe, host, register, register_ordinary},
};
use crate::{GridAnswer, LinkedHostCommand, LinkedHostDeck, SyncStatus};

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
