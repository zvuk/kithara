use std::convert::Infallible;

use ::kithara::{
    platform::{
        CancelScope,
        sync::Arc,
        time,
        tokio::{
            sync::{mpsc, watch},
            task,
        },
    },
    queue::Transition,
};
use kithara_test_utils::{TestBudget, off_thread::OffThread};

use super::contracts::MockMediaAdapter;
use crate::{
    analysis::fixtures::tone_mp3,
    engine::{Command, DeckCmd, Envelope},
    gui::{rig::Rig, wake::UiWake},
    media_session::bridge::{
        MediaRemoteEvent, MediaSessionBridge, PlaybackStatus, deck_cmd, project_state,
    },
};

#[::kithara::test(native, tokio)]
async fn laba_595_play_and_pause_commands_are_idempotent_unlike_toggle(tone_mp3: String) {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig");
    rig.call(move |rig| {
        rig.queues[0].append(tone_mp3.as_str()).expect("tone");
        let deck = rig.deck("a");
        for (seq, cmd, playing) in [
            (1, DeckCmd::Pause, false),
            (2, DeckCmd::Pause, false),
            (3, DeckCmd::Play, true),
            (4, DeckCmd::Play, true),
            (5, DeckCmd::TogglePlay, false),
            (6, DeckCmd::TogglePlay, true),
        ] {
            rig.engine.apply(Envelope {
                command: Command::Deck { deck, cmd },
                seq,
            });
            rig.until(
                "deck A settles into the commanded playback state",
                Rig::DEADLINE,
                |_| {},
                |rig| rig.queues[0].is_playing() == playing,
            );
            assert_eq!(rig.queues[0].is_playing(), playing);
        }
    })
    .await;
    rig.close().await;
}

#[::kithara::test(native, tokio)]
async fn absolute_seek_is_rejected_if_the_track_changes_after_dispatch(tone_mp3: String) {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig");
    rig.call(move |rig| {
        rig.queues[0].append(tone_mp3.as_str()).expect("first tone");
        rig.queues[0]
            .append(tone_mp3.as_str())
            .expect("second tone");
        rig.until(
            "first track is current",
            Rig::DEADLINE,
            |_| {},
            |rig| {
                rig.queues[0].current_index() == Some(0)
                    && rig.queues[0]
                        .duration_seconds()
                        .is_some_and(|duration| duration > 1.5)
                    && rig.queues[0].position_seconds().is_some()
            },
        );
        rig.engine.publish();
        let snapshot = rig.snapshots.load_full();
        let deck = &snapshot.decks[0];
        let state = project_state(&snapshot, Some(deck.id), None).expect("state");
        let cmd = deck_cmd(
            deck,
            &MediaRemoteEvent::Seek {
                anchor: state.track_key,
                seconds: 1.0,
            },
        )
        .expect("seek queued");
        rig.queues[0].next(Transition::None).expect("next");
        rig.until(
            "second track is current",
            Rig::DEADLINE,
            |_| {},
            |rig| {
                rig.queues[0].current_index() == Some(1)
                    && rig.queues[0].position_seconds().is_some()
            },
        );
        let before = rig.queues[0].position_seconds().expect("position");
        rig.engine.apply(Envelope {
            command: Command::Deck { deck: deck.id, cmd },
            seq: 0,
        });
        assert_eq!(rig.queues[0].position_seconds(), Some(before));
    })
    .await;
    rig.close().await;
}

#[::kithara::test(native, tokio)]
async fn relative_seeks_accumulate_without_a_new_bridge_snapshot(tone_mp3: String) {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig");
    rig.call(move |rig| {
        rig.queues[0].append(tone_mp3.as_str()).expect("tone");
        rig.until(
            "track is current",
            Rig::DEADLINE,
            |_| {},
            |rig| {
                rig.queues[0].current_index() == Some(0)
                    && rig.queues[0]
                        .duration_seconds()
                        .is_some_and(|duration| duration > 1.5)
                    && rig.queues[0].position_seconds().is_some()
            },
        );
        rig.queues[0].pause();
        rig.engine.publish();
        let snapshot = rig.snapshots.load_full();
        let deck = &snapshot.decks[0];
        let before = rig.queues[0].position_seconds().expect("position");
        for _ in 0..2 {
            let cmd = deck_cmd(
                deck,
                &MediaRemoteEvent::Seek {
                    anchor: None,
                    seconds: 0.25,
                },
            )
            .expect("relative seek");
            rig.engine.apply(Envelope {
                command: Command::Deck { deck: deck.id, cmd },
                seq: 0,
            });
        }
        let after = rig.queues[0].position_seconds().expect("position");
        assert!(
            (after - before - 0.5).abs() < 0.001,
            "both relative seeks apply: {before} -> {after}"
        );
    })
    .await;
    rig.close().await;
}

#[::kithara::test(native, tokio)]
async fn paused_small_seek_publishes_accepted_position_with_its_sequence(tone_mp3: String) {
    let scope = CancelScope::new(None);
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig");
    let snapshot = rig
        .call(move |rig| {
            rig.queues[0].append(tone_mp3.as_str()).expect("tone");
            rig.until(
                "paused track is ready",
                Rig::DEADLINE,
                |_| {},
                |rig| {
                    rig.queues[0].current_index() == Some(0)
                        && rig.queues[0]
                            .duration_seconds()
                            .is_some_and(|duration| duration > 1.0)
                        && rig.queues[0].position_seconds().is_some()
                },
            );
            rig.snapshots.load_full()
        })
        .await;
    let initial = project_state(&snapshot, None, None).expect("state");
    assert_eq!(initial.status, PlaybackStatus::Paused);
    let (snap_tx, snap_rx) = watch::channel(snapshot);
    rig.call(move |rig| rig.engine.set_snapshot_tx(snap_tx))
        .await;
    let (remote_tx, remote_rx) = mpsc::unbounded_channel();
    let (commands, mut command_rx) = mpsc::unbounded_channel();
    let adapter = MockMediaAdapter::default();
    let published = Arc::clone(&adapter.0);
    let mut bridge = MediaSessionBridge::builder()
        .adapter(adapter)
        .snapshots(snap_rx)
        .remote_rx(remote_rx)
        .commands(commands)
        .ui_wake(UiWake::new())
        .cancel(scope.token().child())
        .build();
    let handle = task::spawn(async move { bridge.run().await });
    let budget = TestBudget::Quick.timeout(false);
    time::timeout(budget, async {
        while published.lock().is_empty() {
            task::yield_now().await;
        }
    })
    .await
    .expect("initial publication");
    remote_tx
        .send(MediaRemoteEvent::Seek {
            anchor: initial.track_key,
            seconds: 0.25,
        })
        .expect("seek command");
    let envelope = time::timeout(budget, command_rx.recv())
        .await
        .expect("dispatch")
        .expect("engine command");
    rig.call(move |rig| {
        rig.engine.apply(envelope);
        // Match the command loop: publish before its next continuous refresh.
        rig.engine.publish();
    })
    .await;
    time::timeout(budget, async {
        while published.lock().len() < 2 {
            task::yield_now().await;
        }
    })
    .await
    .expect("seek publication");
    let accepted = published.lock().last().expect("publication").clone();
    scope.cancel();
    handle.await.expect("bridge shutdown");
    rig.close().await;
    assert_eq!(accepted.status, PlaybackStatus::Paused);
    assert_eq!(accepted.seek_seq, initial.seek_seq.wrapping_add(1));
    assert!(
        (accepted.position_secs - 0.25).abs() < 0.001,
        "{accepted:?}"
    );
}

#[::kithara::test(native, tokio)]
async fn stop_resets_position_and_publishes_stopped_until_play(tone_mp3: String) {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::playback()))
        .await
        .expect("rig");
    rig.call(move |rig| {
        rig.queues[0].append(tone_mp3.as_str()).expect("tone");
        rig.until(
            "track is ready",
            Rig::DEADLINE,
            |_| {},
            |rig| {
                !rig.snapshots.load().decks[0].tracks.is_empty()
                    && rig.queues[0]
                        .duration_seconds()
                        .is_some_and(|duration| duration > 1.0)
            },
        );
        let deck = rig.deck("a");
        for cmd in [DeckCmd::SeekBy(0.5), DeckCmd::Play] {
            rig.engine.apply(Envelope {
                command: Command::Deck { deck, cmd },
                seq: 0,
            });
        }
        rig.until(
            "track plays before Stop",
            Rig::DEADLINE,
            |_| {},
            |rig| rig.queues[0].is_playing(),
        );
        for cmd in [DeckCmd::Stop, DeckCmd::Pause] {
            rig.engine.apply(Envelope {
                command: Command::Deck { deck, cmd },
                seq: 0,
            });
        }
        rig.engine.publish();
        let state = project_state(&rig.snapshots.load(), Some(deck), None).expect("state");
        assert_eq!(state.status, PlaybackStatus::Stopped);
        assert!(state.position_secs.abs() < 0.001);
        assert!(state.track_key.is_some(), "Stop retains the loaded track");
        rig.engine.apply(Envelope {
            command: Command::Deck {
                deck,
                cmd: DeckCmd::Play,
            },
            seq: 0,
        });
        rig.engine.publish();
        assert!(
            !rig.snapshots.load().deck(deck).expect("deck").media.stopped,
            "Play clears Stop before the pause receipt arrives"
        );
        rig.until(
            "play resumes stopped track",
            Rig::DEADLINE,
            |_| {},
            |rig| {
                project_state(&rig.snapshots.load(), Some(deck), None)
                    .is_some_and(|state| state.status == PlaybackStatus::Playing)
            },
        );
    })
    .await;
    rig.close().await;
}

#[::kithara::test(native, tokio)]
async fn seek_bounds_ignore_absolute_overflow_but_advance_relative_overflow(tone_mp3: String) {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::offline()))
        .await
        .expect("rig");
    rig.call(move |rig| {
        rig.queues[0].append(tone_mp3.as_str()).expect("first tone");
        rig.queues[0]
            .append(tone_mp3.as_str())
            .expect("second tone");
        rig.until(
            "first track is ready",
            Rig::DEADLINE,
            |_| {},
            |rig| {
                rig.queues[0].current_index() == Some(0)
                    && rig.queues[0]
                        .duration_seconds()
                        .is_some_and(|duration| duration > 1.0)
            },
        );
        let snapshot = rig.snapshots.load_full();
        let deck = &snapshot.decks[0];
        let before = deck.position;
        let seek_seq = deck.media.seek_seq;
        let duration = rig.queues[0].duration_seconds().expect("duration");
        for seconds in [-1.0, duration + 1.0, f64::NAN] {
            rig.engine.apply(Envelope {
                command: Command::Deck {
                    deck: deck.id,
                    cmd: DeckCmd::SeekPosition {
                        queue_rev: deck.media.queue_rev,
                        track_index: 0,
                        seconds,
                    },
                },
                seq: 0,
            });
            rig.engine.publish();
            let state = project_state(&rig.snapshots.load(), Some(deck.id), None).expect("state");
            assert_eq!(state.seek_seq, seek_seq);
            assert!((state.position_secs - before).abs() < 0.001);
        }
        rig.engine.apply(Envelope {
            command: Command::Deck {
                deck: deck.id,
                cmd: DeckCmd::SeekBy(-1.0),
            },
            seq: 0,
        });
        assert_eq!(rig.queues[0].position_seconds(), Some(0.0));
        rig.engine.apply(Envelope {
            command: Command::Deck {
                deck: deck.id,
                cmd: DeckCmd::SeekBy(duration + 1.0),
            },
            seq: 0,
        });
        rig.until(
            "relative seek advances",
            Rig::DEADLINE,
            |_| {},
            |rig| rig.queues[0].current_index() == Some(1),
        );
    })
    .await;
    rig.close().await;
}
