use kithara::platform::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};
use kithara_test_fixtures::assets;

use crate::{
    config::FfiPlayerConfig,
    meter::FfiOutputMeter,
    observer::PlayerObserver,
    player::AudioPlayer,
    types::{FfiError, FfiPlayerEvent, FfiRepeatMode, FfiTrackStatus, FfiTransition},
};

#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(2))]
fn wait_for_publication(mut published: impl FnMut() -> bool) {
    let deadline = kithara_platform::time::WallInstant::now() + Duration::from_secs(2);
    while !published() {
        hang_tick!();
        if kithara_platform::time::WallInstant::now() >= deadline {
            return;
        }
        hang_park!(|_| kithara_platform::thread::paced_backoff(Duration::from_millis(5)));
    }
    hang_reset!();
}

#[kithara::test]
fn create_player() {
    crate::mock::offline();
    let _player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
}

#[kithara::test]
fn process_host_reuses_a_released_slot_at_capacity() {
    crate::mock::offline();
    let mut players: Vec<_> = (0..8)
        .map(|_| AudioPlayer::new(FfiPlayerConfig::for_test()).expect("admit a supported player"))
        .collect();
    assert!(matches!(
        AudioPlayer::new(FfiPlayerConfig::for_test()),
        Err(FfiError::Internal { description }) if description == "all scope slots are in use"
    ));

    drop(players.pop());
    players.push(AudioPlayer::new(FfiPlayerConfig::for_test()).expect("reuse the released slot"));
    assert_eq!(players.len(), 8);
    assert!(players.iter().all(|player| player.items().is_empty()));
}

#[kithara::test]
fn playing_rate_roundtrip() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    assert!((player.playing_rate() - 1.0).abs() < f32::EPSILON);
    assert!((player.snapshot().playing_rate - 1.0).abs() < f32::EPSILON);

    player
        .set_playing_rate(0.5)
        .expect("a finite rate is accepted");
    assert!((player.playing_rate() - 0.5).abs() < f32::EPSILON);
    assert!((player.snapshot().playing_rate - 0.5).abs() < f32::EPSILON);

    player
        .set_playing_rate(1.5)
        .expect("a finite fast rate is accepted");
    assert!((player.playing_rate() - 1.5).abs() < f32::EPSILON);
    assert!((player.snapshot().playing_rate - 1.5).abs() < f32::EPSILON);

    for clamped in [0.0_f32, -1.0] {
        player
            .set_playing_rate(clamped)
            .expect("a finite sub-floor rate clamps via the owner");
        assert!((player.playing_rate() - kithara::play::MIN_SPEED).abs() < f32::EPSILON);
        assert!((player.snapshot().playing_rate - kithara::play::MIN_SPEED).abs() < f32::EPSILON);
    }

    drop(player);

    let configured_fast = AudioPlayer::new(FfiPlayerConfig {
        playing_rate: 1.5,
        ..FfiPlayerConfig::for_test()
    })
    .expect("create player with finite initial rate");
    assert!((configured_fast.playing_rate() - 1.5).abs() < f32::EPSILON);
    assert!((configured_fast.snapshot().playing_rate - 1.5).abs() < f32::EPSILON);
    drop(configured_fast);

    let configured_clamped = AudioPlayer::new(FfiPlayerConfig {
        playing_rate: 0.0,
        ..FfiPlayerConfig::for_test()
    })
    .expect("create player with clamped initial rate");
    assert!((configured_clamped.playing_rate() - kithara::play::MIN_SPEED).abs() < f32::EPSILON);
    assert!(
        (configured_clamped.snapshot().playing_rate - kithara::play::MIN_SPEED).abs()
            < f32::EPSILON
    );
}

#[kithara::test]
fn a_non_numeric_playing_rate_is_refused() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    player
        .set_playing_rate(0.75)
        .expect("set baseline finite rate");

    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let expected = kithara::play::PlayError::InvalidParameter {
            name: "speed".to_owned(),
            value: bad,
        }
        .to_string();
        let refused = player.set_playing_rate(bad);
        assert!(
            matches!(&refused, Err(FfiError::InvalidArgument { reason }) if reason == &expected),
            "a nonfinite rate is an invalid argument, not {refused:?}"
        );
        assert!(
            (player.playing_rate() - 0.75).abs() < f32::EPSILON,
            "a refused rate leaves playing_rate unchanged, not {}",
            player.playing_rate()
        );
        assert!(
            (player.snapshot().playing_rate - 0.75).abs() < f32::EPSILON,
            "a refused rate leaves snapshot.playing_rate unchanged, not {}",
            player.snapshot().playing_rate
        );
        let init_refused = AudioPlayer::new(FfiPlayerConfig {
            playing_rate: bad,
            ..FfiPlayerConfig::for_test()
        })
        .err();
        assert!(
            matches!(
                &init_refused,
                Some(FfiError::InvalidArgument { reason }) if reason == &expected
            ),
            "nonfinite initial rate must fail with owner message, not {init_refused:?}"
        );
    }
}

#[kithara::test]
fn items_initially_empty() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    assert!(player.items().is_empty());
}

#[kithara::test]
fn remove_all_items_on_empty_queue() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    player.remove_all_items();
    assert!(player.items().is_empty());
}

#[kithara::test]
fn volume_roundtrip() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    assert!((player.volume() - 1.0).abs() < f32::EPSILON);
    player.set_volume(0.5).expect("the player takes the volume");
    let cancel = kithara::platform::CancelScope::new(None);
    crate::mock::render(0..128, &cancel.token()).expect("apply idle volume");
    wait_for_publication(|| (player.volume() - 0.5).abs() < f32::EPSILON);
    assert!((player.volume() - 0.5).abs() < f32::EPSILON);
}

#[kithara::test]
fn muted_roundtrip() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    assert!(!player.is_muted());
    player.set_muted(true).expect("the player takes the mute");
    let cancel = kithara::platform::CancelScope::new(None);
    crate::mock::render(0..128, &cancel.token()).expect("apply idle mute");
    wait_for_publication(|| player.is_muted());
    assert!(player.is_muted());
}

#[kithara::test]
fn eq_band_count_from_config() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig {
        eq_band_count: 3,
        ..FfiPlayerConfig::for_test()
    })
    .expect("create player");
    assert_eq!(player.eq_band_count(), 3);
}

#[kithara::test]
fn eq_gain_default_zero() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    assert!((player.eq_gain(0) - 0.0).abs() < f32::EPSILON);
}

#[kithara::test]
fn idle_player_eq_can_be_configured_and_reset() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    player.set_eq_gain(0, 3.0).expect("configure idle EQ");
    let cancel = kithara::platform::CancelScope::new(None);
    crate::mock::render(0..128, &cancel.token()).expect("apply idle EQ");
    wait_for_publication(|| player.eq_gain(0) == 3.0);
    assert_eq!(player.eq_gain(0), 3.0);
    player.reset_eq().expect("reset idle EQ");
    crate::mock::render(128..256, &cancel.token()).expect("apply idle EQ reset");
    wait_for_publication(|| player.eq_gain(0) == 0.0);
    assert_eq!(player.eq_gain(0), 0.0);
    assert!(matches!(
        player.set_eq_gain(99, 3.0),
        Err(FfiError::InvalidArgument { .. })
    ));
}

#[kithara::test]
fn eq_gain_out_of_range_band() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig {
        eq_band_count: 3,
        ..FfiPlayerConfig::for_test()
    })
    .expect("create player");
    assert!((player.eq_gain(99) - 0.0).abs() < f32::EPSILON);
}

#[kithara::test]
fn current_time_zero_when_no_item() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    assert!((player.current_time() - 0.0).abs() < f64::EPSILON);
}

#[kithara::test]
fn current_item_none_when_queue_empty() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    assert!(player.current_item().is_none());
}

#[kithara::test]
fn snapshot_uses_playing_rate_field_name() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    let snap = player.snapshot();
    assert!((snap.playing_rate - 1.0).abs() < f32::EPSILON);
}

#[kithara::test]
fn anchorless_insert_goes_to_the_head_and_append_to_the_tail() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    let inserted = ["https://example.test/a.mp3", "https://example.test/b.mp3"];
    for url in inserted {
        player
            .insert(test_item(url), None)
            .expect("queue accepts the item");
    }
    assert_eq!(player.item_count(), 2);
    let before = player.items();
    let refused = player.replace_item(3, test_item("https://example.test/replacement.mp3"));
    assert!(
        matches!(&refused, Err(FfiError::InvalidArgument { .. })),
        "an absent replacement index is an invalid argument: {refused:?}"
    );
    assert_eq!(player.item_count(), 2);
    assert_eq!(
        player
            .items()
            .iter()
            .map(|item| item.url())
            .collect::<Vec<_>>(),
        before.iter().map(|item| item.url()).collect::<Vec<_>>()
    );
    player
        .append(test_item("https://example.test/c.mp3"))
        .expect("queue accepts the item");

    let queued: Vec<String> = player.items().iter().map(|item| item.url()).collect();
    assert_eq!(
        queued,
        vec![
            "https://example.test/b.mp3".to_owned(),
            "https://example.test/a.mp3".to_owned(),
            "https://example.test/c.mp3".to_owned(),
        ]
    );
}

fn test_item(url: &str) -> Arc<crate::item::AudioPlayerItem> {
    crate::item::AudioPlayerItem::new(crate::types::FfiItemConfig::for_test(url))
}

struct PlayerSignal {
    matches: fn(&FfiPlayerEvent) -> bool,
    signal: mpsc::Sender<()>,
}

impl PlayerObserver for PlayerSignal {
    fn on_event(&self, event: FfiPlayerEvent) {
        if (self.matches)(&event) {
            self.signal.send(()).ok();
        }
    }
}

struct DroppingObserver {
    matches: fn(&FfiPlayerEvent) -> bool,
    player: Mutex<Option<Arc<AudioPlayer>>>,
    returned: mpsc::Sender<()>,
    released: mpsc::Sender<()>,
}

impl Drop for DroppingObserver {
    fn drop(&mut self) {
        self.released.send(()).ok();
    }
}

impl PlayerObserver for DroppingObserver {
    fn on_event(&self, event: FfiPlayerEvent) {
        if (self.matches)(&event) {
            let player = self.player.lock().take();
            if let Some(player) = player {
                drop(player);
                self.returned.send(()).ok();
            }
        }
    }
}

#[kithara::test]
#[case::mode_change(false)]
#[case::loading(true)]
fn an_observer_can_release_the_final_player(#[case] during_load: bool) {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    let (returned, received) = mpsc::channel();
    let (released, retired) = mpsc::channel();
    let observer = Arc::new(DroppingObserver {
        matches: if during_load {
            |event| {
                matches!(
                    event,
                    FfiPlayerEvent::TrackStatusChanged {
                        status: FfiTrackStatus::Loading,
                        ..
                    }
                )
            }
        } else {
            |event| matches!(event, FfiPlayerEvent::RepeatModeChanged { .. })
        },
        player: Mutex::new(None),
        returned,
        released,
    });
    player.set_observer(observer.clone());
    *observer.player.lock() = Some(player);
    let command = |player: &Arc<AudioPlayer>| {
        if during_load {
            let path = assets::sine_wav_a440_100_frames()
                .path()
                .expect("local WAV fixture");
            let item = test_item(path.to_str().expect("UTF-8 fixture path"));
            player
                .append(Arc::clone(&item))
                .expect("append callback track");
            player
                .select(&item, FfiTransition::None)
                .expect("start callback load");
        } else {
            player
                .set_repeat_mode(FfiRepeatMode::All)
                .expect("publish callback event");
        }
    };
    command(
        observer
            .player
            .lock()
            .as_ref()
            .expect("observer owns the final player"),
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    let returned = received.recv_timeout(deadline);
    drop(observer.player.lock().take());
    returned.expect("the callback returned after freeing its player");
    drop(observer);
    retired
        .recv_timeout(deadline)
        .expect("deferred teardown releases its observer");
}

/// The host calls `play()` from its own thread, which has no Tokio runtime.
/// Retrying a failed track must still start its load on the queue's own
/// runtime instead of panicking across the FFI boundary.
#[kithara::test]
fn play_retries_a_failed_track_from_a_thread_without_a_runtime() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    let (failed_tx, failed_rx) = mpsc::channel();
    player.set_observer(Arc::new(PlayerSignal {
        matches: |event| {
            matches!(
                event,
                FfiPlayerEvent::TrackStatusChanged {
                    status: FfiTrackStatus::Failed { .. },
                    ..
                }
            )
        },
        signal: failed_tx,
    }));
    // The queue takes only an absolute path, and what is absolute differs
    // between platforms: a drive-less `/missing.mp3` is not one on Windows.
    let missing = std::env::temp_dir().join("kithara-ffi-missing.mp3");
    let item = test_item(missing.to_str().expect("a UTF-8 temporary path"));
    player.append(item.clone()).expect("queue accepts the item");
    player
        .select(&item, FfiTransition::None)
        .expect("the paused queue loads the selected item");
    wait_for_player_signal(&failed_rx);

    player.play();

    assert_eq!(player.item_count(), 1);
}

#[kithara::test]
fn replacement_player_loads_after_dropping_first_player() {
    crate::mock::offline();
    let first = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create first player");
    let second = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create replacement player");
    drop(first);

    let (loaded_tx, loaded_rx) = mpsc::channel();
    second.set_observer(Arc::new(PlayerSignal {
        matches: |event| {
            matches!(
                event,
                FfiPlayerEvent::TrackStatusChanged {
                    status: FfiTrackStatus::Loaded,
                    ..
                }
            )
        },
        signal: loaded_tx,
    }));

    let path = assets::sine_wav_a440_100_frames()
        .path()
        .expect("local WAV fixture");
    let item = test_item(path.to_str().expect("UTF-8 fixture path"));
    second
        .append(Arc::clone(&item))
        .expect("replacement queue accepts the item");
    second
        .select(&item, FfiTransition::None)
        .expect("replacement queue starts loading the item");
    wait_for_player_signal(&loaded_rx);
}

#[kithara::allow_block]
#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(2))]
fn wait_for_player_signal(receiver: &mpsc::Receiver<()>) {
    let scope = kithara_platform::CancelScope::new(None);
    let mut cursor = 0;
    loop {
        hang_tick!();
        crate::mock::render(cursor..cursor + 512, &scope.token()).expect("offline pull");
        cursor += 512;
        let mut received = false;
        hang_park!(|remaining: Duration| match receiver
            .recv_timeout(Instant::now() + remaining.min(Duration::from_millis(5)))
        {
            Ok(()) => received = true,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the player observer disconnected");
            }
        });
        if received {
            hang_reset!();
            return;
        }
    }
}

#[kithara::test]
fn output_meter_isolated_between_public_players_on_one_host() {
    crate::mock::offline();
    let players = [
        assets::output_meter_wav_left(),
        assets::output_meter_wav_right(),
    ]
    .map(|asset| {
        let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("player");
        let path = asset.path().expect("local stereo WAV");
        let item = test_item(path.to_str().expect("fixture path"));
        player.append(Arc::clone(&item)).expect("append");
        player
            .select(&item, FfiTransition::None)
            .expect("select and play");
        player
    });
    let [left, _] = &players;

    let scope = kithara_platform::CancelScope::new(None);
    let cancel = scope.token();
    let mut cursor = 0;
    let mut render = |frames| {
        crate::mock::render(cursor..cursor + frames, &cancel).expect("offline render");
        cursor += frames;
    };
    wait_for_publication(|| {
        render(512);
        players.iter().all(|player| player.current_time() >= 0.1)
    });
    assert!(players.iter().all(|player| player.current_time() >= 0.1));

    let meters = players
        .each_ref()
        .map(|player| player.open_output_meter().expect("open meter"));
    let [left_meter, right_meter] = &meters;
    let watcher = left.open_output_meter().expect("second reader");
    assert!(meters.iter().all(|meter| meter.latest().is_none()));
    render(1024);
    assert!(meters.iter().all(|meter| meter.poll().is_none()));
    render(1024);
    render(128);

    let levels = |meter: &FfiOutputMeter| meter.latest().expect("complete window");
    let left_levels = levels(left_meter);
    let right_levels = levels(right_meter);
    assert!((left_levels.left - 0.5).abs() < 0.001, "{left_levels:?}");
    assert!(left_levels.right.abs() < 0.001, "{left_levels:?}");
    assert!(right_levels.left.abs() < 0.001, "{right_levels:?}");
    assert!(
        (right_levels.right - 0.25).abs() < 0.001,
        "{right_levels:?}"
    );
    assert_eq!(left_meter.poll(), Some(left_levels));
    assert_eq!(left_meter.poll(), None, "one poll per window");
    assert_eq!(
        left_meter.latest(),
        Some(left_levels),
        "latest never consumes"
    );
    assert_eq!(watcher.poll(), Some(left_levels), "cursors are per reader");

    left.set_muted(true).expect("mute only the left player");
    for _ in 0..12 {
        render(512);
    }
    let muted = left_meter.poll().expect("mute reports measured silence");
    assert_eq!([muted.left, muted.right], [0.0, 0.0]);
    let playing = right_meter.latest().expect("right player is still metered");
    assert!(playing.left.abs() < 0.001);
    assert!((playing.right - 0.25).abs() < 0.001);

    left_meter.release();
    left_meter.release();
    assert_eq!(left_meter.latest(), None, "a released reader reads nothing");
    assert_eq!(
        watcher.latest(),
        Some(muted),
        "the other reader keeps reading"
    );
    drop(watcher);
    let reopened = left.open_output_meter().expect("reopen");
    render(1024);
    assert_eq!(
        reopened.latest(),
        None,
        "the last release ended the activation"
    );
    render(1024);
    render(128);
    assert_eq!(
        reopened.poll().map(|fresh| [fresh.left, fresh.right]),
        Some([0.0; 2])
    );

    let [left, right] = players;
    drop(left);
    assert_eq!(
        reopened.latest(),
        None,
        "a closed player invalidates its readers"
    );
    reopened.release();
    drop(meters);
    drop(right);
}
