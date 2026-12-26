use std::{future::poll_fn, io::Cursor, pin::pin, task::Poll};

use ::kithara::{
    host::DeckId,
    platform::{
        CancelScope,
        sync::{
            Arc, Mutex, Notify,
            atomic::{AtomicUsize, Ordering},
        },
        time::{self, Duration},
        tokio::{
            sync::{mpsc, watch},
            task,
        },
    },
    play::TrackSettings,
};
use image::{DynamicImage, ImageFormat, RgbaImage};
use kithara_test_utils::{TestBudget, kithara};

use crate::{
    deck::TempoPercent,
    engine::{Command, DeckCmd, DeckSnapshot, EngineSnapshot},
    gui::wake::UiWake,
    media_session::{
        bridge::{
            MediaAdapterError, MediaMetadata, MediaRemoteEvent, MediaSessionAdapter,
            MediaSessionBridge, PlaybackStatus, ProjectedMediaState, deck_cmd, project_state,
            should_publish,
        },
        linux::{format_track_id, parse_track_id},
        windows::{SmtcBackend, publish_smtc, publish_smtc_session, transcode_webp_to_png},
    },
    mix::MixStrip,
    state::UiState,
};

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Default)]
pub(super) struct MockMediaAdapter(
    pub(super) Arc<Mutex<Vec<ProjectedMediaState>>>,
    Arc<AtomicUsize>,
    pub(super) Arc<Mutex<Vec<f64>>>,
    Arc<Mutex<Option<time::Instant>>>,
    Arc<Notify>,
);

impl MediaSessionAdapter for MockMediaAdapter {
    fn publish(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
        self.0.lock().push(state.clone());
        *self.3.lock() = Some(time::Instant::now());
        self.4.notify_one();
        Ok(())
    }

    fn refresh_position(&mut self, position_secs: f64) -> Result<(), MediaAdapterError> {
        self.2.lock().push(position_secs);
        self.4.notify_one();
        Ok(())
    }

    fn shutdown(&mut self) -> Option<::kithara::platform::tokio::task::JoinHandle<()>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        None
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SmtcFail {
    None,
    Thumbnail,
    Update,
}

struct MockSmtcBackend {
    fail: SmtcFail,
    calls: Vec<&'static str>,
}

impl MockSmtcBackend {
    fn counts(&self) -> (usize, usize, usize) {
        let count = |name| self.calls.iter().filter(|&&call| call == name).count();
        (count("thumbnail"), count("clear"), count("update"))
    }

    fn with_fail(fail: SmtcFail) -> Self {
        Self {
            fail,
            calls: Vec::new(),
        }
    }
}

impl SmtcBackend for MockSmtcBackend {
    fn clear_thumbnail(&mut self) -> Result<(), MediaAdapterError> {
        self.calls.push("clear");
        Ok(())
    }

    fn set_metadata(&mut self, _: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
        self.calls.push("metadata");
        Ok(())
    }

    fn set_thumbnail_png(&mut self, png: &[u8]) -> Result<(), MediaAdapterError> {
        self.calls.push("thumbnail");
        assert!(png.starts_with(PNG_MAGIC));
        if self.fail == SmtcFail::Thumbnail {
            Err("synthetic WinRT error".to_owned())
        } else {
            Ok(())
        }
    }

    fn update(&mut self) -> Result<(), MediaAdapterError> {
        self.calls.push("update");
        if self.fail == SmtcFail::Update && self.counts().2 == 1 {
            Err("synthetic WinRT error".to_owned())
        } else {
            Ok(())
        }
    }
}

fn bare_deck(letter: &'static str) -> DeckSnapshot {
    DeckSnapshot::builder()
        .id(DeckId::allocate().expect("deck id"))
        .letter(letter)
        .strip(MixStrip::new(0, 1))
        .eq_bands(Vec::new())
        .tempo(TempoPercent::DEFAULT)
        .synced(false)
        .settings(TrackSettings::default())
        .state(&UiState::empty())
        .build()
}

fn state_at(
    deck_id: DeckId,
    status: PlaybackStatus,
    position_secs: f64,
    seek_seq: u64,
) -> ProjectedMediaState {
    ProjectedMediaState {
        deck_id,
        metadata: MediaMetadata::default(),
        track_key: Some((0xabc, 1, 0)),
        status,
        position_secs,
        rate: 1.0,
        seek_seq,
    }
}

#[kithara::test]
fn should_publish_ignores_smooth_playback_and_fires_on_diffs_or_seeks() {
    let id = DeckId::allocate().expect("deck id");
    let s = |st, pos, seq| state_at(id, st, pos, seq);
    let (p, u) = (PlaybackStatus::Playing, PlaybackStatus::Paused);
    let (init, z, s1, s3) = (
        s(p, 10.0, 0),
        Duration::ZERO,
        Duration::from_secs(1),
        Duration::from_secs(3),
    );
    assert!(should_publish(None, &init, z));
    assert!(!should_publish(Some(&init), &init, z));
    assert!(!should_publish(Some(&init), &s(p, 13.0, 0), s3));
    assert!(should_publish(Some(&init), &s(p, 15.0, 0), s1));
    assert!(should_publish(Some(&init), &s(p, 10.5, 1), s1));
    assert!(should_publish(Some(&init), &s(u, 10.0, 0), z));
    let paused = s(u, 10.0, 0);
    assert!(!should_publish(Some(&paused), &paused, s3));
    assert_eq!(paused.rate, 1.0);
    assert_eq!(paused.elapsed_rate(), 0.0);
}

#[kithara::test(native, tokio)]
async fn bridge_tracks_active_deck_across_pause_and_wakes_ui_with_zero_seq() {
    let scope = CancelScope::new(None);
    let mut snap = EngineSnapshot::unpublished();
    let (deck_a, mut deck_b) = (bare_deck("a"), bare_deck("b"));
    deck_b.playing = true;
    deck_b.speed = 1.0;
    deck_b.current_track_index = Some(0);
    let id_b = deck_b.id;
    snap.decks.extend([deck_a, deck_b]);

    let (snap_tx, snap_rx) = watch::channel(Arc::new(snap.clone()));
    let (remote_tx, remote_rx) = mpsc::unbounded_channel();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let ui_wake = UiWake::new();
    let adapter = MockMediaAdapter::default();
    let (published, shutdowns) = (Arc::clone(&adapter.0), Arc::clone(&adapter.1));
    let mut bridge = MediaSessionBridge::builder()
        .adapter(adapter)
        .snapshots(snap_rx)
        .remote_rx(remote_rx)
        .commands(cmd_tx)
        .ui_wake(ui_wake.clone())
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
    .expect("publish");

    snap.decks[1].playing = false;
    let _ = snap_tx.send(Arc::new(snap.clone()));
    let mut armed = pin!(ui_wake.notify().notified());
    assert!(poll_fn(|cx| Poll::Ready(armed.as_mut().poll(cx).is_pending())).await);

    remote_tx
        .send(MediaRemoteEvent::Deck(DeckCmd::Play))
        .expect("send");
    time::timeout(budget, armed).await.expect("enqueue wake");
    let env = time::timeout(budget, cmd_rx.recv())
        .await
        .expect("recv")
        .expect("open");
    assert_eq!(env.seq, 0);
    assert!(matches!(env.command, Command::Deck { deck, cmd: DeckCmd::Play } if deck == id_b));

    for _ in 0..4 {
        let _ = snap_tx.send(Arc::new(snap.clone()));
        task::yield_now().await;
    }
    let mut post_apply = pin!(ui_wake.notify().notified());
    assert!(poll_fn(|cx| Poll::Ready(post_apply.as_mut().poll(cx).is_pending())).await);
    snap.remote_seq = 1;
    let _ = snap_tx.send(Arc::new(snap));
    time::timeout(budget, post_apply)
        .await
        .expect("post-apply wake");
    scope.cancel();
    time::timeout(budget, handle)
        .await
        .expect("exit")
        .expect("join");
    assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
}

#[kithara::test(native, tokio)]
async fn bridge_forwards_idempotent_play_pause_and_seek_without_polling() {
    let scope = CancelScope::new(None);
    let mut snap = EngineSnapshot::unpublished();
    let mut deck = bare_deck("a");
    deck.playing = false;
    deck.speed = 1.0;
    deck.current_track_index = Some(0);
    deck.media.queue_rev = 1;
    snap.decks.push(deck);

    let (snap_tx, snap_rx) = watch::channel(Arc::new(snap.clone()));
    let (remote_tx, remote_rx) = mpsc::unbounded_channel();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let ui_wake = UiWake::new();
    let adapter = MockMediaAdapter::default();
    let (published, shutdowns) = (Arc::clone(&adapter.0), Arc::clone(&adapter.1));
    let refreshed = Arc::clone(&adapter.2);
    let mut bridge = MediaSessionBridge::builder()
        .adapter(adapter)
        .snapshots(snap_rx)
        .remote_rx(remote_rx)
        .commands(cmd_tx)
        .ui_wake(ui_wake.clone())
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
    .expect("publish");
    assert_eq!(published.lock().len(), 1);

    let before = published.lock().len();
    for _ in 0..4 {
        let _ = snap_tx.send(Arc::new(snap.clone()));
        task::yield_now().await;
    }
    let mut armed = pin!(ui_wake.notify().notified());
    assert!(poll_fn(|cx| Poll::Ready(armed.as_mut().poll(cx).is_pending())).await);
    snap.remote_seq = 1;
    let _ = snap_tx.send(Arc::new(snap.clone()));
    time::timeout(budget, armed).await.expect("snapshot wake");
    assert_eq!(published.lock().len(), before);
    assert!(refreshed.lock().is_empty());
    assert!(cmd_rx.try_recv().is_err());

    for cmd in [DeckCmd::Play, DeckCmd::Play] {
        remote_tx.send(MediaRemoteEvent::Deck(cmd)).expect("send");
        let env = time::timeout(budget, cmd_rx.recv())
            .await
            .expect("recv")
            .expect("open");
        assert!(matches!(
            env.command,
            Command::Deck {
                cmd: DeckCmd::Play,
                ..
            }
        ));
        assert!(!matches!(
            env.command,
            Command::Deck {
                cmd: DeckCmd::TogglePlay,
                ..
            }
        ));
    }
    assert!(cmd_rx.try_recv().is_err());

    for cmd in [DeckCmd::Pause, DeckCmd::Pause] {
        remote_tx.send(MediaRemoteEvent::Deck(cmd)).expect("send");
        let env = time::timeout(budget, cmd_rx.recv())
            .await
            .expect("recv")
            .expect("open");
        assert!(matches!(
            env.command,
            Command::Deck {
                cmd: DeckCmd::Pause,
                ..
            }
        ));
        assert!(!matches!(
            env.command,
            Command::Deck {
                cmd: DeckCmd::TogglePlay,
                ..
            }
        ));
    }
    assert!(cmd_rx.try_recv().is_err());

    let key = project_state(&snap, None, None).expect("state").track_key;
    assert!(key.is_some());
    remote_tx
        .send(MediaRemoteEvent::Seek {
            anchor: key,
            seconds: 12.0,
        })
        .expect("send");
    let env = time::timeout(budget, cmd_rx.recv())
        .await
        .expect("recv")
        .expect("open");
    assert!(matches!(
        env.command,
        Command::Deck {
            cmd: DeckCmd::SeekSeconds {
                queue_rev: 1,
                track_index: 0,
                seconds,
            },
            ..
        } if (seconds - 12.0).abs() < f64::EPSILON
    ));
    assert!(cmd_rx.try_recv().is_err());

    scope.cancel();
    time::timeout(budget, handle)
        .await
        .expect("exit")
        .expect("join");
    assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
}

#[kithara::test(native, tokio)]
async fn bridge_refreshes_observed_position_while_smooth_playback_suppresses_publishes() {
    let scope = CancelScope::new(None);
    let mut snap = EngineSnapshot::unpublished();
    let mut deck = bare_deck("a");
    (deck.playing, deck.speed, deck.position) = (true, 1.0, 10.0);
    deck.current_track_index = Some(0);
    deck.media.queue_rev = 1;
    snap.decks.push(deck);

    let (snap_tx, snap_rx) = watch::channel(Arc::new(snap.clone()));
    let (_remote_tx, remote_rx) = mpsc::unbounded_channel();
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let adapter = MockMediaAdapter::default();
    let (published, refreshed) = (Arc::clone(&adapter.0), Arc::clone(&adapter.2));
    let (published_at, woke) = (Arc::clone(&adapter.3), Arc::clone(&adapter.4));
    let mut bridge = MediaSessionBridge::builder()
        .adapter(adapter)
        .snapshots(snap_rx)
        .remote_rx(remote_rx)
        .commands(cmd_tx)
        .ui_wake(UiWake::new())
        .cancel(scope.token().child())
        .build();
    let handle = task::spawn(async move { bridge.run().await });
    let budget = TestBudget::Quick.timeout(false);
    time::timeout(budget, async {
        loop {
            let notified = woke.notified();
            if !published.lock().is_empty() {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("initial publish");
    assert_eq!(published.lock().len(), 1);

    let initial_at = (*published_at.lock()).expect("initial publish timestamp");
    let publishes = published.lock().len();
    let mut submitted = [0.0; 3];
    for (step, offset) in [0.2, 0.4, 0.6].into_iter().enumerate() {
        let position = 10.0 + initial_at.elapsed().as_secs_f64() + offset;
        submitted[step] = position;
        snap.decks[0].position = position;
        let _ = snap_tx.send(Arc::new(snap.clone()));
        time::timeout(budget, async {
            loop {
                let notified = woke.notified();
                assert_eq!(published.lock().len(), publishes);
                if refreshed.lock().len() > step {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("observed position reaches the adapter");
    }
    assert_eq!(refreshed.lock().as_slice(), &submitted);

    scope.cancel();
    time::timeout(budget, handle)
        .await
        .expect("exit")
        .expect("join");
}

#[kithara::test]
fn project_state_reports_waiting_and_stopped() {
    let mut snap = EngineSnapshot::unpublished();
    let mut deck = bare_deck("a");
    (deck.playing, deck.speed, deck.position, deck.stream.busy) = (true, 1.25, 42.5, true);
    snap.decks.push(deck);
    let w = project_state(&snap, None, None).expect("deck");
    assert!(
        w.status == PlaybackStatus::Waiting
            && w.rate == 1.25
            && (w.position_secs - 42.5).abs() < f64::EPSILON
    );
    (snap.decks[0].playing, snap.decks[0].stream.busy) = (false, false);
    let s = project_state(&snap, None, None).expect("deck");
    assert!(s.status == PlaybackStatus::Stopped && s.rate == 1.25);
}

#[kithara::test]
fn linux_track_ids_distinguish_reorders_and_decks_at_the_same_index() {
    let same_rev_idx = format_track_id(0x11, 1, 0);
    let other_deck = format_track_id(0x22, 1, 0);
    let higher_rev = format_track_id(0x11, 2, 0);
    let other_idx = format_track_id(0x11, 1, 1);
    assert_eq!(same_rev_idx, "/io/kithara/track/313594649253062377473/0");
    assert_ne!(same_rev_idx, other_deck);
    assert_ne!(same_rev_idx, higher_rev);
    assert_ne!(same_rev_idx, other_idx);
    assert_eq!(parse_track_id(&same_rev_idx), Some((0x11, 1, 0)));
    assert_eq!(parse_track_id(&other_deck), Some((0x22, 1, 0)));
    assert_eq!(parse_track_id(&higher_rev), Some((0x11, 2, 0)));
    assert_eq!(parse_track_id(&other_idx), Some((0x11, 1, 1)));
    let max = format_track_id(u64::MAX, u64::MAX, usize::MAX);
    assert_eq!(parse_track_id(&max), Some((u64::MAX, u64::MAX, usize::MAX)));
    for invalid in [
        "/org/mpris/MediaPlayer2/TrackList/NoTrack",
        "/org/kithara/track/1/0",
        "/io/kithara/track/x/0",
        "/io/kithara/track/1/x",
        "/io/kithara/track/1/0/2",
        "/io/kithara/track/01/0",
        "/io/kithara/track/1/00",
    ] {
        assert_eq!(parse_track_id(invalid), None);
    }
}

#[kithara::test]
fn windows_webp_transcodes_to_png_and_retries_without_cover_on_failure() {
    let img = DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255])));
    let mut webp = Vec::new();
    img.write_to(&mut Cursor::new(&mut webp), ImageFormat::WebP)
        .expect("webp");
    let png = transcode_webp_to_png(&webp).expect("png");
    let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png).expect("decode PNG");
    assert_eq!(decoded.to_rgba8(), img.to_rgba8());
    assert!(transcode_webp_to_png(b"invalid image").is_err());
    let deck_id = DeckId::allocate().expect("deck id");
    let mut with_art = state_at(deck_id, PlaybackStatus::Playing, 1.0, 0);
    with_art.metadata.artwork = Some(Arc::new(webp));
    let without_art = state_at(deck_id, PlaybackStatus::Playing, 1.0, 0);

    let mut healthy = MockSmtcBackend::with_fail(SmtcFail::None);
    assert_eq!(publish_smtc(&mut healthy, &with_art, false), Ok(true));
    assert_eq!(healthy.counts(), (1, 0, 1));

    let mut thumbnail = MockSmtcBackend::with_fail(SmtcFail::Thumbnail);
    assert_eq!(publish_smtc(&mut thumbnail, &with_art, false), Ok(false));
    assert_eq!(
        thumbnail.calls,
        ["metadata", "thumbnail", "clear", "update"]
    );

    let mut update = MockSmtcBackend::with_fail(SmtcFail::Update);
    assert_eq!(publish_smtc(&mut update, &with_art, false), Ok(false));
    assert_eq!(update.counts(), (1, 1, 2));

    let mut none = MockSmtcBackend::with_fail(SmtcFail::None);
    assert_eq!(publish_smtc(&mut none, &without_art, false), Ok(false));
    assert_eq!(none.counts(), (0, 1, 1));
}

#[kithara::test]
fn windows_cover_retries_after_failed_publish_with_same_digest() {
    let img = DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255])));
    let mut webp = Vec::new();
    img.write_to(&mut Cursor::new(&mut webp), ImageFormat::WebP)
        .expect("webp");
    let deck_id = DeckId::allocate().expect("deck id");
    let mut state = state_at(deck_id, PlaybackStatus::Playing, 1.0, 0);
    state.metadata.artwork = Some(Arc::new(webp));
    state.metadata.artwork_digest = Some(7);

    let published_track_key = Mutex::new(None);
    let mut last_artwork_digest = None;
    let mut warned_artwork_digest = None;
    let mut backend = MockSmtcBackend::with_fail(SmtcFail::Thumbnail);
    publish_smtc_session(
        &mut backend,
        &published_track_key,
        &mut last_artwork_digest,
        &mut warned_artwork_digest,
        &state,
    )
    .expect("coverless publish");
    assert_eq!(backend.counts(), (1, 1, 1));
    assert_eq!(last_artwork_digest, None);

    backend.fail = SmtcFail::None;
    publish_smtc_session(
        &mut backend,
        &published_track_key,
        &mut last_artwork_digest,
        &mut warned_artwork_digest,
        &state,
    )
    .expect("cover retry");
    assert_eq!(backend.counts(), (2, 1, 2));
    assert_eq!(last_artwork_digest, Some(7));
}

#[kithara::test]
fn windows_failed_cover_warns_once_per_artwork_digest() {
    let img = DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255])));
    let mut webp = Vec::new();
    img.write_to(&mut Cursor::new(&mut webp), ImageFormat::WebP)
        .expect("webp");
    let deck_id = DeckId::allocate().expect("deck id");
    let mut state = state_at(deck_id, PlaybackStatus::Playing, 1.0, 0);
    state.metadata.artwork = Some(Arc::new(webp));
    state.metadata.artwork_digest = Some(7);

    let published_track_key = Mutex::new(None);
    let mut last_artwork_digest = None;
    let mut warned_artwork_digest = None;
    let mut backend = MockSmtcBackend::with_fail(SmtcFail::Thumbnail);
    publish_smtc_session(
        &mut backend,
        &published_track_key,
        &mut last_artwork_digest,
        &mut warned_artwork_digest,
        &state,
    )
    .expect("first coverless publish");
    assert_eq!(warned_artwork_digest, Some(7));
    assert_eq!(last_artwork_digest, None);
    assert!(
        state.metadata.artwork_digest.is_some()
            && state.metadata.artwork_digest == warned_artwork_digest
    );

    publish_smtc_session(
        &mut backend,
        &published_track_key,
        &mut last_artwork_digest,
        &mut warned_artwork_digest,
        &state,
    )
    .expect("second coverless publish");
    assert_eq!(warned_artwork_digest, Some(7));
    assert_eq!(last_artwork_digest, None);
    assert_eq!(backend.counts(), (2, 2, 2));
}

#[kithara::test]
fn seek_with_stale_anchor_is_rejected_when_a_track_is_active() {
    let mut deck = bare_deck("a");
    deck.current_track_index = Some(0);
    let cmd = deck_cmd(
        &deck,
        &MediaRemoteEvent::Seek {
            anchor: Some((0xdead, 99, 0)),
            seconds: 12.0,
        },
    );
    assert_eq!(cmd, None);
}

#[kithara::test]
fn linux_stale_paths_cannot_seek_after_reorder_or_deck_switch() {
    let mut snap = EngineSnapshot::unpublished();
    let mut deck = bare_deck("a");
    deck.current_track_index = Some(0);
    deck.media.queue_rev = 1;
    snap.decks.push(deck);
    let projected = project_state(&snap, None, None).expect("state");
    let (tag, rev, idx) = projected.track_key.expect("track");
    let path = format_track_id(tag, rev, idx);
    let event = MediaRemoteEvent::Seek {
        anchor: parse_track_id(&path),
        seconds: 12.0,
    };
    assert!(matches!(
        deck_cmd(&snap.decks[0], &event),
        Some(DeckCmd::SeekSeconds { .. })
    ));
    snap.decks[0].media.queue_rev += 1;
    assert_eq!(deck_cmd(&snap.decks[0], &event), None);
    let mut other = bare_deck("b");
    other.current_track_index = Some(idx);
    other.media.queue_rev = rev;
    assert_eq!(deck_cmd(&other, &event), None);
}
