#[cfg(feature = "mock")]
use std::convert::Infallible;
use std::{
    future::poll_fn,
    io::Cursor,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::Poll,
};

use ::kithara::{
    host::DeckId,
    platform::{
        CancelScope,
        sync::Mutex,
        time::{self, Duration},
        tokio::{
            sync::{mpsc, watch},
            task,
        },
    },
    play::TrackSettings,
};
use image::{DynamicImage, ImageFormat, RgbaImage};
#[cfg(feature = "mock")]
use kithara_test_utils::off_thread::OffThread;
use kithara_test_utils::{TestBudget, kithara};

use super::{
    bridge::{
        MediaAdapterError, MediaMetadata, MediaRemoteEvent, MediaSessionAdapter,
        MediaSessionBridge, PlaybackStatus, ProjectedMediaState, UiWake, project_state,
        should_publish,
    },
    linux::{format_track_id, parse_track_id},
    windows::{SmtcBackend, publish_smtc, transcode_webp_to_png},
};
#[cfg(feature = "mock")]
use crate::{analysis::fixtures::tone_mp3, gui::rig::Rig};
use crate::{
    deck::TempoPercent,
    engine::{Command, DeckCmd, DeckSnapshot, EngineSnapshot, Envelope},
    mix::MixStrip,
    state::UiState,
};

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

#[derive(Default)]
struct MockMediaAdapter(Arc<Mutex<Vec<ProjectedMediaState>>>, Arc<AtomicUsize>);

impl MediaSessionAdapter for MockMediaAdapter {
    fn publish(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
        self.0.lock().push(state.clone());
        Ok(())
    }

    fn shutdown(&mut self) {
        self.1.fetch_add(1, Ordering::SeqCst);
    }
}

struct MockSmtcBackend(usize, usize, usize);

impl SmtcBackend for MockSmtcBackend {
    fn set_metadata(&mut self, _: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
        Ok(())
    }

    fn set_thumbnail_png(&mut self, png: &[u8]) -> Result<(), MediaAdapterError> {
        self.0 += 1;
        assert!(png.starts_with(PNG_MAGIC));
        Err(MediaAdapterError::Backend("synthetic WinRT error".into()))
    }

    fn clear_thumbnail(&mut self) -> Result<(), MediaAdapterError> {
        self.1 += 1;
        Ok(())
    }

    fn update(&mut self) -> Result<(), MediaAdapterError> {
        self.2 += 1;
        Ok(())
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
        track_key: Some((0xabc, 1, 0)),
        metadata: MediaMetadata::default(),
        status,
        position_secs,
        rate: f64::from(u8::from(status == PlaybackStatus::Playing)),
        seek_seq,
    }
}

#[cfg(feature = "mock")]
#[kithara::test(native, tokio)]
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

    remote_tx.send(MediaRemoteEvent::Play).expect("send");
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

#[kithara::test]
fn project_state_and_linux_track_id_contracts() {
    let mut snap = EngineSnapshot::unpublished();
    let mut deck = bare_deck("a");
    (deck.playing, deck.speed, deck.position, deck.stream.busy) = (true, 1.25, 42.5, true);
    snap.decks.push(deck);
    let w = project_state(&snap, None).expect("deck");
    assert!(
        w.status == PlaybackStatus::Waiting
            && w.rate == 0.0
            && (w.position_secs - 42.5).abs() < f64::EPSILON
    );
    (snap.decks[0].playing, snap.decks[0].stream.busy) = (false, false);
    let s = project_state(&snap, None).expect("deck");
    assert!(s.status == PlaybackStatus::Stopped && s.rate == 0.0);

    let (a, b, r) = (
        format_track_id(0x11, 1, 0),
        format_track_id(0x22, 1, 0),
        format_track_id(0x11, 2, 0),
    );
    assert!(a != b && a != r);
    assert_eq!(parse_track_id(&a), Some((0x11, 1, 0)));
    assert_eq!(parse_track_id(&b), Some((0x22, 1, 0)));
    assert_eq!(
        parse_track_id("/org/mpris/MediaPlayer2/TrackList/NoTrack"),
        None
    );
}

#[kithara::test]
fn windows_webp_transcodes_to_png_and_publishes_without_cover_on_failure() {
    let img = DynamicImage::ImageRgba8(RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255])));
    let mut webp = Vec::new();
    img.write_to(&mut Cursor::new(&mut webp), ImageFormat::WebP)
        .expect("webp");
    assert!(
        transcode_webp_to_png(&webp)
            .expect("png")
            .starts_with(PNG_MAGIC)
    );
    let mut state = state_at(
        DeckId::allocate().expect("deck id"),
        PlaybackStatus::Playing,
        1.0,
        0,
    );
    state.metadata.artwork = Some(Arc::new(webp));
    let mut backend = MockSmtcBackend(0, 0, 0);
    publish_smtc(&mut backend, &state).expect("publish");
    assert_eq!((backend.0, backend.1, backend.2), (1, 1, 1));
}
