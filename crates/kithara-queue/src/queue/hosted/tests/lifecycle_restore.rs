use kithara_audio::TrackFailureKind;
use kithara_command::{Port, When};
use kithara_config::ConfigOwner;
use kithara_events::EventReceiver;
use kithara_platform::{CancelToken, time::Duration};
use kithara_play::{
    DeckMixSettingsChange, OutputSnapshot, PitchStep, Track, TrackCommand, TrackSettingsChange,
    WarpControlsChange,
};
use kithara_render::{Dispatched, DispatcherCommand, LaneApplied, LaneCommand, bridge::SlotMark};
use kithara_signal::SegmentId;
use kithara_test_utils::cancel_token;

use super::{
    ActionAtItemEnd, AssetStore, DeckMixSettings, DeckMixerConfig, DeckPart, DeckPass,
    FixtureSource, FrameCount, HostedDeck, LaneFrame, NonZeroU32, Outbox, Outcome, PlayError,
    PlayWorker, PlayWorkerConfig, Player, PlayingStatus, Queue, QueueCommand, QueueConfig,
    QueueError, QueueEvent, ResourceConfig, ResourcePrep, ResourceSrc, Role, Seq, SessionFrame,
    StorageBackend, TestPools, TrackId, TrackReceipt, TrackSource, TrackStatus, WorkerOwner,
    answer_load, empty_queue, kithara, mock, pending_selection, pools, with_outbox, worker_owner,
};
use crate::{
    CrossfadeLength::Seconds, NavigationState, QueueSettingsChange, Transition, mock::fixture_uri,
    queue::types::Placement,
};

fn apply(
    queue: &mut Queue<TestPools>,
    rig: &mut mock::DeckRig<TestPools>,
    command: QueueCommand<TestPools>,
) -> Result<Option<Seq>, PlayError> {
    with_outbox(queue, rig, |queue, out| Player::apply(queue, command, out))
}

fn apply_mix(
    queue: &mut Queue<TestPools>,
    rig: &mut mock::DeckRig<TestPools>,
    mix: &mut kithara_command::Live<DeckMixSettings, kithara_play::DeckProtocol>,
    command: QueueCommand<TestPools>,
) -> Result<Option<Seq>, PlayError> {
    let output = mock::output(None).get();
    let deck = queue.deck.mixer.clone();
    let pass = DeckPass {
        mix: *mix.config(),
        suspended: false,
        now: SessionFrame::new(256),
        delivery: FrameCount::new(128),
        deck_delivery: FrameCount::new(128),
        output: &output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
    let mut out = Outbox::new(&mut scope, &mut rig.dispatcher)
        .in_pass(pass)
        .lend_mix(mix);
    HostedDeck::tick(queue, pass, &mut out);
    Player::apply(queue, command, &mut out)
}

#[kithara::hang_watchdog]
fn changes(events: &mut EventReceiver<QueueEvent>) -> Vec<Option<TrackId>> {
    let mut changes = Vec::new();
    while let Ok(envelope) = events.try_recv() {
        hang_tick!();
        if let QueueEvent::CurrentTrackChanged { id } = envelope.event {
            changes.push(id);
        }
        hang_reset!();
    }
    changes
}

#[kithara::test]
fn advance_stops_at_end() {
    let ids = [TrackId::allocate(), TrackId::allocate()];
    let mut navigation = NavigationState::new(2);
    let mut current = Some(ids[0]);
    navigation.commit(None, ids[0], crate::AdvanceReason::UserSelect, &ids);
    assert_eq!(navigation.next(&ids, current, false, false), Some(ids[1]));
    navigation.commit(current, ids[1], crate::AdvanceReason::UserNext, &ids);
    current = Some(ids[1]);
    assert_eq!(navigation.next(&ids, current, false, false), None);
    assert_eq!(current, Some(ids[1]));
}

#[kithara::test(tokio)]
async fn insert_and_remove_preserve_resource(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, _, fixture_directory) = empty_queue(&worker_owner.0);
    let id = TrackId::allocate();
    queue.insert_entry(
        id,
        TrackSource::Uri("first".to_owned()),
        kithara_play::Position::ZERO,
        Placement::Append,
    );
    let removed = queue.tracks.records_mut().remove(0);
    assert_eq!(removed.source.uri(), Some("first"));
    assert_eq!(queue.tracks.records().len(), 0);
    drop(queue);
    fixture_directory.finish().await;
}

#[kithara::test(tokio)]
#[case(false)]
#[case(true)]
async fn announce_carries_the_item_identity(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] loaded: bool,
) {
    let (mut queue, mut rig, dir) = empty_queue(&worker_owner.0);
    let id = TrackId::from(7_u64);
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Append {
            position: kithara_play::Position::ZERO,
            id,
            source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
        },
    )
    .expect("insert identity");
    let mut events = queue.control().subscribe();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id,
            transition: Transition::None,
        },
    )
    .expect("select identity");
    if loaded {
        answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
        crate::mock::finish(&mut queue, &mut rig);
    } else {
        let incoming = queue
            .incoming_index(id)
            .expect("identity before resource open");
        assert!(matches!(
            queue
                .active
                .get(incoming)
                .expect("queued identity")
                .track
                .snapshot()
                .as_ref()
                .status,
            PlayingStatus::Loading
        ));
        queue
            .enter_target(
                incoming,
                SessionFrame::new(0),
                crate::AdvanceReason::UserSelect,
            )
            .expect("announce queued identity");
        queue.publish();
    }
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id,
            transition: Transition::None,
        },
    )
    .expect("repeat selection");
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(changes(&mut events), [Some(id)]);
    assert!(events.try_recv().is_err());
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn clear_resets_cursor_and_announce(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, first, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id: second,
            transition: Transition::None,
        },
    )
    .expect("select second");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(queue.control().current_index(), Some(1));
    apply(&mut queue, &mut rig, QueueCommand::RemoveAll).expect("clear");
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(queue.current, None);
    assert_eq!(queue.tracks.records().len(), 0);
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Append {
            position: kithara_play::Position::ZERO,
            id: first,
            source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
        },
    )
    .expect("reinsert first");
    let mut events = queue.control().subscribe();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id: first,
            transition: Transition::None,
        },
    )
    .expect("select fresh first");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(queue.control().current_index(), Some(0));
    assert_eq!(changes(&mut events), [Some(first)]);
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn mark_announced_uses_swap_semantics(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, first, second, mut rig, dir) = pending_selection(&worker_owner.0);
    let mut events = queue.control().subscribe();
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(changes(&mut events), [Some(first)]);
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id: first,
            transition: Transition::None,
        },
    )
    .expect("same item");
    crate::mock::finish(&mut queue, &mut rig);
    assert!(changes(&mut events).is_empty());
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id: second,
            transition: Transition::None,
        },
    )
    .expect("different item");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(changes(&mut events), [Some(second)]);
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn player_advance_emits_event(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, _, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let mut events = queue.control().subscribe();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Next {
            transition: Transition::None,
            at: When::Next,
        },
    )
    .expect("next");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert!(matches!(changes(&mut events).as_slice(), [Some(id)] if *id == second));
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(miri, tokio)]
async fn player_advance_through_queue(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, _, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let third = TrackId::allocate();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Append {
            position: kithara_play::Position::ZERO,
            id: third,
            source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
        },
    )
    .expect("third");
    assert_eq!(
        queue.control().current_index(),
        Some(0),
        "load and start the first item"
    );
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Next {
            transition: Transition::None,
            at: When::Next,
        },
    )
    .expect("second");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(
        queue.control().current_index(),
        Some(1),
        "advance and admit the second item"
    );
    assert_eq!(
        queue.current,
        Some(second),
        "settle the second item as current"
    );
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Next {
            transition: Transition::None,
            at: When::Next,
        },
    )
    .expect("third");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(
        queue.control().current_index(),
        Some(2),
        "advance and admit the third item"
    );
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Next {
            transition: Transition::None,
            at: When::Next,
        },
    )
    .expect("exhausted");
    assert_eq!(
        queue.control().current_index(),
        Some(2),
        "exhaustion retains the final cursor"
    );
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
#[case(false, 2)]
#[case(true, 3)]
async fn player_insert_scenarios(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] insert_at_position: bool,
    #[case] expected_count: usize,
) {
    let (mut queue, mut rig, dir) = empty_queue(&worker_owner.0);
    for _ in 0..2 {
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Append {
                position: kithara_play::Position::ZERO,
                id: TrackId::allocate(),
                source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
            },
        )
        .expect("append");
    }
    if insert_at_position {
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Insert {
                id: TrackId::allocate(),
                source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
                after: None,
            },
        )
        .expect("insert first");
    }
    assert_eq!(queue.tracks.records().len(), expected_count);
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
#[case::existing_item(0)]
#[case::out_of_bounds(1)]
#[case::shift_current_index(2)]
async fn player_remove_at_scenarios(#[by_ref] worker_owner: &WorkerOwner, #[case] scenario: u8) {
    let (mut queue, first, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    if scenario == 1 {
        apply(&mut queue, &mut rig, QueueCommand::Remove(second)).expect("one item");
        let unknown = TrackId::from(5_u64);
        assert!(apply(&mut queue, &mut rig, QueueCommand::Remove(unknown)).is_err());
        assert_eq!(queue.tracks.records().len(), 1);
    } else if scenario == 0 {
        assert!(apply(&mut queue, &mut rig, QueueCommand::Remove(first)).is_ok());
        assert_eq!(queue.tracks.records().len(), 1);
    } else {
        let third = TrackId::allocate();
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Append {
                position: kithara_play::Position::ZERO,
                id: third,
                source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
            },
        )
        .expect("third");
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Select {
                id: third,
                transition: Transition::None,
            },
        )
        .expect("select third");
        answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
        crate::mock::finish(&mut queue, &mut rig);
        assert_eq!(queue.control().current_index(), Some(2));
        apply(&mut queue, &mut rig, QueueCommand::Remove(first)).expect("remove earlier");
        assert_eq!(queue.control().current_index(), Some(1));
        assert_eq!(queue.tracks.records().len(), 2);
    }
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn cold_navigation_and_removal_preserve_item_identity(#[by_ref] worker_owner: &WorkerOwner) {
    for count in [2, 3] {
        let (mut queue, mut rig, dir) = empty_queue(&worker_owner.0);
        let ids = [
            TrackId::allocate(),
            TrackId::allocate(),
            TrackId::allocate(),
        ];
        let source = fixture_uri(dir.path(), "entry.wav");
        for &id in &ids[..count] {
            apply(
                &mut queue,
                &mut rig,
                QueueCommand::Append {
                    position: kithara_play::Position::ZERO,
                    id,
                    source: TrackSource::Uri(source.clone()),
                },
            )
            .expect("append cold item");
        }
        let before: Vec<_> = queue
            .control()
            .tracks()
            .iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(before, ids[..count]);
        assert_eq!(queue.control().current_index(), None);
        let unknown = TrackId::allocate();
        assert!(matches!(
            apply(&mut queue, &mut rig, QueueCommand::Remove(unknown)),
            Err(PlayError::ItemConsumed { item }) if item == unknown
        ));
        assert_eq!(
            queue
                .control()
                .tracks()
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            before
        );
        assert_eq!(queue.control().current_index(), None);
        if count == 2 {
            apply(&mut queue, &mut rig, QueueCommand::Remove(ids[0])).expect("remove cold first");
            assert_eq!(queue.control().tracks().len(), 1);
            assert_eq!(queue.control().tracks()[0].id, ids[1]);
            assert_eq!(queue.control().current_index(), None);
            drop((queue, rig));
            dir.finish().await;
            continue;
        }
        answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
        crate::mock::finish(&mut queue, &mut rig);
        assert_eq!(queue.control().current_index(), Some(0));
        assert_eq!(queue.control().current().expect("initial item").id, ids[0]);
        for (index, &id) in ids.iter().enumerate().skip(1) {
            apply(
                &mut queue,
                &mut rig,
                QueueCommand::Next {
                    transition: Transition::None,
                    at: When::Next,
                },
            )
            .expect("next");
            answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
            crate::mock::finish(&mut queue, &mut rig);
            assert_eq!(queue.control().current_index(), Some(index));
            assert_eq!(queue.control().current().expect("advanced item").id, id);
        }
        assert_eq!(queue.control().current_index(), Some(2));
        apply(&mut queue, &mut rig, QueueCommand::Remove(ids[0])).expect("remove earlier");
        assert_eq!(queue.control().current_index(), Some(1));
        assert_eq!(
            queue.control().current().expect("retained current").id,
            ids[2]
        );
        assert_eq!(queue.control().tracks().len(), 2);
        assert_eq!(
            queue
                .control()
                .tracks()
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            ids[1..]
        );
        apply(&mut queue, &mut rig, QueueCommand::Remove(ids[2])).expect("remove current");
        assert_eq!(queue.control().tracks().len(), 1);
        assert_eq!(queue.control().tracks()[0].id, ids[1]);
        drop((queue, rig));
        dir.finish().await;
    }
}

#[kithara::test(tokio)]
#[case::paused(false, true)]
#[case::pause_pending(false, false)]
#[case::resume_pending(true, false)]
#[case::playing(true, true)]
async fn removing_current_preserves_playback_state(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] playing: bool,
    #[case] settle_pause: bool,
) {
    let (mut queue, first, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    if !playing || !settle_pause {
        apply(&mut queue, &mut rig, QueueCommand::Pause { at: When::Next })
            .expect("pause current item");
        if playing {
            apply(&mut queue, &mut rig, QueueCommand::Play { at: When::Next })
                .expect("resume current item");
        }
        if settle_pause {
            crate::mock::finish(&mut queue, &mut rig);
        }
    }
    assert_eq!(queue.control().is_playing(), playing || !settle_pause);
    apply(&mut queue, &mut rig, QueueCommand::Remove(first)).expect("remove current item");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(
        queue.control().current().map(|entry| entry.id),
        Some(second)
    );
    assert_eq!(queue.control().is_playing(), playing);
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
#[case::before_release(false)]
#[case::after_release(true)]
async fn play_after_removing_the_last_item_starts_the_new_queue(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] settle_release: bool,
) {
    let (mut queue, first, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    apply(&mut queue, &mut rig, QueueCommand::Remove(second)).expect("retain current");
    apply(&mut queue, &mut rig, QueueCommand::Pause { at: When::Next }).expect("pause");
    apply(&mut queue, &mut rig, QueueCommand::Remove(first)).expect("remove last");
    if settle_release {
        crate::mock::finish(&mut queue, &mut rig);
    }
    let fresh = TrackId::allocate();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Append {
            position: kithara_play::Position::ZERO,
            id: fresh,
            source: TrackSource::Uri(fixture_uri(dir.path(), "fresh.wav")),
        },
    )
    .expect("append fresh");
    apply(&mut queue, &mut rig, QueueCommand::Play { at: When::Next }).expect("play fresh");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(queue.control().current().map(|entry| entry.id), Some(fresh));
    assert!(queue.control().is_playing());
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn remove_at_shifts_current_and_reopens_announce(#[by_ref] worker_owner: &WorkerOwner) {
    hang_tick!();
    let (mut queue, first, _, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    hang_reset!();
    let third = TrackId::allocate();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Append {
            position: kithara_play::Position::ZERO,
            id: third,
            source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
        },
    )
    .expect("third");
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id: third,
            transition: Transition::None,
        },
    )
    .expect("select third");
    hang_tick!();
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    hang_reset!();
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(queue.control().current_index(), Some(2));
    let mut events = queue.control().subscribe();
    apply(&mut queue, &mut rig, QueueCommand::Remove(first)).expect("remove first");
    assert_eq!(queue.control().current_index(), Some(1));
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id: third,
            transition: Transition::None,
        },
    )
    .expect("same identity at shifted position");
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(changes(&mut events), [Some(third)]);
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog(timeout = Duration::from_secs(1))]
async fn replacing_current_item_re_announces_on_next_play(#[by_ref] worker_owner: &WorkerOwner) {
    hang_tick!();
    let (mut queue, first, _, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    hang_reset!();
    let replacement = TrackId::allocate();
    assert_ne!(replacement, first);
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Insert {
            id: replacement,
            source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
            after: None,
        },
    )
    .expect("replacement at index zero");
    apply(&mut queue, &mut rig, QueueCommand::Remove(first)).expect("remove replaced item");
    crate::mock::finish(&mut queue, &mut rig);
    let mut events = queue.control().subscribe();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id: replacement,
            transition: Transition::None,
        },
    )
    .expect("play replacement");
    hang_tick!();
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    hang_reset!();
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(queue.control().current_index(), Some(0));
    assert_eq!(changes(&mut events), [Some(replacement)]);
    assert_eq!(queue.tracks.records().len(), 2);
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn select_item_out_of_range_returns_typed_error(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, mut rig, fixture_directory) = empty_queue(&worker_owner.0);
    let id = TrackId::from(5_u64);
    let err = with_outbox(&mut queue, &mut rig, |queue, out| {
        queue.apply_command(
            QueueCommand::Select {
                id,
                transition: Transition::None,
            },
            Some(&mock::output(None).get()),
            out,
        )
    })
    .expect_err("unknown item");
    assert!(matches!(err, QueueError::UnknownTrackId(actual) if actual == id));
    assert_eq!(queue.tracks.records().len(), 0);
    drop((queue, rig));
    fixture_directory.finish().await;
}

#[kithara::test(tokio)]
async fn checked_crossfade_update_respects_closed_owner(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, mut rig, fixture_directory) = empty_queue(&worker_owner.0);
    let settings = crate::CrossfadeSettings {
        duration: Seconds(2.0),
        ..Default::default()
    };
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ConfigureQueue(QueueSettingsChange::Crossfade(settings), When::Next),
    )
    .expect("idle crossfade setting");
    assert_eq!(queue.config.settings.crossfade().duration, Seconds(2.0));
    with_outbox(&mut queue, &mut rig, |queue, out| {
        HostedDeck::close(queue, out)
    })
    .expect("close");
    let settings = crate::CrossfadeSettings {
        duration: Seconds(3.0),
        ..Default::default()
    };
    assert!(matches!(
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::ConfigureQueue(QueueSettingsChange::Crossfade(settings), When::Next)
        ),
        Err(PlayError::Closed)
    ));
    assert_eq!(queue.config.settings.crossfade().duration, Seconds(2.0));
    drop((queue, rig));
    fixture_directory.finish().await;
}

#[kithara::test]
fn player_config_values_follow_live_controls(#[by_ref] worker_owner: &WorkerOwner) {
    let prep = ResourcePrep::builder()
        .worker(PlayWorker::new(
            PlayWorkerConfig::builder(pools())
                .worker(worker_owner.0.clone())
                .build(),
        ))
        .build();
    let mut queue = Queue::new(
        QueueConfig::builder()
            .prep(prep)
            .preload_lead(Duration::from_secs(4))
            .settings(
                crate::QueueSettings::builder()
                    .gapless(false)
                    .crossfade(crate::CrossfadeSettings {
                        duration: Seconds(2.0),
                        ..Default::default()
                    })
                    .build(),
            )
            .build(),
    );
    let mut rig = mock::DeckRig::new(DeckMixerConfig::default()).expect("deck rig");
    assert!(!queue.config.settings.gapless());
    assert_eq!(queue.config.settings.crossfade().duration, Seconds(2.0));
    queue.publish();
    assert_eq!(queue.control().crossfade_settings().duration, Seconds(2.0));
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ConfigureQueue(
            QueueSettingsChange::Crossfade(crate::CrossfadeSettings {
                duration: Seconds(3.0),
                ..Default::default()
            }),
            When::Next,
        ),
    )
    .expect("crossfade");
    assert_eq!(queue.control().crossfade_settings().duration, Seconds(3.0));
    assert_eq!(queue.config.settings.crossfade().duration, Seconds(3.0));
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::SetActionAtItemEnd(ActionAtItemEnd::None),
    )
    .expect("disable advance");
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(0.75), When::Next),
    )
    .expect("speed");
    assert_eq!(queue.config.action_at_item_end, ActionAtItemEnd::None);
    assert_eq!(queue.config.track.speed(), 0.75);
    let lead = Duration::from_secs_f64(4.0);
    assert_eq!(queue.config.preload_lead, lead);
    let mut mix = kithara_command::Live::<DeckMixSettings, kithara_play::DeckProtocol>::new(
        DeckMixSettings::default(),
    )
    .expect("deck mix owner");
    apply_mix(
        &mut queue,
        &mut rig,
        &mut mix,
        QueueCommand::Mix(DeckMixSettingsChange::Volume(0.4.into()), When::Next),
    )
    .expect("volume");
    apply_mix(
        &mut queue,
        &mut rig,
        &mut mix,
        QueueCommand::Mix(DeckMixSettingsChange::Muted(true), When::Next),
    )
    .expect("mute");
    let receipts = rig
        .block(SessionFrame::new(256), 0.0)
        .expect("applied live controls");
    for receipt in receipts {
        assert!(matches!(receipt.outcome(), Outcome::Applied { .. }));
        mix.settle(&receipt).expect("mix owner receipt");
    }
    apply_mix(&mut queue, &mut rig, &mut mix, QueueCommand::Tick).expect("publish applied mix");
    assert_eq!(f32::from(mix.config().volume()), 0.4);
    assert!(mix.config().muted());
    assert_eq!(f32::from(queue.control().mix_settings().volume()), 0.4);
    assert!(queue.control().mix_settings().muted());
}

#[kithara::test(miri, tokio)]
async fn remove_all_items_releases_output_state_and_allows_fresh_playback(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, first, _, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    assert!(
        queue.control().is_playing(),
        "the loaded first item is playing"
    );
    assert!(
        queue.active_current_index().is_some(),
        "the playing item owns an active slot"
    );
    apply(&mut queue, &mut rig, QueueCommand::RemoveAll).expect("remove all");
    crate::mock::finish(&mut queue, &mut rig);
    assert!(
        !queue.control().is_playing(),
        "clearing the queue stops playback"
    );
    assert!(
        queue.active_current_index().is_none(),
        "clearing the queue releases the active slot"
    );
    assert!(
        queue.control().current_abr_handle().is_none(),
        "clearing releases ABR ownership"
    );
    assert!(
        (queue.control().rate() - 0.0).abs() < f32::EPSILON,
        "clearing publishes a stopped rate"
    );
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Append {
            position: kithara_play::Position::ZERO,
            id: first,
            source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
        },
    )
    .expect("fresh item");
    apply(&mut queue, &mut rig, QueueCommand::Play { at: When::Next }).expect("fresh playback");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert!(
        queue.control().is_playing(),
        "the fresh load restarts playback"
    );
    assert!(
        queue.active_current_index().is_some(),
        "the fresh load owns a new active slot"
    );
    apply(&mut queue, &mut rig, QueueCommand::RemoveAll).expect("final clear");
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio, timeout(Long))]
async fn an_inserted_resource_adopts_the_session_wake_mode(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, mut rig, dir) = empty_queue(&worker_owner.0);
    let source = fixture_uri(dir.path(), "inserted.wav");
    crate::mock::seed_fixture(
        queue.config.store.as_ref().expect("fixture store"),
        &source,
        kithara_test_fixtures::assets::fixed_constant_wav_cd_half_4096().bytes(),
    );
    let id = TrackId::allocate();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Append {
            position: kithara_play::Position::ZERO,
            id,
            source: TrackSource::Uri(source),
        },
    )
    .expect("insert resource through its owner");
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id,
            transition: Transition::None,
        },
    )
    .expect("admit inserted resource");
    rig.opens.drain();
    let mut due = rig
        .opens
        .next_due((), 1)
        .expect("inserted resource load request");
    let DispatcherCommand::Load(request) = due.commands_mut().pop().expect("load command") else {
        panic!("selection must request the inserted source");
    };
    assert!(due.commands_mut().is_empty());
    mock::assert_requested_render_off_bus(
        *request,
        &queue.bus,
        &mock::output(None).get(),
        &pools(),
    )
    .await
    .expect("an admitted source keeps reader events off the audio callback bus");
    drop(due);
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn close_waits_for_an_admitted_operation(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, mut rig, fixture_directory) = empty_queue(&worker_owner.0);
    let id = TrackId::allocate();
    let postbox = queue.postbox.clone();
    let operation = postbox
        .post(QueueCommand::Append {
            id,
            position: kithara_play::Position::ZERO,
            source: TrackSource::Uri("memory://admitted".to_owned()),
        })
        .expect("admitted operation");
    let close = postbox.post(QueueCommand::Close).expect("admitted close");
    assert!(operation.seq() < close.seq());
    let mut posts = queue.mailbox.drain();
    let operation = posts.next().expect("operation precedes close");
    let close = posts.next().expect("close follows operation");
    assert!(posts.next().is_none());
    assert!(!queue.shutdown.is_cancelled());
    assert!(matches!(&operation.command, QueueCommand::Append { id: actual, .. } if *actual == id));
    let result = apply(&mut queue, &mut rig, operation.command);
    assert!(result.is_ok());
    operation
        .answer
        .answer(result.map(|_| ()).map_err(Into::into));
    assert_eq!(queue.tracks.records().len(), 1);
    assert!(
        !queue.shutdown.is_cancelled(),
        "the admitted operation completes before close"
    );
    let result = apply(&mut queue, &mut rig, close.command);
    assert!(result.is_ok());
    close.answer.answer(result.map(|_| ()).map_err(Into::into));
    assert!(queue.shutdown.is_cancelled());
    assert!(matches!(
        apply(&mut queue, &mut rig, QueueCommand::Tick),
        Err(PlayError::Closed)
    ));
    assert!(matches!(queue.ensure_open(), Err(PlayError::Closed)));
    drop((queue, rig));
    fixture_directory.finish().await;
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog]
async fn drop_does_not_wait_for_an_admitted_operation(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, _, fixture_directory) = empty_queue(&worker_owner.0);
    let observer = queue.shutdown.child();
    let postbox = queue.postbox.clone();
    let _ticket = postbox
        .post(QueueCommand::Tick)
        .expect("admitted operation");
    let operation = queue.mailbox.drain().next().expect("admitted owner post");
    hang_tick!();
    drop(queue);
    hang_reset!();
    assert!(
        postbox.is_closed(),
        "drop closes admission before the outstanding operation is released"
    );
    assert!(
        observer.is_cancelled(),
        "drop cancels the subtree while the admitted operation remains outstanding"
    );
    drop(operation);
    fixture_directory.finish().await;
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog]
async fn player_lifecycle_admits_only_one_concurrent_close(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, _, _, mut rig, fixture_directory) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    {
        let mut port = rig.ring.scope(rig.scope).expect("deck scope");
        for _ in 0..port.available() {
            hang_tick!();
            port.send(
                When::Next,
                kithara_command::Batch {
                    basis: Vec::new(),
                    commands: vec![DeckPart::Mix(DeckMixSettingsChange::Crossfader(
                        kithara_play::CrossfaderGain::MAX,
                    ))],
                },
            )
            .expect("fill deck ring");
            hang_reset!();
        }
        assert_eq!(port.available(), 0);
    }
    assert!(matches!(
        apply(&mut queue, &mut rig, QueueCommand::Close),
        Err(PlayError::Full("deck"))
    ));
    assert!(
        !queue.shutdown.is_cancelled(),
        "refused cleanup reopens admission"
    );
    assert!(queue.ensure_open().is_ok());
    crate::mock::settle(&mut queue, &mut rig, SessionFrame::new(512));
    let postbox = queue.postbox.clone();
    let _first = postbox.post(QueueCommand::Close).expect("first closer");
    let _concurrent = postbox
        .post(QueueCommand::Close)
        .expect("overlapping closer");
    let mut closes = queue.mailbox.drain();
    let first = closes.next().expect("first close");
    assert!(apply(&mut queue, &mut rig, first.command).is_ok());
    let concurrent = closes.next().expect("concurrent close");
    assert!(matches!(
        apply(&mut queue, &mut rig, concurrent.command),
        Err(PlayError::Closed)
    ));
    assert!(closes.next().is_none());
    with_outbox(&mut queue, &mut rig, |queue, out| {
        HostedDeck::close(queue, out)
    })
    .expect("already closed cleanup is idempotent");
    assert!(queue.shutdown.is_cancelled());
    drop((queue, rig));
    fixture_directory.finish().await;
}

#[kithara::test(tokio)]
async fn prepare_config_per_track_cancel_is_child_of_player_master(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (queue, _, dir) = empty_queue(&worker_owner.0);
    let (prepared, _load) = queue
        .config
        .prep
        .as_ref()
        .expect("queue prepare")
        .prepare(
            ResourceConfig::for_src(ResourceSrc::Path(dir.path().join("entry.wav")))
                .store(
                    AssetStore::builder(pools())
                        .backend(StorageBackend::Memory)
                        .build(),
                )
                .build(),
            &mock::output(None).get(),
            Box::new(kithara_audio::AudioObserverSlot::default().relay()),
        )
        .expect("session shape");
    let observer = mock::prepared_resource_context(&prepared)
        .0
        .expect("per-track cancel")
        .child();
    assert!(!observer.is_cancelled());
    drop(queue);
    assert!(
        observer.is_cancelled(),
        "dropping the owner cancels the per-track child via its master"
    );
    dir.finish().await;
}

#[kithara::test]
fn prepare_config_preserves_caller_supplied_master(
    #[by_ref] worker_owner: &WorkerOwner,
    cancel_token: CancelToken,
) {
    let prep = ResourcePrep::builder()
        .worker(PlayWorker::new(
            PlayWorkerConfig::builder(pools())
                .worker(worker_owner.0.clone())
                .build(),
        ))
        .build();
    let queue: Queue<TestPools> = Queue::new(
        QueueConfig::builder()
            .prep(prep)
            .cancel(cancel_token.clone())
            .build(),
    );
    let (prepared, _load) = queue
        .config
        .prep
        .as_ref()
        .expect("queue prepare")
        .prepare(
            ResourceConfig::for_src(ResourceSrc::Path(std::path::PathBuf::from("song.mp3")))
                .store(
                    AssetStore::builder(pools())
                        .backend(StorageBackend::Memory)
                        .build(),
                )
                .build(),
            &mock::output(None).get(),
            Box::new(kithara_audio::AudioObserverSlot::default().relay()),
        )
        .expect("session shape");
    let observer = mock::prepared_resource_context(&prepared)
        .0
        .expect("per-track cancel")
        .child();
    assert!(!observer.is_cancelled());
    cancel_token.cancel();
    assert!(observer.is_cancelled());
}

#[kithara::test(tokio)]
async fn prebound_session_rejects_a_player_built_for_another_sample_rate(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (queue, _, dir) = empty_queue(&worker_owner.0);
    let output =
        kithara_play::SessionOutputView::new(NonZeroU32::new(48_000).expect("session rate"));
    let (prepared, _load) = queue
        .config
        .prep
        .as_ref()
        .expect("queue prepare")
        .prepare(
            ResourceConfig::for_src(ResourceSrc::Path(dir.path().join("entry.wav")))
                .store(
                    AssetStore::builder(pools())
                        .backend(StorageBackend::Memory)
                        .build(),
                )
                .host_sample_rate(mock::SAMPLE_RATE)
                .build(),
            &output.get(),
            Box::new(kithara_audio::AudioObserverSlot::default().relay()),
        )
        .expect("the session owns the sole output rate");
    assert_eq!(mock::SAMPLE_RATE.get(), 44_100);
    assert_eq!(
        mock::prepared_resource_context(&prepared)
            .1
            .map(NonZeroU32::get),
        Some(48_000)
    );
    drop(queue);
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn a_late_timed_next_is_refused_without_a_future_target(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, first, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let late = apply(
        &mut queue,
        &mut rig,
        QueueCommand::Next {
            transition: Transition::None,
            at: When::At(SessionFrame::new(0)),
        },
    );
    assert!(matches!(late, Err(PlayError::Late)), "{late:?}");
    assert!(
        queue.target.is_none(),
        "a refused timed Next queues no future target"
    );
    assert_eq!(queue.current, Some(first));
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Next {
            transition: Transition::None,
            at: When::Next,
        },
    )
    .expect("the untimed Next contract is unchanged");
    answer_load(&mut queue, &mut rig, FixtureSource::Synthetic).await;
    crate::mock::finish(&mut queue, &mut rig);
    assert_eq!(queue.current, Some(second));
    assert_eq!(queue.control().current_index(), Some(1));
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn suspended_output_keeps_the_last_measured_rate(#[by_ref] worker_owner: &WorkerOwner) {
    let (mut queue, mut rig, dir) = empty_queue(&worker_owner.0);
    for (measured, expected) in [
        (Some(48_000), 48_000),
        (None, 48_000),
        (Some(44_100), 44_100),
    ] {
        let mut output = mock::output(None).get();
        output.sample_rate = kithara_play::SessionSampleRate::new(measured, 44_100);
        let pass = DeckPass {
            mix: queue.deck.mix,
            suspended: measured.is_none(),
            now: SessionFrame::new(0),
            delivery: FrameCount::new(128),
            deck_delivery: FrameCount::new(128),
            output: &output,
            deck: &queue.deck.mixer.clone(),
            tempo_revision: None,
            planned_tempo: &mock::planned_tempo(),
        };
        let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.dispatcher);
        HostedDeck::drain(&mut queue, pass, &mut out);
        assert_eq!(queue.deck.mixer.sample_rate, expected);
    }
    drop(queue);
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn suspended_output_prepares_new_loads_at_the_last_measured_rate(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, mut rig, dir) = empty_queue(&worker_owner.0);
    let mut live_output = mock::output(None).get();
    live_output.sample_rate = kithara_play::SessionSampleRate::new(Some(48_000), 44_100);
    drain_live_output(&mut queue, &mut rig, &live_output);
    assert_eq!(queue.deck.mixer.sample_rate, 48_000);

    let id = TrackId::allocate();
    let _append = queue
        .control()
        .post(QueueCommand::Append {
            id,
            source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
            position: kithara_play::Position::ZERO,
        })
        .expect("post append");
    let _select = queue
        .control()
        .post(QueueCommand::Select {
            id,
            transition: Transition::None,
        })
        .expect("post select");

    let mut suspended_output = mock::output(None).get();
    suspended_output.sample_rate = kithara_play::SessionSampleRate::new(None, 44_100);
    {
        let deck = queue.deck.mixer.clone();
        let pass = DeckPass {
            mix: queue.deck.mix,
            suspended: true,
            now: SessionFrame::new(0),
            delivery: FrameCount::new(128),
            deck_delivery: FrameCount::new(128),
            output: &suspended_output,
            deck: &deck,
            tempo_revision: None,
            planned_tempo: &mock::planned_tempo(),
        };
        let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.dispatcher);
        HostedDeck::drain(&mut queue, pass, &mut out);
    }

    let expected_48k = kithara_render::TrackConfig::default()
        .declick_frames(NonZeroU32::new(48_000).expect("48 kHz"));
    let expected_44k = kithara_render::TrackConfig::default()
        .declick_frames(NonZeroU32::new(44_100).expect("44.1 kHz"));
    assert_ne!(expected_48k, expected_44k);
    let active = queue
        .active
        .iter()
        .find(|active| active.item == id)
        .expect("loading track");
    assert_eq!(
        active.track.snapshot().as_ref().declick,
        expected_48k,
        "a load prepared while suspended must keep the last measured rate"
    );
    drop((queue, rig));
    dir.finish().await;
}

fn drain_live_output(
    queue: &mut Queue<TestPools>,
    rig: &mut mock::DeckRig<TestPools>,
    output: &OutputSnapshot,
) {
    let deck = queue.deck.mixer.clone();
    let pass = DeckPass {
        mix: queue.deck.mix,
        suspended: false,
        now: SessionFrame::new(0),
        delivery: FrameCount::new(128),
        deck_delivery: FrameCount::new(128),
        output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
    let mut out = Outbox::new(&mut scope, &mut rig.dispatcher).in_pass(pass);
    HostedDeck::drain(queue, pass, &mut out);
}

pub(super) fn tick_live_output(
    queue: &mut Queue<TestPools>,
    rig: &mut mock::DeckRig<TestPools>,
    output: &OutputSnapshot,
) {
    let deck = queue.deck.mixer.clone();
    let pass = DeckPass {
        mix: queue.deck.mix,
        suspended: false,
        now: SessionFrame::new(0),
        delivery: FrameCount::new(128),
        deck_delivery: FrameCount::new(128),
        output,
        deck: &deck,
        tempo_revision: None,
        planned_tempo: &mock::planned_tempo(),
    };
    let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
    let mut out = Outbox::new(&mut scope, &mut rig.dispatcher).in_pass(pass);
    HostedDeck::tick(queue, pass, &mut out);
}

#[kithara::test(tokio)]
#[case::pending_open(false, false)]
#[case::attaching(true, true)]
#[case::background_seek(true, false)]
#[kithara::hang_watchdog]
async fn a_full_loading_lane_blocks_the_host_rate_only_after_open(
    #[by_ref] worker_owner: &WorkerOwner,
    #[case] opened: bool,
    #[case] attaching: bool,
) {
    let (mut queue, first, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let seq = crate::mock::load_seq(&queue, second);
    if opened {
        let (loaded, _packets) =
            crate::mock::synthetic_request(&queue, &mut rig, seq, crate::mock::fixture_chunk());
        crate::mock::answer_open(&mut queue, &mut rig, seq, loaded);
    }
    let filled = with_outbox(&mut queue, &mut rig, |queue, out| {
        if attaching {
            let output = *out.pass().expect("pass").output;
            queue
                .load_track(second, Role::Preloaded, Some(&output), out)
                .expect("seat the opened track");
        }
        let track = queue.tracks_mut().nth(1).expect("later track");
        assert_eq!(track.snapshot().item, second);
        if opened && !attaching {
            track
                .apply(TrackCommand::Seek { to: Duration::ZERO }, out)
                .expect("start a background seek");
        }
        let mut pitch = track.projected().controls().pitch();
        let room = track.snapshot().lane_room;
        for _ in 0..room {
            hang_tick!();
            pitch = pitch.step(PitchStep::ToggleKeylock);
            let change = WarpControlsChange::Pitch(pitch).into();
            track
                .apply(TrackCommand::Configure(change, When::Next), out)
                .expect("fill the later lane");
            hang_reset!();
        }
        let snapshot = track.snapshot();
        assert_eq!(snapshot.status, PlayingStatus::Loading);
        assert_eq!(track.attached(), attaching);
        assert_eq!(track.source_request(), (!opened).then_some(seq));
        assert_eq!(snapshot.lane_room, 0);
        assert!(out.deck_available() >= 2);
        let change = WarpControlsChange::Pitch(pitch.step(PitchStep::ToggleKeylock)).into();
        assert!(matches!(
            track.apply(TrackCommand::Configure(change, When::Next), out),
            Err(PlayError::Full("lane"))
        ));
        if !opened {
            let speed = TrackSettingsChange::Speed(1.25);
            assert_eq!(
                track
                    .apply(TrackCommand::Configure(speed, When::Next), out)
                    .expect("defer speed until open"),
                None
            );
        }
        room
    });

    let before = queue.current_track().expect("current track").snapshot();
    assert_eq!(before.item, first);
    assert!(before.attached);
    assert!(before.lane_room > 0);
    assert_eq!(queue.deck.mixer.sample_rate, 44_100);
    let mut output = mock::output(None).get();
    output.sample_rate = kithara_play::SessionSampleRate::new(Some(48_000), 44_100);
    drain_live_output(&mut queue, &mut rig, &output);
    let after = queue.current_track().expect("current track").snapshot();
    if opened {
        assert_eq!(after.lane_room, before.lane_room);
        assert_eq!(queue.deck.mixer.sample_rate, 44_100);
    } else {
        assert_eq!(after.lane_room, before.lane_room - 1);
        assert_eq!(queue.deck.mixer.sample_rate, 48_000);
        let mut events = queue.subscribe::<QueueEvent>();
        let mut lane = crate::mock::requested_load(&mut rig, seq).inbox;
        let (loaded, _packets) = crate::mock::synthetic_loaded(
            seq,
            &fixture_uri(dir.path(), "entry.wav"),
            crate::mock::fixture_chunk(),
        );
        assert_eq!(loaded.opened.pcm.spec().sample_rate.get(), 44_100);
        crate::mock::answer_open(&mut queue, &mut rig, seq, loaded);
        let pending = queue.tracks_mut().nth(1).expect("opened track").snapshot();
        assert_eq!(pending.item, second);
        assert_eq!(pending.status, PlayingStatus::Loading);
        assert_eq!(pending.lane_room, 0);
        assert_eq!(
            queue.track(second).expect("pending record").status,
            TrackStatus::Loading
        );
        let opened_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|envelope| envelope.event)
            .collect();
        assert_eq!(
            opened_events
                .iter()
                .filter(
                    |event| matches!(event, QueueEvent::NextTrackReady { id, .. } if *id == second)
                )
                .count(),
            0
        );

        lane.drain();
        for _ in 0..filled {
            hang_tick!();
            let due = lane
                .next_due(LaneFrame::default(), 1)
                .expect("queued pitch");
            assert!(matches!(due.commands(), [LaneCommand::Warp(_)]));
            due.apply(LaneApplied {
                source_basis: None,
                engine_latency: FrameCount::new(0),
                ready: None,
            });
            hang_reset!();
        }
        let segment = SegmentId::FIRST.next();
        let due = lane
            .next_due(LaneFrame::default(), 1)
            .expect("reserved batch");
        assert!(matches!(due.commands(), [
            LaneCommand::Segment { id, from, .. },
            LaneCommand::SetHostRate { id: rate_id, rate },
        ] if *id == segment && *from == Duration::ZERO && *rate_id == segment && rate.get() == 48_000));
        due.apply(LaneApplied {
            source_basis: None,
            engine_latency: FrameCount::new(0),
            ready: Some(segment),
        });
        assert_eq!(
            queue
                .tracks_active()
                .nth(1)
                .expect("prepared track")
                .snapshot()
                .lane_room,
            0
        );
        tick_live_output(&mut queue, &mut rig, &output);
        let ready = queue
            .tracks_active()
            .nth(1)
            .expect("prepared track")
            .snapshot();
        assert_eq!(ready.item, second);
        assert_eq!(ready.status, PlayingStatus::Loaded);
        assert_eq!(ready.speed, 1.25);
        assert!(!ready.pending_lane);
        assert_eq!(ready.lane_room, filled + 1);
        assert_eq!(
            queue.track(second).expect("ready record").status,
            TrackStatus::Loaded
        );
        let ready_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|envelope| envelope.event)
            .collect();
        assert_eq!(
            ready_events
                .iter()
                .filter(
                    |event| matches!(event, QueueEvent::NextTrackReady { id, .. } if *id == second)
                )
                .count(),
            1
        );
    }
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn a_refused_background_rate_rebuild_never_announces_readiness(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, _, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let seq = crate::mock::load_seq(&queue, second);
    let mut events = queue.subscribe::<QueueEvent>();
    let mut output = mock::output(None).get();
    output.sample_rate = kithara_play::SessionSampleRate::new(Some(48_000), 44_100);
    drain_live_output(&mut queue, &mut rig, &output);
    drop(crate::mock::requested_load(&mut rig, seq).inbox);
    let (loaded, _packets) = crate::mock::synthetic_loaded(
        seq,
        &fixture_uri(dir.path(), "entry.wav"),
        crate::mock::fixture_chunk(),
    );
    crate::mock::answer_open(&mut queue, &mut rig, seq, loaded);
    assert!(matches!(
        queue.track(second).expect("background record").status,
        TrackStatus::Failed(_)
    ));
    let announced: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .map(|envelope| envelope.event)
        .collect();
    assert!(announced.iter().any(|event| matches!(
        event, QueueEvent::TrackLoadFailed { id, .. } if *id == second
    )));
    assert!(!announced.iter().any(|event| matches!(
        event, QueueEvent::NextTrackReady { id, .. } if *id == second
    )));
    drop((queue, rig));
    dir.finish().await;
}

#[kithara::test(tokio)]
#[kithara::hang_watchdog]
async fn a_background_rate_rebuild_refused_by_the_lane_fails_and_retires(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, _, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let seq = crate::mock::load_seq(&queue, second);
    let mut events = queue.subscribe::<QueueEvent>();
    let mut output = mock::output(None).get();
    output.sample_rate = kithara_play::SessionSampleRate::new(Some(48_000), 44_100);
    drain_live_output(&mut queue, &mut rig, &output);
    let mut lane = crate::mock::requested_load(&mut rig, seq).inbox;
    let (loaded, _packets) = crate::mock::synthetic_loaded(
        seq,
        &fixture_uri(dir.path(), "entry.wav"),
        crate::mock::fixture_chunk(),
    );
    crate::mock::answer_open(&mut queue, &mut rig, seq, loaded);
    assert_eq!(
        queue.track(second).expect("pending record").status,
        TrackStatus::Loading
    );
    let pending_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .map(|envelope| envelope.event)
        .collect();
    assert!(!pending_events.iter().any(|event| matches!(
        event,
        QueueEvent::NextTrackReady { id, .. } | QueueEvent::TrackLoadFailed { id, .. }
            if *id == second
    )));
    lane.drain();
    let due = lane
        .next_due(LaneFrame::default(), 1)
        .expect("deferred rate rebuild");
    assert!(matches!(
        due.commands(),
        [LaneCommand::Segment { .. }, LaneCommand::SetHostRate { .. },]
    ));
    due.refuse(TrackFailureKind::Render);
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.1), When::Next),
    )
    .expect("configure current track before tick");
    tick_live_output(&mut queue, &mut rig, &output);
    rig.opens.drain();
    while let Some(due) = rig.opens.next_due((), 1) {
        hang_tick!();
        match due.commands() {
            [DispatcherCommand::Release(_)] => due.apply(Dispatched::Released),
            [DispatcherCommand::SetPriority(_, _)] => due.apply(Dispatched::Prioritized),
            _ => panic!("retirement or priority"),
        }
        hang_reset!();
    }
    let receipts: Vec<_> = rig.dispatcher.receipts().collect();
    for receipt in receipts {
        with_outbox(&mut queue, &mut rig, |queue, out| {
            Player::settle(queue, TrackReceipt::Loaded(receipt), out)
        });
    }
    tick_live_output(&mut queue, &mut rig, &output);
    assert!(
        queue
            .active
            .parked_iter()
            .all(|parked| parked.item != second)
    );
    assert!(matches!(
        queue.track(second).expect("failed record").status,
        TrackStatus::Failed(_)
    ));
    let announced: Vec<_> = pending_events
        .into_iter()
        .chain(std::iter::from_fn(|| events.try_recv().ok()).map(|envelope| envelope.event))
        .collect();
    assert_eq!(
        announced
            .iter()
            .filter(
                |event| matches!(event, QueueEvent::TrackLoadFailed { id, .. } if *id == second)
            )
            .count(),
        1
    );
    assert_eq!(
        announced
            .iter()
            .filter(|event| matches!(event, QueueEvent::NextTrackReady { id, .. } if *id == second))
            .count(),
        0
    );
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.25), When::Next),
    )
    .expect("configure current track");
    drop((queue, rig, lane));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn an_incoming_rate_rebuild_refused_by_the_lane_does_not_block_current_configuration(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, first, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let seq = crate::mock::load_seq(&queue, second);
    let mut events = queue.subscribe::<QueueEvent>();
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::Select {
            id: second,
            transition: Transition::None,
        },
    )
    .expect("select incoming track");
    assert_eq!(queue.current, Some(first));
    assert!(
        queue
            .active
            .iter()
            .any(|active| active.item == second && active.role == Role::Incoming)
    );
    let mut output = mock::output(None).get();
    output.sample_rate = kithara_play::SessionSampleRate::new(Some(48_000), 44_100);
    drain_live_output(&mut queue, &mut rig, &output);
    let mut lane = crate::mock::requested_load(&mut rig, seq).inbox;
    let (loaded, _packets) = crate::mock::synthetic_loaded(
        seq,
        &fixture_uri(dir.path(), "entry.wav"),
        crate::mock::fixture_chunk(),
    );
    crate::mock::answer_open(&mut queue, &mut rig, seq, loaded);
    assert_eq!(
        queue.track(second).expect("incoming record").status,
        TrackStatus::Loading
    );
    let pending_events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .map(|envelope| envelope.event)
        .collect();
    assert!(!pending_events.iter().any(|event| matches!(
        event,
        QueueEvent::NextTrackReady { id, .. } | QueueEvent::TrackLoadFailed { id, .. }
            if *id == second
    )));
    lane.drain();
    let due = lane
        .next_due(LaneFrame::default(), 1)
        .expect("deferred incoming rate rebuild");
    assert!(matches!(
        due.commands(),
        [LaneCommand::Segment { .. }, LaneCommand::SetHostRate { .. },]
    ));
    due.refuse(TrackFailureKind::Render);
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.25), When::Next),
    )
    .expect("configure current track before tick");
    assert_eq!(queue.config.track.speed(), 1.25);
    tick_live_output(&mut queue, &mut rig, &output);
    assert!(matches!(
        queue.track(second).expect("failed incoming record").status,
        TrackStatus::Failed(_)
    ));
    let announced: Vec<_> = pending_events
        .into_iter()
        .chain(std::iter::from_fn(|| events.try_recv().ok()).map(|envelope| envelope.event))
        .collect();
    assert_eq!(
        announced
            .iter()
            .filter(
                |event| matches!(event, QueueEvent::TrackLoadFailed { id, .. } if *id == second)
            )
            .count(),
        1
    );
    assert_eq!(
        announced
            .iter()
            .filter(|event| matches!(event, QueueEvent::NextTrackReady { id, .. } if *id == second))
            .count(),
        0
    );
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.5), When::Next),
    )
    .expect("configure current track after tick");
    assert_eq!(queue.config.track.speed(), 1.5);
    drop((queue, rig, lane));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn an_armed_automatic_handover_refused_by_the_lane_withdraws_on_speed_change(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, first, second, mut rig, dir) =
        crate::mock::selected(&worker_owner.0, FixtureSource::Synthetic).await;
    let seq = crate::mock::load_seq(&queue, second);
    let mut lane = crate::mock::requested_load(&mut rig, seq).inbox;
    let (loaded, _packets) = crate::mock::synthetic_loaded(
        seq,
        &fixture_uri(dir.path(), "entry.wav"),
        crate::mock::fixture_chunk(),
    );
    crate::mock::answer_open(&mut queue, &mut rig, seq, loaded);
    apply(&mut queue, &mut rig, QueueCommand::Play { at: When::Next }).expect("play first");
    crate::mock::settle(&mut queue, &mut rig, SessionFrame::new(0));
    let current = queue.active_current_index().expect("current slot");
    let slot = queue.active.get(current).expect("current slot").slot;
    queue.deck.mixer.slots[usize::from(slot.get())].mark = Some(SlotMark {
        session: SessionFrame::new(0),
        lane: LaneFrame::default(),
        position: Duration::ZERO,
    });
    let output_44 = mock::output(None).get();
    tick_live_output(&mut queue, &mut rig, &output_44);
    crate::mock::settle(&mut queue, &mut rig, SessionFrame::new(128));
    tick_live_output(&mut queue, &mut rig, &output_44);
    assert_eq!(queue.current, Some(first));
    assert!(
        queue
            .target
            .is_some_and(|target| target.auto && target.to == second)
    );
    assert!(
        queue
            .pending_handover
            .is_some_and(|pending| pending.item == second)
    );
    assert!(
        queue
            .active
            .iter()
            .any(|active| active.item == second && active.role == Role::Incoming)
    );
    let mut output_48 = output_44;
    output_48.sample_rate = kithara_play::SessionSampleRate::new(Some(48_000), 44_100);
    drain_live_output(&mut queue, &mut rig, &output_48);
    lane.drain();
    let due = lane
        .next_due(LaneFrame::default(), 1)
        .expect("armed incoming host-rate change");
    assert!(matches!(due.commands(), [LaneCommand::SetHostRate { .. }]));
    due.refuse(TrackFailureKind::Render);
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.25), When::Next),
    )
    .expect("configure current track withdraws refused automatic handover");
    assert_eq!(queue.config.track.speed(), 1.25);
    assert!(queue.target.is_none());
    assert!(
        queue
            .active
            .iter()
            .all(|active| active.item != second || active.role == Role::Leaving)
    );
    assert_eq!(
        queue.track(second).expect("auto record").status,
        TrackStatus::Consumed
    );
    apply(
        &mut queue,
        &mut rig,
        QueueCommand::ConfigureTrack(TrackSettingsChange::Speed(1.5), When::Next),
    )
    .expect("configure current track after withdrawal");
    assert_eq!(queue.config.track.speed(), 1.5);
    drop((queue, rig, lane));
    dir.finish().await;
}

#[kithara::test(tokio)]
async fn host_rate_change_during_loading_forwards_set_host_rate_to_loading_track(
    #[by_ref] worker_owner: &WorkerOwner,
) {
    let (mut queue, mut rig, dir) = empty_queue(&worker_owner.0);
    let mut output_44 = mock::output(None).get();
    output_44.sample_rate = kithara_play::SessionSampleRate::new(Some(44_100), 44_100);
    let id = TrackId::allocate();
    let _append = queue
        .control()
        .post(QueueCommand::Append {
            id,
            source: TrackSource::Uri(fixture_uri(dir.path(), "entry.wav")),
            position: kithara_play::Position::ZERO,
        })
        .expect("post append");
    let _select = queue
        .control()
        .post(QueueCommand::Select {
            id,
            transition: Transition::None,
        })
        .expect("post select");
    drain_live_output(&mut queue, &mut rig, &output_44);

    let seq = crate::mock::selected_load_seq(&queue);
    let request = crate::mock::requested_load(&mut rig, seq);
    let mut lane_inbox = request.inbox;

    let mut output_48 = mock::output(None).get();
    output_48.sample_rate = kithara_play::SessionSampleRate::new(Some(48_000), 44_100);
    drain_live_output(&mut queue, &mut rig, &output_48);
    assert_eq!(queue.deck.mixer.sample_rate, 48_000);
    let loading = queue
        .active
        .iter()
        .find(|active| active.item == id)
        .expect("loading track");
    assert!(
        loading.track.snapshot().as_ref().pending_lane,
        "queue must forward SetHostRate to the loading track"
    );

    let (loaded, _packets) = crate::mock::synthetic_loaded(
        seq,
        &fixture_uri(dir.path(), "entry.wav"),
        crate::mock::fixture_chunk(),
    );
    rig.opens
        .resume(seq, (), ())
        .expect("owner load command")
        .apply(Dispatched::Loaded(loaded));
    let receipt = rig.dispatcher.receipts().next().expect("load receipt");
    {
        let deck = queue.deck.mixer.clone();
        let pass = DeckPass {
            mix: queue.deck.mix,
            suspended: false,
            now: SessionFrame::new(0),
            delivery: FrameCount::new(128),
            deck_delivery: FrameCount::new(128),
            output: &output_48,
            deck: &deck,
            tempo_revision: None,
            planned_tempo: &mock::planned_tempo(),
        };
        let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.dispatcher).in_pass(pass);
        HostedDeck::settle(&mut queue, TrackReceipt::Loaded(receipt), pass, &mut out);
    }

    lane_inbox.drain();
    let due = lane_inbox
        .next_due(LaneFrame::default(), 1)
        .expect("rate rebuild batch");
    let expected_segment = SegmentId::FIRST.next();
    assert!(
        matches!(
            due.commands(),
            [
                LaneCommand::Segment { id: seg_id, from, .. },
                LaneCommand::SetHostRate { id: rate_id, rate },
            ] if *seg_id == expected_segment
                && *rate_id == expected_segment
                && *from == Duration::ZERO
                && rate.get() == 48_000
        ),
        "unexpected rate rebuild batch: {:?}",
        due.commands()
    );
    drop(due);

    rig.ring.publish().expect("publish attach batch");
    rig.inbox.drain();
    let mut scope = rig.inbox.scope(rig.scope).expect("deck scope");
    let mut due = scope
        .next_due(SessionFrame::new(0), 1)
        .expect("attach batch");
    let attached = due.commands_mut().drain(..).find_map(|part| match part {
        DeckPart::Attach { segment, .. } => Some(segment),
        _ => None,
    });
    assert_eq!(attached, Some(expected_segment));
    drop(due);
    drop((queue, rig));
    dir.finish().await;
}
