use std::convert::Infallible;

use kithara_test_utils::off_thread::OffThread;

use super::{
    super::bridge::{MediaRemoteEvent, project_state},
    Command, DeckCmd, Envelope, Rig,
};
use crate::analysis::fixtures::tone_mp3;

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
        let cmd = super::super::bridge::deck_cmd(
            deck,
            &MediaRemoteEvent::SetPosition {
                track_key: state.track_key,
                position_secs: 1.0,
            },
        )
        .expect("seek queued");
        rig.queues[0]
            .next(::kithara::queue::Transition::None)
            .expect("next");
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
            let cmd = super::super::bridge::deck_cmd(deck, &MediaRemoteEvent::SeekBy(0.25))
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
