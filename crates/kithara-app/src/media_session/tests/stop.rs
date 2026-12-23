use std::convert::Infallible;

use kithara_test_utils::off_thread::OffThread;

use crate::{
    analysis::fixtures::tone_mp3,
    engine::{Command, DeckCmd, Envelope},
    gui::rig::Rig,
    media_session::bridge::{PlaybackStatus, project_state},
};

#[::kithara::test(native, tokio)]
async fn removing_another_queued_track_preserves_stop_intent(tone_mp3: String) {
    let rig = OffThread::spawn("engine", || Ok::<_, Infallible>(Rig::playback()))
        .await
        .expect("rig");
    rig.call(move |rig| {
        let current = rig.queues[0].append(tone_mp3.as_str()).expect("first tone");
        let other = rig.queues[0]
            .append(tone_mp3.as_str())
            .expect("second tone");
        rig.until(
            "current track is ready",
            Rig::DEADLINE,
            |_| {},
            |rig| {
                rig.queues[0].current_index() == Some(0)
                    && rig.snapshots.load().decks[0].tracks.len() == 2
                    && rig.queues[0]
                        .duration_seconds()
                        .is_some_and(|duration| duration > 1.0)
            },
        );
        let deck = rig.deck("a");
        rig.engine.apply(Envelope {
            command: Command::Deck {
                deck,
                cmd: DeckCmd::Stop,
            },
            seq: 0,
        });
        rig.engine.publish();
        let stopped = project_state(&rig.snapshots.load(), Some(deck), None).expect("state");
        assert_eq!(stopped.status, PlaybackStatus::Stopped);
        rig.engine.apply(Envelope {
            command: Command::Deck {
                deck,
                cmd: DeckCmd::RemoveTrack(other),
            },
            seq: 0,
        });
        rig.engine.tick();
        rig.engine.publish();
        assert_eq!(rig.queues[0].tracks().len(), 1);
        assert_eq!(rig.queues[0].current().expect("current track").id, current);
        let after = project_state(&rig.snapshots.load(), Some(deck), None).expect("state");
        assert_ne!(
            after.track_key, stopped.track_key,
            "the queue revision changes"
        );
        assert_eq!(after.status, PlaybackStatus::Stopped);
        assert!(after.position_secs.abs() < 0.001);
    })
    .await;
    rig.close().await;
}
