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

    crate::mock::offline();
    let configured_fast = AudioPlayer::new(FfiPlayerConfig {
        playing_rate: 1.5,
        ..FfiPlayerConfig::for_test()
    })
    .expect("create player with finite initial rate");
    assert!((configured_fast.playing_rate() - 1.5).abs() < f32::EPSILON);
    assert!((configured_fast.snapshot().playing_rate - 1.5).abs() < f32::EPSILON);
    drop(configured_fast);

    crate::mock::offline();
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
fn playing_rate_reflects_accepted_speed_while_playing_before_rt_settles() {
    crate::mock::offline();
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("create player");
    let path = assets::output_meter_wav_left()
        .path()
        .expect("local stereo WAV");
    let item = test_item(path.to_str().expect("fixture path"));
    player.append(Arc::clone(&item)).expect("append");
    player
        .select(&item, FfiTransition::Cut)
        .expect("select and play");

    let scope = kithara_platform::CancelScope::new(None);
    let cancel = scope.token();
    let mut cursor = 0;
    wait_for_publication(|| {
        crate::mock::render(cursor..cursor + 512, &cancel).expect("offline render");
        cursor += 512;
        (player.rate() - 1.0).abs() < f32::EPSILON
    });
    assert!((player.rate() - 1.0).abs() < f32::EPSILON);
    assert!((player.playing_rate() - 1.0).abs() < f32::EPSILON);

    player.set_playing_rate(1.5).expect("accept 1.5x");
    assert!((player.playing_rate() - 1.5).abs() < f32::EPSILON);
    assert!((player.snapshot().playing_rate - 1.5).abs() < f32::EPSILON);
    assert!((player.rate() - 1.0).abs() < f32::EPSILON);

    player.set_playing_rate(0.75).expect("accept 0.75x");
    assert!((player.playing_rate() - 0.75).abs() < f32::EPSILON);
    assert!((player.snapshot().playing_rate - 0.75).abs() < f32::EPSILON);
    assert!((player.rate() - 1.0).abs() < f32::EPSILON);

    assert!(player.set_playing_rate(f32::NAN).is_err());
    assert!((player.playing_rate() - 0.75).abs() < f32::EPSILON);
    assert!((player.snapshot().playing_rate - 0.75).abs() < f32::EPSILON);

    wait_for_publication(|| {
        crate::mock::render(cursor..cursor + 512, &cancel).expect("offline render");
        cursor += 512;
        (player.rate() - 0.75).abs() < f32::EPSILON
    });
    assert!((player.rate() - 0.75).abs() < f32::EPSILON);
    assert!((player.playing_rate() - 0.75).abs() < f32::EPSILON);
    assert!((player.snapshot().playing_rate - 0.75).abs() < f32::EPSILON);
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
                .select(&item, FfiTransition::Cut)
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
        .select(&item, FfiTransition::Cut)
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
        .select(&item, FfiTransition::Cut)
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
            .select(&item, FfiTransition::Cut)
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

mod item_load_and_early_seek_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::{
        Router,
        extract::State,
        http::{HeaderMap, StatusCode, header},
        response::{IntoResponse, Response},
        routing::get,
    };
    use bytes::Bytes;
    use kithara_platform::{
        CancelScope,
        sync::{Arc, Mutex, mpsc},
        time::{Duration, Instant},
        tokio::sync::oneshot,
    };
    use kithara_test_fixtures::assets;
    use kithara_test_utils::{TestHttpServer, TestTempDir, kithara};

    use crate::{
        asset::{FfiAssetLayoutRegistry, FfiAssetStore},
        config::FfiPlayerConfig,
        item::AudioPlayerItem,
        observer::{ItemLoadCallback, PlayerObserver, SeekCallback},
        player::AudioPlayer,
        types::{
            FfiItemConfig, FfiItemLoadResult, FfiItemStatus, FfiPlayerEvent, FfiTrackStatus,
            FfiTransition,
        },
    };

    #[derive(Default)]
    struct LoadResultCell {
        done: Mutex<Option<FfiItemLoadResult>>,
    }

    struct SignalLoadCallback {
        cell: Arc<LoadResultCell>,
        tx: mpsc::Sender<FfiItemLoadResult>,
    }

    impl ItemLoadCallback for SignalLoadCallback {
        fn on_complete(&self, result: FfiItemLoadResult) {
            *self.cell.done.lock() = Some(result);
            let _ = self.tx.send(result);
        }
    }

    fn load_pair() -> (Arc<SignalLoadCallback>, mpsc::Receiver<FfiItemLoadResult>) {
        let (tx, rx) = mpsc::channel();
        let cb = Arc::new(SignalLoadCallback {
            tx,
            cell: Arc::new(LoadResultCell::default()),
        });
        (cb, rx)
    }

    fn isolated_player() -> (TestTempDir, Arc<AudioPlayer>) {
        let dir = TestTempDir::new();
        let mut config = FfiPlayerConfig::for_test();
        config.store = FfiAssetStore::new(
            Some(dir.path().to_string_lossy().into_owned()),
            FfiAssetLayoutRegistry::new(),
        );
        let player = AudioPlayer::new(config).expect("create FFI player");
        (dir, player)
    }

    #[kithara::flash(io)]
    fn recv_within<T>(
        rx: &mpsc::Receiver<T>,
        timeout: Duration,
    ) -> Result<T, mpsc::RecvTimeoutError> {
        rx.recv_timeout(Instant::now() + timeout)
    }

    struct CaptureSeekCallback {
        tx: mpsc::Sender<bool>,
    }

    impl SeekCallback for CaptureSeekCallback {
        fn on_complete(&self, finished: bool) {
            let _ = self.tx.send(finished);
        }
    }

    struct CollectPlayerEvents {
        events: Mutex<Vec<FfiPlayerEvent>>,
        loaded_tx: Option<mpsc::Sender<()>>,
    }

    impl PlayerObserver for CollectPlayerEvents {
        fn on_event(&self, event: FfiPlayerEvent) {
            let is_loaded = matches!(
                event,
                FfiPlayerEvent::TrackStatusChanged {
                    status: FfiTrackStatus::Loaded,
                    ..
                }
            );
            self.events.lock().push(event);
            if is_loaded && let Some(tx) = &self.loaded_tx {
                let _ = tx.send(());
            }
        }
    }

    struct MasterGate {
        seen: mpsc::Sender<()>,
        release: oneshot::Receiver<()>,
    }

    #[derive(Clone)]
    struct FixtureState {
        encrypted: bool,
        live: bool,
        expected_token: Option<String>,
        gate: Arc<Mutex<Option<MasterGate>>>,
        key_requests: Arc<AtomicUsize>,
        master_requests: Arc<AtomicUsize>,
        media_requests: Arc<AtomicUsize>,
        segment_requests: Arc<AtomicUsize>,
        unauthorized_requests: Arc<AtomicUsize>,
        wav_bytes: Bytes,
        wav_requests: Arc<AtomicUsize>,
    }

    impl FixtureState {
        fn authorize(&self, headers: &HeaderMap) -> Result<(), StatusCode> {
            let authorized = self.expected_token.as_ref().is_none_or(|token| {
                headers
                    .get("x-auth-token")
                    .and_then(|value| value.to_str().ok())
                    .is_some_and(|got| got == token)
            });
            if authorized {
                Ok(())
            } else {
                self.unauthorized_requests.fetch_add(1, Ordering::SeqCst);
                Err(StatusCode::UNAUTHORIZED)
            }
        }
    }

    fn bytes_response(content_type: &'static str, body: impl Into<Bytes>) -> Response {
        ([(header::CONTENT_TYPE, content_type)], body.into()).into_response()
    }

    async fn handle_master(State(state): State<FixtureState>, headers: HeaderMap) -> Response {
        if let Err(status) = state.authorize(&headers) {
            return status.into_response();
        }
        let gate = state.gate.lock().take();
        if let Some(gate) = gate {
            let _ = gate.seen.send(());
            let _ = gate.release.await;
        }
        state.master_requests.fetch_add(1, Ordering::SeqCst);
        bytes_response(
            "application/vnd.apple.mpegurl",
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nmedia.m3u8\n",
        )
    }

    async fn handle_media(State(state): State<FixtureState>, headers: HeaderMap) -> Response {
        if let Err(status) = state.authorize(&headers) {
            return status.into_response();
        }
        state.media_requests.fetch_add(1, Ordering::SeqCst);
        let mut body = (if state.encrypted {
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-KEY:METHOD=AES-128,URI=\"/key.bin\",IV=0x00000000000000000000000000000000\n#EXTINF:2.0,\nseg0.ts\n#EXTINF:1.5,\nseg1.ts\n"
        } else {
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.ts\n#EXTINF:1.5,\nseg1.ts\n"
        }).to_owned();
        if !state.live {
            body.push_str("#EXT-X-ENDLIST\n");
        }
        bytes_response("application/vnd.apple.mpegurl", body)
    }

    async fn handle_key(State(state): State<FixtureState>, headers: HeaderMap) -> Response {
        if let Err(status) = state.authorize(&headers) {
            return status.into_response();
        }
        state.key_requests.fetch_add(1, Ordering::SeqCst);
        bytes_response("application/octet-stream", vec![0x22_u8; 16])
    }

    async fn handle_segment(State(state): State<FixtureState>, headers: HeaderMap) -> Response {
        const ENCRYPTED_ZERO_SEGMENT: [u8; 32] = [
            0x35, 0xa6, 0x11, 0xc6, 0x75, 0xab, 0x60, 0x4a, 0xc3, 0x28, 0xdc, 0x75, 0x15, 0x21,
            0x82, 0xc0, 0x52, 0x9b, 0x83, 0x0e, 0xc1, 0x8f, 0x0d, 0x0b, 0xfc, 0x0f, 0x5a, 0x68,
            0x72, 0xff, 0x05, 0x1e,
        ];
        if let Err(status) = state.authorize(&headers) {
            return status.into_response();
        }
        state.segment_requests.fetch_add(1, Ordering::SeqCst);
        if state.encrypted {
            bytes_response("video/mp2t", ENCRYPTED_ZERO_SEGMENT.to_vec())
        } else {
            bytes_response("video/mp2t", vec![0_u8; 188])
        }
    }

    async fn handle_wav(State(state): State<FixtureState>, headers: HeaderMap) -> Response {
        if let Err(status) = state.authorize(&headers) {
            return status.into_response();
        }
        state.wav_requests.fetch_add(1, Ordering::SeqCst);
        bytes_response("audio/wav", state.wav_bytes.clone())
    }

    struct HlsHttpFixture {
        server: TestHttpServer,
        master_requests: Arc<AtomicUsize>,
        media_requests: Arc<AtomicUsize>,
        key_requests: Arc<AtomicUsize>,
        segment_requests: Arc<AtomicUsize>,
        wav_requests: Arc<AtomicUsize>,
        unauthorized_requests: Arc<AtomicUsize>,
    }

    impl HlsHttpFixture {
        fn start(
            encrypted: bool,
            required_token: Option<&str>,
            gate_master: Option<(mpsc::Sender<()>, oneshot::Receiver<()>)>,
            live: bool,
        ) -> Self {
            let master_requests = Arc::new(AtomicUsize::new(0));
            let media_requests = Arc::new(AtomicUsize::new(0));
            let key_requests = Arc::new(AtomicUsize::new(0));
            let segment_requests = Arc::new(AtomicUsize::new(0));
            let wav_requests = Arc::new(AtomicUsize::new(0));
            let unauthorized_requests = Arc::new(AtomicUsize::new(0));
            let wav_bytes = Bytes::from(assets::sine_wav_a440_100_frames().bytes().to_vec());

            let state = FixtureState {
                encrypted,
                live,
                expected_token: required_token.map(str::to_owned),
                gate: Arc::new(Mutex::new(
                    gate_master.map(|(seen, release)| MasterGate { seen, release }),
                )),
                key_requests: Arc::clone(&key_requests),
                master_requests: Arc::clone(&master_requests),
                media_requests: Arc::clone(&media_requests),
                segment_requests: Arc::clone(&segment_requests),
                unauthorized_requests: Arc::clone(&unauthorized_requests),
                wav_bytes,
                wav_requests: Arc::clone(&wav_requests),
            };

            let app = Router::new()
                .route("/master.m3u8", get(handle_master))
                .route("/media.m3u8", get(handle_media))
                .route("/key.bin", get(handle_key))
                .route("/seg0.ts", get(handle_segment))
                .route("/seg1.ts", get(handle_segment))
                .route("/track.wav", get(handle_wav))
                .with_state(state);
            let server = crate::FFI_RUNTIME.block_on(TestHttpServer::new(app));

            Self {
                server,
                master_requests,
                media_requests,
                key_requests,
                segment_requests,
                wav_requests,
                unauthorized_requests,
            }
        }

        fn url(&self, path: &str) -> String {
            self.server.url(path).to_string()
        }
    }

    #[kithara::test]
    #[case::cleartext(false, false)]
    #[case::aes128(true, false)]
    #[case::live_cleartext(false, true)]
    #[case::live_aes128(true, true)]
    fn detached_hls_item_load_resolves_duration_and_protection(
        #[case] encrypted: bool,
        #[case] live: bool,
    ) {
        let server = HlsHttpFixture::start(encrypted, None, None, live);
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(&server.url("/master.m3u8")));
        let (cb, rx) = load_pair();

        item.load(cb);

        let result =
            recv_within(&rx, Duration::from_secs(5)).expect("detached HLS item.load() completes");
        assert!(result.is_playable);
        assert_eq!(result.has_protected_content, encrypted);
        assert_eq!(item.is_live_stream(), live);
        assert_eq!(item.is_playable(0.0, Vec::new()), live);
        assert_eq!(item.state().status, FfiItemStatus::Unknown);
        if live {
            assert!(item.state().duration_seconds.is_none());
        } else {
            assert!((item.duration_sec() - 3.5).abs() < 0.01);
        }
        assert_eq!(server.key_requests.load(Ordering::SeqCst), 0);
        assert_eq!(server.segment_requests.load(Ordering::SeqCst), 0);
    }

    #[kithara::test]
    fn detached_wav_item_load_populates_duration_before_insert() {
        let path = assets::sine_wav_a440_100_frames()
            .path()
            .expect("local WAV fixture");
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(
            path.to_str().expect("UTF-8 fixture path"),
        ));
        let (cb, rx) = load_pair();

        item.load(cb);

        let result =
            recv_within(&rx, Duration::from_secs(5)).expect("detached WAV item.load() completes");
        assert!(result.is_playable);
        assert!(!result.has_protected_content);
        assert!(item.duration_sec() > 0.0);
    }

    #[kithara::test]
    fn player_load_item_propagates_live_hls_metadata() {
        crate::mock::offline();
        let server = HlsHttpFixture::start(false, None, None, true);
        let (_cache_dir, player) = isolated_player();
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(&server.url("/master.m3u8")));
        let (callback, received) = load_pair();
        player.load_item(Arc::clone(&item), callback);
        let result =
            recv_within(&received, Duration::from_secs(5)).expect("live metadata resolves");
        assert!(result.is_playable);
        assert!(item.is_live_stream());
        assert!(item.state().duration_seconds.is_none());
        assert_eq!(item.state().status, FfiItemStatus::Unknown);
        assert_eq!(server.segment_requests.load(Ordering::SeqCst), 0);
    }

    #[kithara::test]
    fn player_load_item_uses_auth_header_and_shares_playlist_cache_with_insert() {
        crate::mock::offline();
        let server = HlsHttpFixture::start(true, Some("secret-token"), None, false);
        let (_cache_dir, player) = isolated_player();
        player.setup_network("secret-token".to_owned());

        let item = AudioPlayerItem::new(FfiItemConfig::for_test(&server.url("/master.m3u8")));
        let (cb, rx) = load_pair();
        player.load_item(Arc::clone(&item), cb);

        let result = recv_within(&rx, Duration::from_secs(5))
            .expect("authenticated player.load_item() resolves");
        assert!(result.is_playable);
        assert!(result.has_protected_content);
        assert!((item.duration_sec() - 3.5).abs() < 0.01);
        assert_eq!(server.master_requests.load(Ordering::SeqCst), 1);
        assert_eq!(server.media_requests.load(Ordering::SeqCst), 1);
        assert_eq!(server.key_requests.load(Ordering::SeqCst), 0);

        player
            .insert(Arc::clone(&item), None)
            .expect("insert item after player.load_item()");
        let scope = CancelScope::new(None);
        let mut cursor = 0;
        super::wait_for_publication(|| {
            crate::mock::render(cursor..cursor + 512, &scope.token()).expect("offline pull");
            cursor += 512;
            server.key_requests.load(Ordering::SeqCst) > 0
        });
        assert_eq!(
            server.key_requests.load(Ordering::SeqCst),
            1,
            "insert must open the probed source and reach key acquisition"
        );
        assert_eq!(
            server.master_requests.load(Ordering::SeqCst),
            1,
            "insert must reuse master playlist cached by player.load_item()"
        );
        assert_eq!(
            server.media_requests.load(Ordering::SeqCst),
            1,
            "insert must reuse media playlist cached by player.load_item()"
        );
    }

    #[kithara::test]
    fn player_load_item_on_appended_non_active_item_resolves_without_hanging() {
        crate::mock::offline();
        let path = assets::sine_wav_a440_100_frames()
            .path()
            .expect("local WAV fixture");
        let server = HlsHttpFixture::start(false, None, None, false);
        let (_cache_dir, player) = isolated_player();

        let first = AudioPlayerItem::new(FfiItemConfig::for_test(
            path.to_str().expect("UTF-8 fixture path"),
        ));
        let second = AudioPlayerItem::new(FfiItemConfig::for_test(&server.url("/master.m3u8")));
        player.insert(first, None).expect("insert first item");
        player
            .append(Arc::clone(&second))
            .expect("append second item");

        let (cb, rx) = load_pair();
        player.load_item(Arc::clone(&second), cb);

        let result = recv_within(&rx, Duration::from_secs(5))
            .expect("queued non-active item resolves player.load_item()");
        assert!(result.is_playable);
        assert!((second.duration_sec() - 3.5).abs() < 0.01);
    }

    #[kithara::test]
    fn failed_unauthenticated_item_load_does_not_poison_subsequent_player_insert() {
        crate::mock::offline();
        let server = HlsHttpFixture::start(false, Some("secret-token"), None, false);
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(&server.url("/track.wav")));

        let (cb, rx) = load_pair();
        item.load(cb);
        let first =
            recv_within(&rx, Duration::from_secs(5)).expect("unauthenticated probe settles");
        assert!(!first.is_playable);
        assert_ne!(item.state().status, FfiItemStatus::Failed);

        let (_cache_dir, player) = isolated_player();
        let (loaded_tx, loaded_rx) = mpsc::channel();
        player.set_observer(Arc::new(CollectPlayerEvents {
            events: Mutex::new(Vec::new()),
            loaded_tx: Some(loaded_tx),
        }));
        player.setup_network("secret-token".to_owned());
        let (callback, retried) = load_pair();
        player.load_item(Arc::clone(&item), callback);
        let result = recv_within(&retried, Duration::from_secs(5))
            .expect("authenticated player metadata probe retries the item");
        assert!(result.is_playable);
        assert_ne!(item.state().status, FfiItemStatus::Failed);
        player
            .insert(Arc::clone(&item), None)
            .expect("insert item after unauthenticated probe");
        super::wait_for_player_signal(&loaded_rx);

        assert_eq!(item.state().status, FfiItemStatus::ReadyToPlay);
        assert!(item.duration_sec() > 0.0);
        assert!(server.unauthorized_requests.load(Ordering::SeqCst) >= 1);
        assert!(server.wav_requests.load(Ordering::SeqCst) >= 1);
    }

    #[kithara::test]
    #[case::remove_all(false)]
    #[case::drop_player(true)]
    fn inserted_item_load_unblocks_on_remove_or_player_drop(#[case] drop_player: bool) {
        crate::mock::offline();
        let (seen_tx, seen_rx) = mpsc::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let server = HlsHttpFixture::start(false, None, Some((seen_tx, release_rx)), false);
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(&server.url("/master.m3u8")));
        let (_cache_dir, player) = isolated_player();
        player
            .insert(Arc::clone(&item), None)
            .expect("insert gated");

        recv_within(&seen_rx, Duration::from_secs(5))
            .expect("initial queue load opens /master.m3u8");

        let (cb, rx) = load_pair();
        item.load(cb);
        assert!(
            recv_within(&rx, Duration::from_millis(40)).is_err(),
            "inserted initial item waits for queue load rather than resolving prematurely"
        );

        if drop_player {
            drop(player);
        } else {
            player.remove_all_items();
        }
        let result = recv_within(&rx, Duration::from_secs(3))
            .expect("waiting item.load() unblocks when removed or dropped");
        assert!(!result.is_playable);
        let _ = release_tx.send(());
    }

    #[kithara::test]
    fn early_seek_while_loading_preserves_target_position_until_loaded() {
        crate::mock::offline();
        let path = assets::sine_wav_a440_100_frames()
            .path()
            .expect("local WAV fixture");
        let (_cache_dir, player) = isolated_player();
        let (loaded_tx, loaded_rx) = mpsc::channel();
        player.set_observer(Arc::new(CollectPlayerEvents {
            events: Mutex::new(Vec::new()),
            loaded_tx: Some(loaded_tx),
        }));
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(
            path.to_str().expect("UTF-8 fixture path"),
        ));
        player.insert(item, None).expect("insert local WAV");

        let (seek_tx, seek_rx) = mpsc::channel();
        let target_seconds = 0.001;
        player.seek(
            target_seconds,
            None,
            Arc::new(CaptureSeekCallback { tx: seek_tx }),
        );
        assert!(
            (player.current_time() - target_seconds).abs() < 1e-6,
            "current_time must preserve held early seek position"
        );

        super::wait_for_player_signal(&loaded_rx);
        let finished = recv_within(&seek_rx, Duration::from_secs(3)).expect("early seek completes");
        assert!(finished);
        assert!((player.current_time() - target_seconds).abs() < 1.0 / 44_100.0);
    }

    #[kithara::test]
    fn selecting_another_item_unblocks_waiting_load_without_failing_cancelled_item() {
        crate::mock::offline();
        let (seen_tx, seen_rx) = mpsc::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let server = HlsHttpFixture::start(false, None, Some((seen_tx, release_rx)), false);
        let wav_path = assets::sine_wav_a440_100_frames()
            .path()
            .expect("local WAV fixture");
        let item_a = AudioPlayerItem::new(FfiItemConfig::for_test(&server.url("/master.m3u8")));
        let item_b = AudioPlayerItem::new(FfiItemConfig::for_test(
            wav_path.to_str().expect("UTF-8 fixture path"),
        ));
        let (_cache_dir, player) = isolated_player();
        let (loaded_tx, loaded_rx) = mpsc::channel();
        player.set_observer(Arc::new(CollectPlayerEvents {
            events: Mutex::new(Vec::new()),
            loaded_tx: Some(loaded_tx),
        }));
        player
            .insert(Arc::clone(&item_a), None)
            .expect("insert gated item A");
        player
            .append(Arc::clone(&item_b))
            .expect("append fallback item B");

        recv_within(&seen_rx, Duration::from_secs(5))
            .expect("initial queue load opens item A /master.m3u8");

        let (cb, rx) = load_pair();
        item_a.load(cb);
        assert!(
            recv_within(&rx, Duration::from_millis(40)).is_err(),
            "waiting item A load stays pending before selection cancels it"
        );

        player
            .select(&item_b, FfiTransition::Cut)
            .expect("select item B");
        let cancelled_result = recv_within(&rx, Duration::from_secs(3))
            .expect("cancelling item A's queued load completes waiting item.load()");
        assert!(!cancelled_result.is_playable);
        assert_eq!(item_a.state().status, FfiItemStatus::Unknown);
        assert!(item_a.state().failure.is_none());

        super::wait_for_player_signal(&loaded_rx);
        assert_eq!(item_b.state().status, FfiItemStatus::ReadyToPlay);

        let (cb2, rx2) = load_pair();
        player.load_item(Arc::clone(&item_a), cb2);
        let reloaded = recv_within(&rx2, Duration::from_secs(5))
            .expect("cancelled item A can still probe cleanly afterward");
        assert!(reloaded.is_playable);
        assert!((item_a.duration_sec() - 3.5).abs() < 0.01);

        let _ = release_tx.send(());
    }

    #[kithara::test]
    fn insert_cancels_held_player_probe_without_blocking_on_shared_store() {
        crate::mock::offline();
        let (seen_tx, seen_rx) = mpsc::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let server = HlsHttpFixture::start(false, None, Some((seen_tx, release_rx)), false);
        let (_cache_dir, player) = isolated_player();
        let item = AudioPlayerItem::new(FfiItemConfig::for_test(&server.url("/master.m3u8")));

        let (cb, rx) = load_pair();
        player.load_item(Arc::clone(&item), cb);
        recv_within(&seen_rx, Duration::from_secs(5))
            .expect("player.load_item opens gated /master.m3u8");

        player
            .insert(Arc::clone(&item), None)
            .expect("insert cancels held probe and starts queue load on shared store");

        let result = recv_within(&rx, Duration::from_secs(5))
            .expect("inserted item resolves without waiting for cancelled probe's held request");
        assert!(result.is_playable);
        assert!((item.duration_sec() - 3.5).abs() < 0.01);
        assert_eq!(server.master_requests.load(Ordering::SeqCst), 1);
        assert_eq!(server.media_requests.load(Ordering::SeqCst), 1);

        let _ = release_tx.send(());
    }
}
