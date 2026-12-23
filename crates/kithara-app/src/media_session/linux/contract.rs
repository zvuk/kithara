use ::kithara::{host::DeckId, platform::tokio::sync::mpsc};

use super::*;
use crate::media_session::bridge::MediaMetadata;

fn state(status: PlaybackStatus, position_secs: f64) -> ProjectedMediaState {
    ProjectedMediaState {
        deck_id: DeckId::allocate().expect("deck id"),
        metadata: MediaMetadata {
            duration_secs: Some(5.0),
            ..MediaMetadata::default()
        },
        track_key: Some((1, 1, 0)),
        status,
        position_secs,
        rate: 1.25,
        seek_seq: 0,
    }
}

#[kithara::test]
fn stop_dispatches_a_distinct_command_and_projects_stopped() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut player = MprisPlayer::new(tx);
    player.replace(state(PlaybackStatus::Paused, 2.0), None);
    player.stop().expect("stop");
    assert_eq!(
        rx.try_recv().expect("command"),
        MediaRemoteEvent::Deck(DeckCmd::Stop)
    );
    player.replace(state(PlaybackStatus::Stopped, 0.0), None);
    assert_eq!(player.playback_status(), "Stopped");
    assert_eq!(player.position(), 0);
}

#[kithara::test]
fn absolute_bounds_are_ignored_and_relative_offsets_are_forwarded() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut player = MprisPlayer::new(tx);
    player.replace(state(PlaybackStatus::Paused, 2.0), None);
    let track_id = format_track_id(1, 1, 0);
    for position in [-1, 5_000_001] {
        player
            .set_position(
                ObjectPath::try_from(track_id.as_str()).expect("path"),
                position,
            )
            .expect("ignored");
        assert!(rx.try_recv().is_err());
    }
    player
        .set_position(
            ObjectPath::try_from(track_id.as_str()).expect("path"),
            250_000,
        )
        .expect("position");
    assert_eq!(
        rx.try_recv().expect("absolute command"),
        MediaRemoteEvent::Seek {
            anchor: Some((1, 1, 0)),
            seconds: 0.25
        }
    );
    player.seek(6_000_000).expect("relative seek");
    assert_eq!(
        rx.try_recv().expect("relative command"),
        MediaRemoteEvent::Seek {
            anchor: None,
            seconds: 6.0
        }
    );
}

#[kithara::test]
fn rate_stays_valid_while_transport_does_not_advance() {
    let (tx, _) = mpsc::unbounded_channel();
    let mut player = MprisPlayer::new(tx);
    assert_eq!(player.rate(), 1.0);
    for status in [
        PlaybackStatus::Playing,
        PlaybackStatus::Paused,
        PlaybackStatus::Stopped,
    ] {
        player.replace(state(status, 2.0), None);
        assert_eq!(player.rate(), 1.25);
        assert!(player.minimum_rate() > 0.0);
        assert!(player.minimum_rate() <= player.rate());
        assert!(player.maximum_rate() >= player.rate());
    }
    player.last_updated = Instant::now() - kithara::platform::time::Duration::from_secs(2);
    assert_eq!(player.position(), 2_000_000);
    let changes = player.replace(state(PlaybackStatus::Stopped, 2.0), None);
    assert!(
        !changes.4,
        "stopped playback has no expected position advance"
    );
}
