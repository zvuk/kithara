use ::kithara::{
    host::DeckId,
    platform::{thread, time::Duration, tokio::sync::mpsc},
};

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
    assert_eq!(player.position(), 2_000_000);
    let changes = player.replace(state(PlaybackStatus::Stopped, 2.0), None);
    assert!(
        !changes.4,
        "stopped playback has no expected position advance"
    );
}

#[kithara::test]
fn stale_deck_a_path_dispatches_deck_a_anchor_after_deck_b_publish() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut player = MprisPlayer::new(tx);
    let deck_tag_a = 0xa;
    let deck_tag_b = 0xb;
    assert_ne!(deck_tag_a, deck_tag_b);
    let mut deck_a = state(PlaybackStatus::Paused, 1.0);
    deck_a.track_key = Some((deck_tag_a, 1, 0));
    player.replace(deck_a, None);
    let deck_a_path = format_track_id(deck_tag_a, 1, 0);
    let mut deck_b = state(PlaybackStatus::Paused, 1.0);
    deck_b.track_key = Some((deck_tag_b, 1, 0));
    player.replace(deck_b, None);
    player
        .set_position(
            ObjectPath::try_from(deck_a_path.as_str()).expect("path"),
            2_000_000,
        )
        .expect("position");
    assert_eq!(
        rx.try_recv().expect("seek"),
        MediaRemoteEvent::Seek {
            anchor: Some((deck_tag_a, 1, 0)),
            seconds: 2.0
        }
    );
    assert!(rx.try_recv().is_err());
}

#[kithara::test]
fn unpublished_and_unparseable_paths_dispatch_nothing_and_stale_queue_keeps_parsed_anchor() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut player = MprisPlayer::new(tx);
    player
        .set_position(
            ObjectPath::try_from(format_track_id(0xb, 1, 0).as_str()).expect("path"),
            2_000_000,
        )
        .expect("unpublished");
    assert!(rx.try_recv().is_err());

    let deck_tag = 0xb;
    let mut published = state(PlaybackStatus::Paused, 1.0);
    published.track_key = Some((deck_tag, 1, 0));
    player.replace(published, None);

    player
        .set_position(
            ObjectPath::try_from("/org/mpris/MediaPlayer2/TrackList/NoTrack").expect("unparseable"),
            2_000_000,
        )
        .expect("unparseable ignored");
    assert!(rx.try_recv().is_err());

    player
        .set_position(
            ObjectPath::try_from(format_track_id(deck_tag, 2, 0).as_str()).expect("stale path"),
            2_000_000,
        )
        .expect("stale path");
    assert_eq!(
        rx.try_recv().expect("stale seek"),
        MediaRemoteEvent::Seek {
            anchor: Some((deck_tag, 2, 0)),
            seconds: 2.0
        }
    );
}

#[kithara::test]
fn deck_only_change_emits_metadata_change() {
    let (tx, _) = mpsc::unbounded_channel();
    let mut player = MprisPlayer::new(tx);
    let mut deck_a = state(PlaybackStatus::Paused, 1.0);
    deck_a.track_key = Some((0xa, 1, 0));
    player.replace(deck_a.clone(), None);
    let mut deck_b = deck_a;
    deck_b.track_key = Some((0xb, 1, 0));
    let changes = player.replace(deck_b, None);
    assert!(changes.1, "deck-only change updates the public track id");
}

#[kithara::test]
fn playing_position_stays_published_after_elapsed_playing_time() {
    let (tx, _) = mpsc::unbounded_channel();
    let mut player = MprisPlayer::new(tx);
    player.replace(state(PlaybackStatus::Playing, 2.0), None);
    assert_eq!(player.position(), 2_000_000);
    thread::sleep(Duration::from_millis(60));
    assert_eq!(player.position(), 2_000_000);
    player.replace(state(PlaybackStatus::Playing, 2.0), None);
    assert_eq!(player.position(), 2_000_000);
}

#[kithara::test(timeout(Long))]
fn late_publish_without_seek_or_track_change_keeps_seeked_flag_clear() {
    let (tx, _) = mpsc::unbounded_channel();
    let mut player = MprisPlayer::new(tx);
    player.replace(state(PlaybackStatus::Playing, 2.0), None);
    thread::sleep(Duration::from_millis(1_600));
    let changes = player.replace(state(PlaybackStatus::Playing, 4.0), None);
    assert!(!changes.4);
    let mut sought = state(PlaybackStatus::Playing, 4.0);
    sought.seek_seq = 1;
    let changes = player.replace(sought, None);
    assert!(changes.4);
}

#[kithara::test]
fn rate_above_maximum_clamps_into_advertised_range() {
    let (tx, _) = mpsc::unbounded_channel();
    let mut player = MprisPlayer::new(tx);
    let mut fast = state(PlaybackStatus::Playing, 2.0);
    fast.rate = 2.0;
    player.replace(fast, None);
    assert_eq!(player.rate(), player.maximum_rate());
    assert!(player.rate() >= player.minimum_rate());
    assert!(player.rate() <= player.maximum_rate());
}
